use std::{
    borrow::Cow,
    convert::Infallible,
    future::Future,
    marker::PhantomData,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderName, HeaderValue, Method, Response, StatusCode, header},
    response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    },
    routing::any,
};
use futures_core::Stream;
use futures_util::FutureExt;
use http_body_util::BodyExt;
use rspc_http::{
    HeadDecision, HttpMapping, HttpRoutes, JSON_PRIVATE_CACHE_CONTROL, PrepareRejection, SseFramer,
    append_vary, apply_context_headers, apply_context_sse_headers, apply_context_vary,
    apply_http_cache_validator, apply_refreshed, apply_resumable_headers,
    apply_resumable_sse_headers, apply_sse_headers, clamp_prepare_rejection, evaluate_matched_head,
    extract_if_none_match, extract_validator_etag, format_panic, frame_response,
    internal_error_response, lookup_procedure_with_key, normalize_prefix, not_found_response,
    response_is_http_cacheable, strip_cache_directive_headers, unavailable_response,
};
use rspc_procedure::{
    CallObserver, CallOutcome, ConcurrencyLimiter, PreparedCall, Procedure, ProcedureKind,
    ProcedureStream, Procedures, SingleFlightSummary,
    freshness::{ChangeEvent, QueryFreshness},
    telemetry::{CallObservers, CallRecorder, single_flight_span},
};
use rspc_protocol::{
    Frame,
    refresh::{
        Candidate, DEFAULT_MAX_CONCURRENT_READS, DEFAULT_REFRESH_TIMEOUT, Epilogue, Read,
        ReadReply, RefreshBudget, RefreshLimits, is_versioned,
    },
};
use tokio::sync::{Notify, oneshot, watch};
use tracing::Instrument;

use crate::{ResponseMeta, extractors::TCtxFunc, response_meta::PendingResponse};

pub use rspc_http::{
    DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE, DEFAULT_MAX_CONCURRENT_MUTATIONS,
    DEFAULT_RESPONSE_LIMIT, DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT,
};

/// Default maximum number of cursor-chained pages refreshed inline for a paginated infinite query.
pub const DEFAULT_MAX_INFINITE_SFM_PAGES: usize =
    rspc_protocol::refresh::DEFAULT_MAX_INFINITE_PAGES;

const TRACE_ID_HEADER: HeaderName = HeaderName::from_static("x-rspc-trace-id");
const MAX_OBSERVED_PAYLOAD_BYTES: usize = 4096;

/// Mount an rspc `Procedures` or [`HttpRoutes`] router at `prefix` (e.g. `"/rspc"` or `"/"`) with
/// default settings (2 MiB body limit, 8 MiB response limit, 15s subscription setup deadline, 15s
/// SSE keepalive), ready to pass to [`axum::Router::merge`].
pub fn endpoint<TCtx, TCtxFnMarker, TCtxFn, S>(
    prefix: &str,
    routes: impl Into<HttpRoutes<TCtx>>,
    ctx_fn: TCtxFn,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    TCtx: Clone + Send + Sync + 'static,
    TCtxFnMarker: Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, S, TCtxFnMarker>,
{
    Endpoint::new(routes, ctx_fn).mount(prefix)
}

/// Handle for initiating and awaiting graceful shutdown of a mounted rspc Axum [`Endpoint`]
/// (`PROTOCOL.md` LIM-04).
#[derive(Clone, Debug)]
pub struct ShutdownHandle {
    state: Arc<ShutdownState>,
}

impl ShutdownHandle {
    /// Begin graceful shutdown without waiting.
    ///
    /// New requests are rejected with `503 Unavailable`, and active SSE subscriptions receive a
    /// terminal `Unavailable` frame and are dropped (`PROTOCOL.md` LIM-04, SSE-06).
    pub fn begin_shutdown(&self) {
        self.state.shutting_down.store(true, Ordering::SeqCst);
        // An admitted subscription may still be between its last check and subscribe().
        self.state.shutdown_tx.send_replace(true);
    }

    /// Returns `true` once shutdown has been initiated.
    pub fn is_shutting_down(&self) -> bool {
        self.state.shutting_down.load(Ordering::SeqCst)
    }

    /// Returns the number of currently running supervised mutations.
    pub fn in_flight_mutations(&self) -> usize {
        self.state.in_flight_mutations.load(Ordering::SeqCst)
    }

    /// Begin graceful shutdown and wait until all in-flight supervised mutations finish.
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.wait_in_flight().await;
    }

    /// Begin graceful shutdown and wait up to `timeout` for all in-flight supervised mutations to
    /// finish.
    ///
    /// Returns `true` if all in-flight supervised mutations finished before `timeout` elapsed, or
    /// `false` if the timeout expired while mutations were still running.
    pub async fn shutdown_timeout(&self, timeout: Duration) -> bool {
        self.begin_shutdown();
        tokio::time::timeout(timeout, self.wait_in_flight())
            .await
            .is_ok()
    }

    async fn wait_in_flight(&self) {
        loop {
            let notified = self.state.notify.notified();
            tokio::pin!(notified);
            // Register the waiter before loading the atomic count so a concurrent decrement to
            // zero cannot lose the wakeup.
            notified.as_mut().enable();
            if self.state.in_flight_mutations.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Debug)]
struct ShutdownState {
    shutting_down: AtomicBool,
    in_flight_mutations: AtomicUsize,
    notify: Notify,
    shutdown_tx: watch::Sender<bool>,
}

impl ShutdownState {
    fn new() -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            shutting_down: AtomicBool::new(false),
            in_flight_mutations: AtomicUsize::new(0),
            notify: Notify::new(),
            shutdown_tx,
        }
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    fn subscribe(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Dekker-ordered registration of an in-flight supervised mutation: increment before checking
    /// `shutting_down` so `shutdown()` either sees the increment or we observe `shutting_down`.
    fn try_enter_supervised_mutation(self: &Arc<Self>) -> Option<InFlightMutationGuard> {
        self.in_flight_mutations.fetch_add(1, Ordering::SeqCst);
        let guard = InFlightMutationGuard {
            state: Arc::clone(self),
        };
        if self.shutting_down.load(Ordering::SeqCst) {
            drop(guard);
            return None;
        }
        Some(guard)
    }
}

struct InFlightMutationGuard {
    state: Arc<ShutdownState>,
}

impl Drop for InFlightMutationGuard {
    fn drop(&mut self) {
        let prev = self
            .state
            .in_flight_mutations
            .fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            self.state.notify.notify_waiters();
        }
    }
}

fn truncate_utf8_preview(text: &str) -> String {
    if text.len() <= MAX_OBSERVED_PAYLOAD_BYTES {
        return text.to_string();
    }
    let mut end = MAX_OBSERVED_PAYLOAD_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated)", &text[..end])
}

fn body_utf8_preview(bytes: &[u8]) -> Option<String> {
    std::str::from_utf8(bytes).ok().map(truncate_utf8_preview)
}

fn attach_trace_id(
    mut resp: Response<Body>,
    trace_id: Option<u64>,
    expose: bool,
) -> Response<Body> {
    if expose && let Some(id) = trace_id {
        resp.headers_mut()
            .insert(TRACE_ID_HEADER, HeaderValue::from(id));
    }
    resp
}

fn record_json_response(
    rec: &mut CallRecorder,
    response: &Response<Vec<u8>>,
    outcome: CallOutcome,
    log_error: Option<String>,
) {
    if let Some(msg) = &log_error {
        tracing::error!("{msg}");
    }
    rec.finish(Some(response.status().as_u16()), outcome);
    if let Some(event) = rec.event() {
        event.items_emitted = u64::from(outcome == CallOutcome::Ok);
        if matches!(
            outcome,
            CallOutcome::Ok
                | CallOutcome::MiddlewareError
                | CallOutcome::DomainError
                | CallOutcome::BadInput
                | CallOutcome::BadContext
        ) {
            event.output_json = body_utf8_preview(response.body());
        }
        event.internal_error = log_error;
    }
}

pub(crate) fn classify_response(response: &Response<Vec<u8>>) -> CallOutcome {
    let body = response.body();
    if response.status().is_success() {
        CallOutcome::Ok
    } else if body.starts_with(br#"{"type":"middleware_error""#) {
        CallOutcome::MiddlewareError
    } else if body.starts_with(br#"{"type":"error""#) {
        CallOutcome::DomainError
    } else if body.starts_with(br#"{"type":"failure","code":"BadContext""#) {
        CallOutcome::BadContext
    } else {
        match response.status() {
            StatusCode::GATEWAY_TIMEOUT => CallOutcome::Timeout,
            StatusCode::SERVICE_UNAVAILABLE => CallOutcome::Unavailable,
            status if status.is_client_error() => CallOutcome::BadInput,
            _ => CallOutcome::Internal,
        }
    }
}

enum EndpointMutationLimiter {
    /// Explicit `.max_concurrent_mutations(Some(n))` applies to all inheriting mutations.
    Explicit(Arc<ConcurrencyLimiter>),
    /// Explicit `.max_concurrent_mutations(None)` disables the endpoint-level cap.
    ExplicitUnlimited,
    /// No explicit endpoint setting: supervised mutations inherit the default 256 cap while
    /// unsupervised mutations remain uncapped.
    DefaultForSupervised(Arc<ConcurrencyLimiter>),
}

/// Resource limits for opted-in single-flight mutations. These settings never
/// enable a procedure or request a read on behalf of a client.
#[derive(Clone, Copy, Debug)]
pub struct SingleFlight {
    pub(crate) limits: RefreshLimits,
    pub(crate) max_concurrent_reads: usize,
    pub(crate) timeout: Duration,
}

impl Default for SingleFlight {
    fn default() -> Self {
        Self {
            limits: RefreshLimits::default(),
            max_concurrent_reads: DEFAULT_MAX_CONCURRENT_READS,
            timeout: DEFAULT_REFRESH_TIMEOUT,
        }
    }
}

impl SingleFlight {
    fn for_request(mut self, max_reads: usize, timeout_ms: Option<u64>) -> Self {
        (self.limits, self.timeout) = self.limits.for_request(max_reads, self.timeout, timeout_ms);
        self
    }

    /// Start with the default limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// Maximum matches per write (default 32). Zero disables inline reads.
    pub fn max_reads(mut self, count: usize) -> Self {
        self.limits.max_reads = count;
        self
    }

    /// Parallel reads per write (default 2). Panics if zero.
    pub fn concurrency(mut self, count: usize) -> Self {
        assert!(count > 0, "single-flight concurrency must be positive");
        self.limits.concurrency = count;
        self
    }

    /// Parallel reads shared by this endpoint (default 64). Panics if zero.
    pub fn max_concurrent_reads(mut self, count: usize) -> Self {
        assert!(
            count > 0,
            "single-flight endpoint concurrency must be positive"
        );
        self.max_concurrent_reads = count;
        self
    }

    /// Total time for optional reads after the write (default 100 ms).
    /// The client may shorten this. Zero disables inline reads.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Maximum additional bytes including framing (default 256 KiB).
    /// The mutation response limit still applies. Zero disables inline reads.
    pub fn response_limit(mut self, bytes: usize) -> Self {
        self.limits.response_limit = bytes;
        self
    }

    /// Maximum cursor-chained pages refreshed inline for a paginated infinite query (default 5).
    /// Zero disables inline infinite-query refresh.
    pub fn max_infinite_pages(mut self, pages: usize) -> Self {
        self.limits.max_infinite_pages = pages;
        self
    }
}

type InstallResponseMeta<TCtx> = Box<dyn Fn(&mut TCtx, ResponseMeta) + Send + Sync>;

/// Configurable builder for an Axum router serving rspc procedures over HTTP + SSE.
pub struct Endpoint<TCtx, TCtxFn, TCtxFnMarker, S> {
    procedures: Procedures<TCtx>,
    mapping: HttpMapping,
    ctx_fn: TCtxFn,
    response_meta: Option<InstallResponseMeta<TCtx>>,
    body_limit: usize,
    response_limit: Option<usize>,
    keep_alive: Duration,
    subscription_setup_timeout: Duration,
    timeout: Option<Duration>,
    supervise_mutations: bool,
    max_concurrent_mutations: Option<Option<usize>>,
    single_flight: SingleFlight,
    observers: CallObservers,
    trace_subscription_streams: bool,
    expose_trace_id_header: bool,
    phantom: PhantomData<fn() -> (TCtxFnMarker, S)>,
}

struct EndpointConfig<TCtx, TCtxFn> {
    prefix: Arc<str>,
    procedures: Procedures<TCtx>,
    mapping: HttpMapping,
    ctx_fn: TCtxFn,
    response_meta: Option<InstallResponseMeta<TCtx>>,
    body_limit: usize,
    response_limit: Option<usize>,
    keep_alive: Duration,
    subscription_setup_timeout: Duration,
    timeout: Option<Duration>,
    supervise_mutations: bool,
    mutation_limiter: EndpointMutationLimiter,
    refresh_limiter: Arc<ConcurrencyLimiter>,
    single_flight: SingleFlight,
    shutdown: Arc<ShutdownState>,
    observers: CallObservers,
    trace_subscription_streams: bool,
    expose_trace_id_header: bool,
    next_trace_id: AtomicU64,
}

impl<TCtx, TCtxFn> EndpointConfig<TCtx, TCtxFn> {
    fn mutation_limiter_for(&self, is_supervised: bool) -> Option<&Arc<ConcurrencyLimiter>> {
        match &self.mutation_limiter {
            EndpointMutationLimiter::Explicit(limiter) => Some(limiter),
            EndpointMutationLimiter::ExplicitUnlimited => None,
            EndpointMutationLimiter::DefaultForSupervised(limiter) => {
                is_supervised.then_some(limiter)
            }
        }
    }

    fn alloc_trace_id(&self) -> Option<u64> {
        if !self.observers.is_empty() || self.expose_trace_id_header {
            Some(self.next_trace_id.fetch_add(1, Ordering::Relaxed))
        } else {
            None
        }
    }
}

impl<TCtx, TCtxFn, TCtxFnMarker, S> Endpoint<TCtx, TCtxFn, TCtxFnMarker, S>
where
    S: Clone + Send + Sync + 'static,
    TCtx: Clone + Send + Sync + 'static,
    TCtxFnMarker: Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, S, TCtxFnMarker>,
{
    /// Extract once per admitted request. Use `|()| ...` for a factory without request data.
    /// Each single-flight read clones the pre-middleware root. Exclude credential changes,
    /// writable cookie jars and request transactions from single-flight execution.
    pub fn new(routes: impl Into<HttpRoutes<TCtx>>, ctx_fn: TCtxFn) -> Self {
        let (procedures, mapping) = routes.into().into_parts();
        Self {
            procedures,
            mapping,
            ctx_fn,
            response_meta: None,
            body_limit: DEFAULT_BODY_LIMIT,
            response_limit: Some(DEFAULT_RESPONSE_LIMIT),
            keep_alive: DEFAULT_KEEP_ALIVE,
            subscription_setup_timeout: DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT,
            timeout: None,
            supervise_mutations: false,
            max_concurrent_mutations: None,
            single_flight: SingleFlight::default(),
            observers: CallObservers::default(),
            trace_subscription_streams: false,
            expose_trace_id_header: false,
            phantom: PhantomData,
        }
    }

    /// Borrow the validated [`HttpMapping`] bound to this endpoint.
    pub fn mapping(&self) -> &HttpMapping {
        &self.mapping
    }

    /// Return the CORS `Access-Control-Allow-Headers` allow-list required by this endpoint.
    pub fn request_headers(&self) -> Vec<HeaderName> {
        self.mapping.request_headers()
    }

    /// Configure the maximum accepted POST request body size in bytes (`PROTOCOL.md` IN-05).
    pub fn body_limit(mut self, bytes: usize) -> Self {
        self.body_limit = bytes;
        self
    }

    /// Configure the default maximum serialized byte size for unary responses and SSE event
    /// payloads (`PROTOCOL.md` LIM-02). Router-level and procedure-level settings override this
    /// default. Defaults to `Some(DEFAULT_RESPONSE_LIMIT)` (8 MiB). Pass `None` to disable the
    /// default limit.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` is `Some(0)`.
    pub fn response_limit(mut self, bytes: Option<usize>) -> Self {
        if let Some(limit) = bytes {
            assert!(limit > 0, "response_limit must be greater than zero");
        }
        self.response_limit = bytes;
        self
    }

    /// Configure the SSE keepalive comment interval (`PROTOCOL.md` SSE-09).
    ///
    /// # Panics
    ///
    /// Panics if `interval` is zero. A zero interval makes an idle subscription emit keepalive
    /// comments in a tight loop, so it is a configuration error rather than a busy stream.
    pub fn keep_alive(mut self, interval: Duration) -> Self {
        assert!(
            !interval.is_zero(),
            "keep_alive interval must be greater than zero"
        );
        self.keep_alive = interval;
        self
    }

    /// Set the subscription setup deadline (default 15 seconds). It covers context
    /// extraction, middleware and the resolver future. Rejections use HTTP JSON
    /// errors, including 504 on timeout and 503 on shutdown. Once setup succeeds,
    /// SSE opens before the first item is polled and the deadline no longer applies.
    ///
    /// # Panics
    ///
    /// Panics if `duration` is zero.
    pub fn subscription_setup_timeout(mut self, duration: Duration) -> Self {
        assert!(
            !duration.is_zero(),
            "subscription setup timeout must be greater than zero"
        );
        self.subscription_setup_timeout = duration;
        self
    }

    /// Configure a default unary execution timeout for queries and mutations (`PROTOCOL.md`
    /// LIM-01). Router-level and procedure-level timeouts override this default. Defaults to
    /// `None` (no timeout).
    ///
    /// # Panics
    ///
    /// Panics if `duration` is `Some(Duration::ZERO)`.
    pub fn timeout(mut self, duration: Option<Duration>) -> Self {
        if let Some(dur) = duration {
            assert!(!dur.is_zero(), "timeout duration must be greater than zero");
        }
        self.timeout = duration;
        self
    }

    /// Configure the default supervision mode for mutations (`PROTOCOL.md` CANCEL-01, LIM-04).
    /// Router-level and procedure-level settings override this default.
    ///
    /// Defaults to `false`. When a mutation runs in supervised mode and inherits its concurrency
    /// cap from this endpoint without an explicit [`Self::max_concurrent_mutations`] setting,
    /// concurrent mutations are capped at [`DEFAULT_MAX_CONCURRENT_MUTATIONS`] (256).
    pub fn supervise_mutations(mut self, enabled: bool) -> Self {
        self.supervise_mutations = enabled;
        self
    }

    /// Configure the default maximum number of concurrently executing mutations (`PROTOCOL.md`
    /// LIM-03). Router-level and procedure-level settings override this default.
    ///
    /// Requests above the cap are rejected with `503 Unavailable` before context construction.
    /// Pass `None` to explicitly disable the endpoint cap (including for supervised mutations).
    ///
    /// # Panics
    ///
    /// Panics if `limit` is `Some(0)`.
    pub fn max_concurrent_mutations(mut self, limit: Option<usize>) -> Self {
        if let Some(cap) = limit {
            assert!(
                cap > 0,
                "max_concurrent_mutations must be greater than zero"
            );
        }
        self.max_concurrent_mutations = Some(limit);
        self
    }

    /// Install a fresh [`ResponseMeta`] on each eligible primary call, after
    /// cloning the single-flight snapshot. Assign it to a context field initialized
    /// with `ResponseMeta::default()`, e.g. `.response_meta(|ctx, reply| ctx.reply = reply)`.
    /// Subscription headers are sealed before the first item. Optional reads never receive a writable handle.
    pub fn response_meta(
        mut self,
        install: impl Fn(&mut TCtx, ResponseMeta) + Send + Sync + 'static,
    ) -> Self {
        self.response_meta = Some(Box::new(install));
        self
    }

    /// Configure budgets shared by eligible procedures on this endpoint.
    pub fn single_flight(mut self, limits: SingleFlight) -> Self {
        self.single_flight = limits;
        self
    }

    /// Attach a transport-level [`CallObserver`] (such as `rspc-tracing::TracingObserver` or
    /// `rspc-devtools::DevtoolsHandle::observer`) to receive structured telemetry for every
    /// matched procedure call, including timeouts, saturation rejections, cancellations, and
    /// internal/serialization failures. Repeated calls add observers in registration order.
    pub fn observer(mut self, observer: Arc<dyn CallObserver>) -> Self {
        self.observers.push(observer);
        self
    }

    /// Keep subscription spans open through the last SSE frame or disconnect.
    /// By default spans cover setup only. Observers always receive the terminal event.
    pub fn trace_subscription_streams(mut self, enabled: bool) -> Self {
        self.trace_subscription_streams = enabled;
        self
    }

    /// Include an `X-Rspc-Trace-Id` response header on matched procedure calls so dev tools and
    /// agents can correlate HTTP responses with server-side traces. Defaults to `false`.
    pub fn expose_trace_id_header(mut self, enabled: bool) -> Self {
        self.expose_trace_id_header = enabled;
        self
    }

    /// Build an Axum [`Router`] mounted at a literal `prefix` (e.g. `"/rspc"` or `"/"`), ready
    /// to be merged into an application router via [`axum::Router::merge`].
    ///
    /// `prefix` must be a static literal path (path parameter templates such as `"/t/{id}/rspc"`
    /// are not supported). Mounting at `"/"` installs a router fallback, so it should not be
    /// merged into an application router that already defines its own fallback.
    ///
    /// Routes are registered directly without `Router::nest` so the handler sees the exact raw
    /// request URI path, preventing double-slash aliasing (`/rspc//key`) and ensuring `/rspc`
    /// and `/rspc/` both return the JSON `NotFound` envelope per `PROTOCOL.md` HTTP-01/02.
    pub fn mount(self, prefix: &str) -> Router<S> {
        self.mount_with_shutdown(prefix).0
    }

    fn build_config(
        self,
        normalized_prefix: &str,
    ) -> (Arc<EndpointConfig<TCtx, TCtxFn>>, ShutdownHandle) {
        let mutation_limiter = match self.max_concurrent_mutations {
            Some(Some(cap)) => {
                EndpointMutationLimiter::Explicit(Arc::new(ConcurrencyLimiter::new(cap)))
            }
            Some(None) => EndpointMutationLimiter::ExplicitUnlimited,
            None => EndpointMutationLimiter::DefaultForSupervised(Arc::new(
                ConcurrencyLimiter::new(DEFAULT_MAX_CONCURRENT_MUTATIONS),
            )),
        };
        let shutdown = Arc::new(ShutdownState::new());
        let handle = ShutdownHandle {
            state: Arc::clone(&shutdown),
        };
        let config = Arc::new(EndpointConfig {
            prefix: Arc::from(normalized_prefix),
            procedures: self.procedures,
            mapping: self.mapping,
            ctx_fn: self.ctx_fn,
            response_meta: self.response_meta,
            body_limit: self.body_limit,
            response_limit: self.response_limit,
            keep_alive: self.keep_alive,
            subscription_setup_timeout: self.subscription_setup_timeout,
            timeout: self.timeout,
            supervise_mutations: self.supervise_mutations,
            mutation_limiter,
            refresh_limiter: Arc::new(ConcurrencyLimiter::new(
                self.single_flight.max_concurrent_reads,
            )),
            single_flight: self.single_flight,
            shutdown,
            observers: self.observers,
            trace_subscription_streams: self.trace_subscription_streams,
            expose_trace_id_header: self.expose_trace_id_header,
            next_trace_id: AtomicU64::new(1),
        });
        (config, handle)
    }

    /// Like [`Self::mount`], returning a [`ShutdownHandle`] for graceful draining of SSE streams
    /// and in-flight supervised mutations (`PROTOCOL.md` LIM-04).
    pub fn mount_with_shutdown(self, prefix: &str) -> (Router<S>, ShutdownHandle) {
        let normalized = normalize_prefix(prefix);
        let (config, handle) = self.build_config(&normalized);

        let make_handler = || {
            let config = Arc::clone(&config);
            move |State(state): State<S>, req: Request| {
                let config = Arc::clone(&config);
                async move { handle_request(req, state, config).await }
            }
        };

        let router = if normalized.is_empty() {
            Router::<S>::new()
                .route("/", any(make_handler()))
                .fallback(make_handler())
        } else {
            let exact = normalized.clone();
            let trailing = format!("{normalized}/");
            let wildcard = format!("{normalized}/{{*rest}}");
            Router::<S>::new()
                .route(&exact, any(make_handler()))
                .route(&trailing, any(make_handler()))
                .route(&wildcard, any(make_handler()))
        };

        (router, handle)
    }
}

impl<TCtx, TCtxFn, TCtxFnMarker> Endpoint<TCtx, TCtxFn, TCtxFnMarker, ()>
where
    TCtx: Clone + Send + Sync + 'static,
    TCtxFnMarker: Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, (), TCtxFnMarker>,
{
    /// Mount at `prefix` as a plain Tower service for hosts that are not Axum, such as
    /// `hyper`, a Lambda runtime or another framework's fallback. `B` is the host's request body.
    /// The context function gets no Axum state.
    ///
    /// ```ignore
    /// let service = Endpoint::new(routes, |()| ctx.clone()).into_service::<hyper::body::Incoming>("/rspc");
    /// http1::Builder::new().serve_connection(io, TowerToHyperService::new(service)).await?;
    /// ```
    pub fn into_service<B>(self, prefix: &str) -> axum::routing::RouterIntoService<B> {
        self.mount(prefix).into_service()
    }
}

fn unavailable_for_method(method: &Method) -> Response<Body> {
    let mut resp = unavailable_response();
    if method == Method::HEAD {
        resp.body_mut().clear();
    }
    resp.map(Body::from)
}

/// CTX-05 / RESUME-03: keep non-SSE responses of context-bound or resumable procedures private
/// by default, while honoring an explicitly staged `Cache-Control` on cache-eligible `GET`
/// queries and always merging declared `Vary` names.
fn apply_private_headers<TCtx>(
    headers: &mut axum::http::HeaderMap,
    method: &Method,
    mapping: &HttpMapping,
    procedure: &Procedure<TCtx>,
    preserve_cache_control: bool,
) {
    if preserve_cache_control {
        apply_context_vary(headers, method, mapping, procedure.context());
    } else {
        apply_context_headers(headers, method, mapping, procedure.context());
    }
    if procedure.is_resumable() {
        apply_resumable_headers(headers, method);
    }
}

fn merge_staged_fields(
    target: &mut axum::http::HeaderMap,
    mut fields: axum::http::HeaderMap,
    allow_cache_directives: bool,
) {
    if fields.contains_key(header::VARY) {
        let vary: Vec<String> = fields
            .get_all(header::VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_owned)
            .collect();
        fields.remove(header::VARY);
        append_vary(target, vary.iter().map(String::as_str));
    }
    if !allow_cache_directives {
        strip_cache_directive_headers(&mut fields);
    }
    target.extend(fields);
}

async fn handle_request<TCtx, TCtxFn, TCtxFnMarker, TState>(
    req: Request,
    state: TState,
    config: Arc<EndpointConfig<TCtx, TCtxFn>>,
) -> Response<Body>
where
    TCtx: Clone + Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, TState, TCtxFnMarker>,
    TState: Send + Sync + 'static,
{
    let matched = lookup_procedure_with_key(&config.prefix, req.uri().path(), &config.procedures);
    let Some((key, procedure)) = matched else {
        return if config.shutdown.is_shutting_down() {
            unavailable_for_method(req.method())
        } else {
            not_found_response(req.method() == Method::HEAD).map(Body::from)
        };
    };
    let trace_id = config.alloc_trace_id();
    let recorder = config.observers.start(key, procedure.kind(), trace_id);
    let span = recorder.span.clone();
    let (response, http_cacheable) =
        handle_matched_request(req, state, &config, procedure, trace_id, recorder)
            .instrument(span)
            .await;
    attach_trace_id(
        response,
        trace_id,
        config.expose_trace_id_header && !http_cacheable,
    )
}

async fn handle_matched_request<TCtx, TCtxFn, TCtxFnMarker, TState>(
    req: Request,
    state: TState,
    config: &EndpointConfig<TCtx, TCtxFn>,
    procedure: &Procedure<TCtx>,
    trace_id: Option<u64>,
    mut recorder: CallRecorder,
) -> (Response<Body>, bool)
where
    TCtx: Clone + Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, TState, TCtxFnMarker>,
    TState: Send + Sync + 'static,
{
    let (parts, mut body) = req.into_parts();
    let method = parts.method.clone();
    let reject = |mut resp: Response<Vec<u8>>, mut recorder: CallRecorder| {
        record_json_response(&mut recorder, &resp, classify_response(&resp), None);
        apply_private_headers(
            resp.headers_mut(),
            &method,
            &config.mapping,
            procedure,
            false,
        );
        (resp.map(Body::from), false)
    };
    // LIM-04: reject new calls immediately during graceful shutdown without reading body or
    // running application code.
    if config.shutdown.is_shutting_down() {
        let mut resp = unavailable_response();
        if method == Method::HEAD {
            resp.body_mut().clear();
        }
        return reject(resp, recorder);
    }

    // ORD-01 steps 1 to 5 (pure sans-I/O check via rspc-http; runs no application code).
    let (raw_json, candidates, limits) =
        match evaluate_matched_head(&parts, procedure, config.body_limit) {
            HeadDecision::Respond(resp) => return reject(resp, recorder),
            HeadDecision::Ready { raw_json, .. } => (raw_json, Vec::new(), config.single_flight),
            HeadDecision::ReadBody {
                body: mut reader, ..
            } => {
                while let Some(frame) = body.frame().await {
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(err) => {
                            tracing::warn!(error = %err, "failed reading request body");
                            return reject(reader.fail_io(), recorder);
                        }
                    };
                    if let Ok(data) = frame.into_data()
                        && let Err(resp) = reader.push(&data)
                    {
                        return reject(resp, recorder);
                    }
                }
                let post = match reader.finish() {
                    Ok(post) => post,
                    Err(resp) => return reject(resp, recorder),
                };
                let limits = config
                    .single_flight
                    .for_request(post.max_reads, post.timeout_ms);
                (Cow::Owned(post.input), post.candidates, limits)
            }
        };

    let allow_http_cache = method == Method::GET && procedure.kind() == ProcedureKind::Query;
    let expected_etag = (procedure.kind() == ProcedureKind::Query)
        .then(|| extract_validator_etag(&parts.headers))
        .flatten();
    let if_none_match = allow_http_cache
        .then(|| extract_if_none_match(&parts.headers))
        .flatten();

    if let Some(event) = recorder.event() {
        event.input_json = Some(truncate_utf8_preview(&raw_json));
        if !candidates.is_empty() {
            event.single_flight = Some(SingleFlightSummary {
                offered: candidates.len(),
                skipped: candidates.len(),
                ..Default::default()
            });
        }
    }

    let mut snapshot = None;
    let refresh = !candidates.is_empty() && limits.limits.enabled(limits.timeout);
    let prepared = config.mapping.prepare(procedure, &parts.headers);
    let response = run_call(
        config,
        procedure,
        raw_json,
        prepared,
        || async {
            let headers = refresh.then(|| parts.headers.clone());
            let ctx = config.ctx_fn.exec(parts, &state).await?;
            if let Some(headers) = headers {
                // A clone panic must not fail the write.
                snapshot = std::panic::catch_unwind(AssertUnwindSafe(|| (ctx.clone(), headers)))
                    .inspect_err(|_| {
                        tracing::warn!("skipping single-flight reads after a context clone panic")
                    })
                    .ok();
            }
            Ok(ctx)
        },
        recorder,
        None,
        expected_etag,
        allow_http_cache,
        if_none_match.as_deref(),
    )
    .await;
    match response {
        CallResponse::Json(mut response, mut meta) => {
            let wanted = !candidates.is_empty();
            if response.headers().contains_key(header::SET_COOKIE) {
                // Reads would run with the previous session or workspace.
                strip_cache_directive_headers(response.headers_mut());
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(rspc_http::JSON_PRIVATE_CACHE_CONTROL),
                );
                if wanted {
                    refresh_diagnostic(trace_id, None, "set-cookie", None);
                }
            } else if response.status().is_success() && wanted {
                if let Some(source) = snapshot.as_ref().filter(|_| refresh) {
                    let span = single_flight_span(candidates.len());
                    let summary = refresh_queries(
                        config,
                        procedure,
                        &candidates,
                        limits,
                        source,
                        trace_id,
                        &meta,
                        &mut response,
                    )
                    .instrument(span.clone())
                    .await;
                    summary.record(&span);
                    if let Some(event) = meta.write.as_mut().and_then(CallRecorder::event) {
                        event.single_flight = Some(summary);
                    }
                } else {
                    refresh_diagnostic(trace_id, None, "disabled-budget", None);
                }
            }

            apply_private_headers(
                response.headers_mut(),
                &method,
                &config.mapping,
                procedure,
                meta.staged_cache_control,
            );
            (response.map(Body::from), meta.http_cacheable)
        }
        CallResponse::Subscription(mut response) => {
            // CTX-05: contextual SSE streams are private, no-store, no-transform and vary on GET.
            apply_context_sse_headers(
                response.headers_mut(),
                &method,
                &config.mapping,
                procedure.context(),
            );
            // RESUME-03: resumable streams are private and vary on the resume position.
            if procedure.is_resumable() {
                apply_resumable_sse_headers(response.headers_mut(), &method);
            }
            (response, false)
        }
        CallResponse::RefreshSkipped => unreachable!("primary calls have no refresh budget"),
    }
}

// Keep the event schema independent of application data and request metadata.
pub(crate) fn refresh_diagnostic(
    trace_id: Option<u64>,
    index: Option<usize>,
    reason: &'static str,
    detail: Option<&str>,
) {
    if reason == "read-panicked" {
        tracing::warn!(
            target: "rspc::single_flight",
            trace_id,
            index,
            reason,
            "single-flight read panicked"
        );
    } else {
        tracing::debug!(
            target: "rspc::single_flight",
            trace_id,
            index,
            reason,
            detail,
            "single-flight read"
        );
    }
}

/// Reuse ordinary call admission and authorization after the write has completed.
#[allow(clippy::too_many_arguments)]
async fn refresh_queries<'a, TCtx: Clone, TCtxFn>(
    config: &'a EndpointConfig<TCtx, TCtxFn>,
    mutation: &'a Procedure<TCtx>,
    candidates: &'a [Candidate],
    limits: SingleFlight,
    (root, headers): &'a (TCtx, axum::http::HeaderMap),
    trace_id: Option<u64>,
    meta: &'a UnaryMeta,
    response: &mut Response<Vec<u8>>,
) -> SingleFlightSummary {
    let exhausted = Arc::new(AtomicBool::new(false));
    let read = |read: Read<'a, TCtx>| {
        let mut recorder =
            config
                .observers
                .start(read.key, ProcedureKind::Query, config.alloc_trace_id());
        let span = recorder.span.clone();
        recorder.inline_read(trace_id, &exhausted);
        if let Some(event) = recorder.event() {
            event.input_json = Some(truncate_utf8_preview(&read.input));
        }
        let prepared = span.in_scope(|| config.mapping.prepare(read.procedure, headers));
        let call = run_call(
            config,
            read.procedure,
            read.input,
            prepared,
            || std::future::ready(Ok(root.clone())),
            recorder,
            Some(read.budget),
            read.etag,
            false,
            None,
        );
        async move {
            let CallResponse::Json(reply, meta) = call.instrument(span).await else {
                return ReadReply {
                    limit_exceeded: true,
                    ..ReadReply::default()
                };
            };
            ReadReply {
                ok: reply.status().is_success(),
                json: String::from_utf8(reply.into_body()).unwrap_or_default(),
                limit_exceeded: false,
                fresh: meta.fresh,
                unchanged: meta.unchanged,
                data_json: meta.data_json,
            }
        }
    };
    let mut shutdown = config.shutdown.subscribe();
    let deadline = tokio::time::Instant::now() + limits.timeout;
    let stop = async move {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|&stopping| stopping) => "shutdown",
            _ = tokio::time::sleep_until(deadline) => "deadline",
        }
    };
    let limit = mutation
        .policy()
        .response_limit
        .unwrap_or(config.response_limit);
    // The supervised write has finished and released both guards. Dropping
    // the HTTP handler now only cancels the optional query futures.
    let reads = Epilogue {
        procedures: &config.procedures,
        context: mutation.context(),
        versioned: is_versioned(mutation),
        change: meta.change.as_ref(),
        candidates,
        skip: meta.skip_single_flight,
        limits: limits.limits,
    }
    .run(
        RefreshBudget::new(response.body().len(), limit, limits.limits.response_limit),
        || config.refresh_limiter.try_acquire(),
        read,
        stop,
        |index, reason, detail| {
            // A read dropped by its budget is skipped. One dropped by a disconnected request or a
            // shutdown is a genuine cancellation.
            if index.is_none() && matches!(reason, "deadline" | "response-limit") {
                exhausted.store(true, Ordering::Relaxed);
            }
            refresh_diagnostic(trace_id, index, reason, detail);
        },
    );
    match AssertUnwindSafe(reads).catch_unwind().await {
        Ok(reads) => {
            let summary = reads.summary(candidates.len());
            apply_refreshed(response, reads);
            summary
        }
        Err(_) => {
            tracing::error!("single-flight processing panicked");
            SingleFlightSummary {
                offered: candidates.len(),
                skipped: candidates.len(),
                ..Default::default()
            }
        }
    }
}

#[derive(Default)]
struct UnaryMeta {
    // Defer only observed writes with offers. A disconnected caller still gets the
    // completed write outcome when the optional refresh futures are dropped.
    write: Option<CallRecorder>,
    fresh: Option<QueryFreshness>,
    change: Option<ChangeEvent>,
    unchanged: bool,
    data_json: Option<String>,
    skip_single_flight: bool,
    staged_cache_control: bool,
    http_cacheable: bool,
}

/// Keep unary bytes available until the request driver commits the HTTP response.
/// Subscription setup failures also use JSON, before the SSE stream starts.
enum CallResponse {
    Json(Response<Vec<u8>>, Box<UnaryMeta>),
    Subscription(Response<Body>),
    RefreshSkipped,
}

/// Keep the same panic-safe drop behavior while awaiting setup as in the SSE body.
struct PendingSubscription(Option<ProcedureStream>);

impl Drop for PendingSubscription {
    fn drop(&mut self) {
        if let Some(stream) = self.0.take() {
            drop_procedure_stream(stream);
        }
    }
}

fn unavailable(mut recorder: CallRecorder) -> CallResponse {
    recorder.finish(Some(503), CallOutcome::Unavailable);
    CallResponse::Json(unavailable_response(), Box::default())
}

/// Execute one resolved procedure. The caller owns routing and HTTP response headers.
/// Prepare context with this target's mapping. Context construction must start inside
/// `build_context` so it runs after admission and inside the panic boundary.
#[allow(clippy::too_many_arguments)]
async fn run_call<TCtx, TCtxFn, Fut>(
    config: &EndpointConfig<TCtx, TCtxFn>,
    procedure: &Procedure<TCtx>,
    raw_json: Cow<'_, str>,
    prepared: Result<PreparedCall<TCtx>, PrepareRejection>,
    build_context: impl FnOnce() -> Fut,
    mut recorder: CallRecorder,
    refresh_limit: Option<usize>,
    expected_etag: Option<String>,
    allow_http_cache: bool,
    if_none_match: Option<&str>,
) -> CallResponse
where
    Fut: Future<Output = Result<TCtx, ()>>,
{
    let kind = procedure.kind();
    let policy = procedure.policy();
    let effective_timeout = policy.timeout.unwrap_or(config.timeout);
    let effective_response_limit = policy.response_limit.unwrap_or(config.response_limit);
    let is_supervised = kind == ProcedureKind::Mutation
        && policy
            .supervise_mutations
            .unwrap_or(config.supervise_mutations);

    // CTX-03 / RESUME-03: reject invalid context or Last-Event-ID before acquiring permits or
    // polling the context.
    let prepared_call = match prepared {
        Ok(call) => call,
        Err(rejection) => {
            let (resp, log_err) = clamp_prepare_rejection(rejection, effective_response_limit);
            record_json_response(&mut recorder, &resp, classify_response(&resp), log_err);
            return CallResponse::Json(resp, Box::default());
        }
    };

    // LIM-03: enforce concurrent mutation limit before running context construction.
    let Ok(mutation_permit) =
        rspc_protocol::admit(kind, policy, config.mutation_limiter_for(is_supervised))
    else {
        return unavailable(recorder);
    };

    // LIM-04: register in-flight supervised mutations with Dekker ordering against shutdown, and
    // re-check shutdown for other requests in case shutdown began while reading a request body.
    let in_flight_guard = if is_supervised {
        let Some(guard) = config.shutdown.try_enter_supervised_mutation() else {
            return unavailable(recorder);
        };
        Some(guard)
    } else {
        if config.shutdown.is_shutting_down() {
            return unavailable(recorder);
        }
        None
    };

    let unary_deadline = (kind != ProcedureKind::Subscription)
        .then(|| effective_timeout.map(|dur| tokio::time::Instant::now() + dur))
        .flatten();
    let mut pending = None;
    let prepare = async {
        // ORD-01 step 7 / ORD-03: catch both synchronous and asynchronous factory panics.
        let ctx = AssertUnwindSafe(async {
            let mut ctx = build_context()
                .await
                .map_err(|()| Frame::internal("context construction failed"))?;
            if refresh_limit.is_none()
                && let Some(install) = &config.response_meta
            {
                let (owner, reply) = PendingResponse::new();
                install(&mut ctx, reply);
                pending = Some(owner);
            }
            Ok(ctx)
        })
        .catch_unwind()
        .await
        .map_err(|payload| {
            Frame::internal(format!(
                "context setup panicked: {}",
                format_panic(payload.as_ref())
            ))
        })??;

        let mut stream = prepared_call.exec(
            ctx,
            rspc_procedure::DynInput::new_json(raw_json.into_owned()),
        );

        if kind == ProcedureKind::Subscription {
            let mut pending = PendingSubscription(None);
            pending
                .0
                .insert(stream)
                .setup()
                .await
                .map_err(|err| Frame::error(err, effective_response_limit))?;
            return pending
                .0
                .take()
                .ok_or_else(|| Frame::internal("missing subscription after setup"));
        }
        if let Some(err) = stream.take_immediate_error() {
            drop_procedure_stream(stream);
            return Err(Frame::error(err, effective_response_limit));
        }
        Ok(stream)
    };
    let prepared = if kind == ProcedureKind::Subscription {
        let mut shutdown = config.shutdown.subscribe();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|&stopping| stopping) => return unavailable(recorder),
            _ = tokio::time::sleep(config.subscription_setup_timeout) => Err(Frame::timeout()),
            result = prepare => result,
        }
    } else if let Some(deadline) = unary_deadline {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => Err(Frame::timeout()),
            result = prepare => result,
        }
    } else {
        prepare.await
    };
    let stream = match prepared {
        Ok(stream) => stream,
        Err(frame) => return finish_json(frame, recorder, pending, false, None),
    };

    // Supervised mutations already hold their shutdown guard.
    if in_flight_guard.is_none() && config.shutdown.is_shutting_down() {
        drop_procedure_stream(stream);
        return unavailable(recorder);
    }
    if kind == ProcedureKind::Subscription {
        if !config.trace_subscription_streams {
            recorder.span.finish(CallOutcome::Ok);
        }
        let mut response = handle_subscription(
            stream,
            config.keep_alive,
            effective_response_limit,
            procedure.is_resumable(),
            config.shutdown.subscribe(),
            Some(recorder),
        );
        if let Some(fields) = pending.and_then(|owner| owner.seal(rspc_protocol::Outcome::Ok)) {
            if fields.contains_key(header::SET_COOKIE) {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store, no-transform"),
                );
            }
            merge_staged_fields(response.headers_mut(), fields, false);
        }
        return CallResponse::Subscription(response);
    }

    let tighter = refresh_limit
        .filter(|&remaining| remaining < effective_response_limit.unwrap_or(usize::MAX));
    let call = rspc_protocol::Call::new_with_etag(
        stream,
        kind,
        tighter.or(effective_response_limit),
        expected_etag,
    )
    .on_drop_panic(log_drop_panic);
    let if_none_match = if_none_match.map(str::to_owned);
    let unary = async move {
        let frame = call
            .unary(unary_deadline.map(tokio::time::sleep_until))
            .await;
        finish_unary(
            frame,
            recorder,
            tighter.is_some(),
            pending,
            allow_http_cache,
            if_none_match.as_deref(),
        )
    };
    if let Some(guard) = in_flight_guard {
        let (tx, rx) = oneshot::channel();
        tokio::spawn(
            async move {
                let response = unary.await;
                drop(mutation_permit);
                drop(guard);
                let _ = tx.send(response);
            }
            .in_current_span(),
        );
        rx.await
            .unwrap_or_else(|_| CallResponse::Json(internal_error_response(), Box::default()))
    } else {
        let response = unary.await;
        drop(mutation_permit);
        response
    }
}

fn finish_unary(
    frame: rspc_protocol::Frame,
    mut recorder: CallRecorder,
    optional_limit: bool,
    pending: Option<PendingResponse>,
    allow_http_cache: bool,
    if_none_match: Option<&str>,
) -> CallResponse {
    if optional_limit && frame.limit_exceeded {
        recorder.finish(None, CallOutcome::RefreshSkipped);
        return CallResponse::RefreshSkipped;
    }
    finish_json(frame, recorder, pending, allow_http_cache, if_none_match)
}

fn finish_json(
    mut frame: rspc_protocol::Frame,
    mut recorder: CallRecorder,
    pending: Option<PendingResponse>,
    allow_http_cache: bool,
    if_none_match: Option<&str>,
) -> CallResponse {
    let fields = pending.and_then(|owner| owner.seal(frame.outcome));
    let has_set_cookie = fields
        .as_ref()
        .is_some_and(|f| f.contains_key(header::SET_COOKIE));
    let cache_eligible = allow_http_cache
        && frame.outcome == rspc_protocol::Outcome::Ok
        && !frame.unchanged
        && !has_set_cookie;
    let staged_cache_control = cache_eligible
        && fields
            .as_ref()
            .is_some_and(|f| f.contains_key(header::CACHE_CONTROL));
    let scoped_fresh = frame.outcome == rspc_protocol::Outcome::Ok
        && frame
            .fresh
            .as_ref()
            .and_then(|f| f.scope.as_ref())
            .is_some();
    let outcome = frame.outcome.into();
    let mut meta = UnaryMeta {
        write: None,
        fresh: frame.fresh.take(),
        change: frame.change.take(),
        unchanged: frame.unchanged,
        data_json: frame.data_json.take(),
        skip_single_flight: frame.skip_single_flight,
        staged_cache_control,
        http_cacheable: false,
    };
    let log = frame.log_error.take();
    let mut response = frame_response(frame);
    if scoped_fresh || meta.unchanged || has_set_cookie {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
        );
    }
    if let Some(fields) = fields {
        merge_staged_fields(response.headers_mut(), fields, cache_eligible);
    }
    meta.http_cacheable = cache_eligible && response_is_http_cacheable(response.headers());
    if meta.http_cacheable {
        apply_http_cache_validator(&mut response, if_none_match);
    }
    record_json_response(&mut recorder, &response, outcome, log);
    if let Some(event) = recorder.event() {
        event.unchanged = meta.unchanged;
        if event.single_flight.is_some() && outcome == CallOutcome::Ok {
            meta.write = Some(recorder);
        }
    }
    CallResponse::Json(response, Box::new(meta))
}

/// Drop the procedure stream, containing any panic from an application `Drop` impl (`ORD-03`).
///
/// A panicking destructor must not unwind through the handler or the response body and close the
/// connection with no response; it is logged instead (`ENV-06`: the payload never reaches the
/// client).
fn drop_procedure_stream(stream: ProcedureStream) {
    if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(stream))) {
        log_drop_panic(format_panic(payload.as_ref()));
    }
}

fn log_drop_panic(panic: &str) {
    tracing::error!(%panic, "dropping procedure stream panicked");
}

fn handle_subscription(
    stream: ProcedureStream,
    keep_alive: Duration,
    response_limit: Option<usize>,
    resumable: bool,
    mut shutdown_rx: watch::Receiver<bool>,
    recorder: Option<CallRecorder>,
) -> Response<Body> {
    let shutdown_wait: Pin<Box<dyn Future<Output = bool> + Send>> = Box::pin(async move {
        shutdown_rx
            .wait_for(|&shutting_down| shutting_down)
            .await
            .is_ok()
    });
    let sse = Sse::new(SseEnvelopeStream {
        stream: Some(stream),
        framer: SseFramer::with_frame_limit(response_limit).resumable(resumable),
        shutdown_wait: Some(shutdown_wait),
        recorder,
    })
    .keep_alive(KeepAlive::new().interval(keep_alive).text("keepalive"));

    let mut resp = sse.into_response();
    // SSE-01: explicit headers to prevent proxy buffering or transformation.
    apply_sse_headers(resp.headers_mut());
    resp
}

struct SseEnvelopeStream {
    stream: Option<ProcedureStream>,
    framer: SseFramer,
    shutdown_wait: Option<Pin<Box<dyn Future<Output = bool> + Send>>>,
    recorder: Option<CallRecorder>,
}

impl Stream for SseEnvelopeStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let _entered = this.enter();
        if this.stream.is_none() {
            return Poll::Ready(None);
        }

        if let Some(shutdown_wait) = this.shutdown_wait.as_mut()
            && let Poll::Ready(triggered) = shutdown_wait.as_mut().poll(cx)
        {
            this.shutdown_wait = None;
            if triggered {
                // LIM-04 / SSE-06: graceful shutdown emits terminal Unavailable and drops
                // the procedure stream (containing any application Drop panic).
                this.take_stream();
                if let Some(mut rec) = this.recorder.take() {
                    rec.finish(Some(200), CallOutcome::Unavailable);
                }
                if let Some(frame) = this.framer.on_shutdown() {
                    return Poll::Ready(Some(Ok(Event::default().data(frame.data))));
                }
                return Poll::Ready(None);
            }
        }

        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(None);
        };

        let item = match stream.poll_next(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(item) => item,
        };

        let Some(frame) = this.framer.on_next(item) else {
            this.take_stream();
            return Poll::Ready(None);
        };

        if let Some(msg) = &frame.log_error {
            tracing::error!("{msg}");
        }
        if frame.is_terminal {
            // SSE-05 / SSE-06 / SSE-07: drop procedure immediately on terminal frame. The drop is
            // contained (`ORD-03`) so a panicking application `Drop` impl cannot swallow the
            // terminal frame.
            this.take_stream();
            if let Some(mut rec) = this.recorder.take() {
                let outcome = frame.outcome.into();
                rec.finish(Some(200), outcome);
                if let Some(event) = rec.event() {
                    if matches!(
                        outcome,
                        CallOutcome::MiddlewareError | CallOutcome::DomainError
                    ) {
                        event.output_json = Some(truncate_utf8_preview(&frame.data));
                    }
                    event.internal_error = frame.log_error;
                }
            }
        } else if let Some(event) = this.recorder.as_mut().and_then(CallRecorder::event) {
            event.items_emitted = event.items_emitted.saturating_add(1);
        }
        let mut event = Event::default();
        if let Some(id) = frame.event_id {
            event = event.id(id);
        }
        Poll::Ready(Some(Ok(event.data(frame.data))))
    }
}

impl SseEnvelopeStream {
    fn enter(&self) -> Option<tracing::span::EnteredSpan> {
        self.recorder.as_ref().map(|rec| rec.span.clone().entered())
    }

    /// Drop the procedure stream, containing any panic from an application `Drop` impl so a
    /// terminal frame is still delivered (`ORD-03`, `SSE-07`).
    fn take_stream(&mut self) {
        if let Some(stream) = self.stream.take() {
            drop_procedure_stream(stream);
        }
    }
}

impl Drop for SseEnvelopeStream {
    fn drop(&mut self) {
        // `CANCEL-01`: the client closed the connection, so the procedure is dropped. Contain
        // application `Drop` panics so they cannot unwind through the connection task.
        let _entered = self.enter();
        self.take_stream();
        self.recorder.take();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    struct PendingPanicOnDrop;

    impl Stream for PendingPanicOnDrop {
        type Item = Result<u32, rspc_procedure::ProcedureError>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    impl Drop for PendingPanicOnDrop {
        fn drop(&mut self) {
            panic!("TOP_SECRET_DISCONNECT_DROP_PANIC");
        }
    }

    #[tokio::test]
    async fn saturated_refresh_pool_skips_work_and_disconnect_releases_read_permits() {
        #[derive(rspc::Tag)]
        enum WaitTag {
            Item,
        }
        async fn wait(_: ()) -> Result<(), String> {
            std::future::pending().await
        }
        async fn write(_: ()) -> Result<(), String> {
            Ok(())
        }
        let (procedures, _) = rspc::Router::new()
            .single_flight(true)
            .procedure("wait", rspc::query(wait).reads([WaitTag::Item]))
            .procedure("write", rspc::mutation(write).writes([WaitTag::Item]))
            .build()
            .unwrap();
        let (config, shutdown) = Endpoint::<_, _, _, ()>::new(procedures, |()| ())
            .supervise_mutations(false)
            .single_flight(SingleFlight::new().max_concurrent_reads(1))
            .build_config("/rpc");
        assert_eq!(config.refresh_limiter.limit(), 1);
        let request = || {
            Request::post("/rpc/write")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"input":null,"refresh":[{"path":["wait"],"input":null}]}"#,
                ))
                .unwrap()
        };
        let permits: Vec<_> = (0..config.refresh_limiter.limit())
            .map(|_| config.refresh_limiter.try_acquire().unwrap())
            .collect();
        let response = handle_request(request(), (), config.clone())
            .now_or_never()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            body.as_ref(),
            br#"{"type":"ok","data":null,"change":{"tags":["WaitTag/Item"]}}"#
        );
        drop(permits);

        let mut pending = Box::pin(handle_request(request(), (), config.clone()));
        assert!(pending.as_mut().now_or_never().is_none());
        assert_eq!(config.refresh_limiter.active(), 1);
        drop(pending);
        assert_eq!(config.refresh_limiter.active(), 0);

        // A completed mutation must still reach the caller when shutdown cancels its read.
        let mut pending = Box::pin(handle_request(request(), (), config.clone()));
        assert!(pending.as_mut().now_or_never().is_none());
        assert_eq!(config.refresh_limiter.active(), 1);
        shutdown.begin_shutdown();
        let response = pending.await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert_eq!(config.refresh_limiter.active(), 0);
    }

    #[tokio::test]
    async fn resolved_calls_build_independent_contexts_and_release_mutation_guards() {
        use rspc::{CallContext, middleware::Layer};
        use rspc_http::HttpContext;

        #[derive(Clone)]
        struct Root(usize);
        struct Tenant(String);
        impl CallContext for Tenant {
            const KEY: &'static str = "tenant";
            const SENSITIVE: bool = false;

            fn parse(value: &str) -> Result<Self, &'static str> {
                Ok(Self(value.to_owned()))
            }
        }

        let (procedures, _) = rspc::Router::<Root>::new()
            .procedure(
                "write",
                rspc::Procedure::builder::<String>()
                    .mutation(|_: Root, _: ()| async move { Ok(()) }),
            )
            .procedure(
                "read",
                rspc::Procedure::builder::<String>()
                    .with(Layer::<Root, String, Tenant, Infallible>::map(
                        |ctx, tenant| async move { Ok(format!("{}-{}", tenant.0, ctx.0)) },
                    ))
                    .query(|name, _: ()| async move { Ok(name) }),
            )
            .build()
            .unwrap();
        let routes = HttpContext::new()
            .header::<Tenant>("x-tenant")
            .bind(procedures)
            .unwrap();
        let next = Arc::new(AtomicUsize::new(0));
        let (config, shutdown) = Endpoint::<_, _, _, ()>::new(routes, move |()| {
            Root(next.fetch_add(1, Ordering::Relaxed))
        })
        .supervise_mutations(true)
        .max_concurrent_mutations(Some(1))
        .build_config("");

        // No HTTP request or URI. Each target must use its own context and header chain.
        let call = async |key: &str, headers: &axum::http::HeaderMap| {
            let procedure = config.procedures.get(key).unwrap();
            let response = run_call(
                &config,
                procedure,
                Cow::Borrowed("null"),
                config.mapping.prepare(procedure, headers),
                || std::future::ready(Ok((config.ctx_fn)(()))),
                config.observers.start(key, procedure.kind(), None),
                None,
                None,
                false,
                None,
            )
            .await;
            let CallResponse::Json(response, _) = response else {
                panic!("expected unary response")
            };
            response
        };
        let mut headers = axum::http::HeaderMap::new();
        let write = call("write", &headers).await;
        assert_eq!(write.status(), StatusCode::OK);
        assert_eq!(shutdown.in_flight_mutations(), 0);
        assert_eq!(config.mutation_limiter_for(true).unwrap().active(), 0);
        assert_eq!(
            call("read", &headers).await.status(),
            StatusCode::BAD_REQUEST
        );
        headers.insert("x-tenant", HeaderValue::from_static("acme"));
        let read = call("read", &headers).await;
        assert_eq!(read.body(), br#"{"type":"ok","data":"acme-1"}"#);
    }

    #[tokio::test(start_paused = true)]
    async fn setup_deadline_covers_context_and_contains_pending_drop_panics() {
        let (procedures, _) = rspc::Router::<()>::new()
            .subscription("events", |()| async {
                let _guard = PendingPanicOnDrop;
                std::future::pending::<
                    Result<futures_util::stream::Empty<Result<u32, String>>, String>,
                >()
                .await
            })
            .build()
            .unwrap();
        let (config, _shutdown) =
            Endpoint::<_, _, _, ()>::new(procedures, |()| ()).build_config("");
        for stall_context in [true, false] {
            let start = tokio::time::Instant::now();
            let procedure = &config.procedures["events"];
            let prepared = config
                .mapping
                .prepare(procedure, &axum::http::HeaderMap::new());
            let response = run_call(
                &config,
                procedure,
                Cow::Borrowed("null"),
                prepared,
                || async {
                    if stall_context {
                        std::future::pending::<()>().await;
                    }
                    Ok(())
                },
                config.observers.start("events", procedure.kind(), None),
                None,
                None,
                false,
                None,
            );
            let CallResponse::Json(response, _) =
                tokio::time::timeout(Duration::from_secs(16), response)
                    .await
                    .unwrap()
            else {
                panic!("expected a pre-open timeout");
            };
            assert_eq!(start.elapsed(), Duration::from_secs(15));
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        }
    }

    #[tokio::test]
    async fn shutdown_before_sse_subscribe_is_retained_and_terminal() {
        let state = Arc::new(ShutdownState::new());
        let handle = ShutdownHandle {
            state: state.clone(),
        };
        assert!(!state.is_shutting_down());
        handle.shutdown().await;
        // Force shutdown into the gap after admission, while no receivers exist.
        let guard = Arc::new(());
        let held = guard.clone();
        let stream = ProcedureStream::from_future(async move {
            let _guard = held;
            std::future::pending::<Result<(), rspc::ProcedureError>>().await
        });
        let response = handle_subscription(
            stream,
            DEFAULT_KEEP_ALIVE,
            None,
            false,
            state.subscribe(),
            None,
        );
        let body = response
            .into_body()
            .collect()
            .now_or_never()
            .unwrap()
            .unwrap()
            .to_bytes();
        let body = std::str::from_utf8(&body).unwrap();
        assert_eq!(body.matches("data: ").count(), 1);
        assert!(body.contains("Unavailable"));
        assert_eq!(Arc::strong_count(&guard), 1);
    }

    #[test]
    fn mutation_cap_defaults_depend_on_supervise_mutations() {
        let (procedures, _) = rspc::Router::<()>::new().build().unwrap();

        let (cfg_default, _) = Endpoint::<(), _, _, ()>::new(&procedures, |()| {}).build_config("");
        assert!(cfg_default.mutation_limiter_for(false).is_none());
        assert_eq!(
            cfg_default
                .mutation_limiter_for(true)
                .expect("supervised mutations should default to a concurrency cap")
                .limit(),
            DEFAULT_MAX_CONCURRENT_MUTATIONS
        );

        let (cfg_opt_out, _) = Endpoint::<(), _, _, ()>::new(&procedures, |()| {})
            .supervise_mutations(true)
            .max_concurrent_mutations(None)
            .build_config("");
        assert!(cfg_opt_out.mutation_limiter_for(true).is_none());
        assert!(cfg_opt_out.mutation_limiter_for(false).is_none());

        let (cfg_explicit, _) = Endpoint::<(), _, _, ()>::new(&procedures, |()| {})
            .max_concurrent_mutations(Some(4))
            .build_config("");
        assert_eq!(
            cfg_explicit
                .mutation_limiter_for(false)
                .expect("explicit cap applies to unsupervised mutations too")
                .limit(),
            4
        );
        assert_eq!(
            cfg_explicit
                .mutation_limiter_for(true)
                .expect("explicit cap applies to supervised mutations")
                .limit(),
            4
        );
    }

    #[test]
    fn sse_envelope_stream_drop_contains_application_drop_panic() {
        let stream = ProcedureStream::from_stream(PendingPanicOnDrop);
        let envelope_stream = SseEnvelopeStream {
            stream: Some(stream),
            framer: SseFramer::new(),
            shutdown_wait: None,
            recorder: None,
        };
        // Dropping without reaching a terminal frame (client disconnect) must NOT unwind.
        drop(envelope_stream);
    }
}
