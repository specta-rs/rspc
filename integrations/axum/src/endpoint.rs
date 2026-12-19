use std::{
    borrow::{Borrow, Cow},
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
    time::{Duration, Instant},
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
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use http_body_util::BodyExt;
use rspc_http::{
    HeadDecision, HeaderMapLookup, InfinitePageRefresh, JSON_PRIVATE_CACHE_CONTROL, SseFramer,
    apply_context_headers, apply_sse_headers, context_header_error_response, evaluate_head,
    extract_validator_etag, format_panic, frame_response, internal_error_response,
    lookup_procedure, lookup_procedure_with_key, matching_candidates_with_freshness,
    normalize_prefix, unavailable_response,
};
use rspc_procedure::{
    CallEvent, CallObserver, CallOutcome, ConcurrencyLimiter, ContextHeaderFailure,
    ParsedContextHeaders, Procedure, ProcedureKind, ProcedureStream, Procedures,
    freshness::{
        ChangeEvent, ChangeLog, DEFAULT_MAX_TAGS, QueryFreshness, Revision, compute_etag,
        normalize_and_collapse_tags,
    },
};
use rspc_protocol::Frame;
use tokio::sync::{Notify, oneshot, watch};

use crate::{ResponseMeta, extractors::TCtxFunc, response_meta::PendingResponse};

pub use rspc_http::{
    DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE, DEFAULT_MAX_CONCURRENT_MUTATIONS,
    DEFAULT_RESPONSE_LIMIT, DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT,
};

/// Default maximum number of cursor-chained pages refreshed inline for a paginated infinite query.
pub const DEFAULT_MAX_INFINITE_SFM_PAGES: usize = 5;

const TRACE_ID_HEADER: HeaderName = HeaderName::from_static("x-rspc-trace-id");
const MAX_OBSERVED_PAYLOAD_BYTES: usize = 4096;

/// Mount an rspc `Procedures` router at `prefix` (e.g. `"/rspc"` or `"/"`) with default settings
/// (2 MiB body limit, 8 MiB response limit, 15s subscription setup deadline, 15s SSE keepalive), ready to pass to
/// [`axum::Router::merge`].
pub fn endpoint<TCtx, TCtxFnMarker, TCtxFn, S>(
    prefix: &str,
    procedures: impl Borrow<Procedures<TCtx>>,
    ctx_fn: TCtxFn,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    TCtx: Clone + Send + Sync + 'static,
    TCtxFnMarker: Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, S, TCtxFnMarker>,
{
    Endpoint::new(procedures, ctx_fn).mount(prefix)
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

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.state.subscribe()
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

struct CallRecorder {
    observer: Arc<dyn CallObserver>,
    trace_id: u64,
    parent_trace_id: Option<u64>,
    key: Cow<'static, str>,
    kind: ProcedureKind,
    started_at: Instant,
    input_json: Option<String>,
    items_emitted: u64,
    finished: bool,
    refresh_exhausted: Option<Arc<AtomicBool>>,
}

impl CallRecorder {
    fn finish(
        mut self,
        http_status: Option<u16>,
        outcome: CallOutcome,
        output_json: Option<String>,
        internal_error: Option<String>,
    ) {
        self.emit(http_status, outcome, output_json, internal_error);
    }

    fn emit(
        &mut self,
        http_status: Option<u16>,
        outcome: CallOutcome,
        output_json: Option<String>,
        internal_error: Option<String>,
    ) {
        self.finished = true;
        let event = CallEvent {
            trace_id: self.trace_id,
            parent_trace_id: self.parent_trace_id,
            key: self.key.clone(),
            kind: self.kind,
            http_status,
            duration: self.started_at.elapsed(),
            items_emitted: self.items_emitted,
            outcome,
            input_json: self.input_json.take(),
            output_json,
            internal_error,
        };
        if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.observer.on_call(event);
        })) {
            let message = if outcome == CallOutcome::Cancelled {
                "CallObserver::on_call panicked on drop"
            } else {
                "CallObserver::on_call panicked"
            };
            tracing::error!(panic = %format_panic(payload.as_ref()), "{message}");
        }
    }
}

impl Drop for CallRecorder {
    fn drop(&mut self) {
        if !self.finished {
            let outcome = if self
                .refresh_exhausted
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                CallOutcome::RefreshSkipped
            } else {
                CallOutcome::Cancelled
            };
            self.emit(None, outcome, None, None);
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
    recorder: Option<CallRecorder>,
    response: &Response<Vec<u8>>,
    log_error: Option<String>,
) {
    if let Some(msg) = &log_error {
        tracing::error!("{msg}");
    }
    if let Some(mut rec) = recorder {
        let status = response.status();
        let (outcome, preview) = classify_json_outcome(status, response.body());
        if outcome == CallOutcome::Ok {
            rec.items_emitted = 1;
        }
        rec.finish(Some(status.as_u16()), outcome, preview, log_error);
    }
}

fn classify_json_outcome(status: StatusCode, body: &[u8]) -> (CallOutcome, Option<String>) {
    let preview = body_utf8_preview(body);
    if status == StatusCode::OK {
        return (CallOutcome::Ok, preview);
    }
    if body.starts_with(br#"{"type":"middleware_error""#) {
        return (CallOutcome::MiddlewareError, preview);
    }
    if body.starts_with(br#"{"type":"error""#) {
        return (CallOutcome::DomainError, preview);
    }
    if status == StatusCode::GATEWAY_TIMEOUT {
        return (CallOutcome::Timeout, None);
    }
    if status == StatusCode::BAD_REQUEST {
        return (CallOutcome::BadInput, preview);
    }
    (CallOutcome::Internal, None)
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
    max_reads: usize,
    concurrency: usize,
    max_concurrent_reads: usize,
    timeout: Duration,
    response_limit: usize,
    max_infinite_pages: usize,
}

impl Default for SingleFlight {
    fn default() -> Self {
        Self {
            max_reads: rspc_http::MAX_REFRESH_CANDIDATES,
            concurrency: 2,
            max_concurrent_reads: 64,
            timeout: Duration::from_millis(100),
            response_limit: rspc_http::DEFAULT_REFRESH_OUTPUT_LIMIT,
            max_infinite_pages: DEFAULT_MAX_INFINITE_SFM_PAGES,
        }
    }
}

impl SingleFlight {
    fn for_request(mut self, max_reads: usize, timeout_ms: Option<u64>) -> Self {
        self.max_reads = self.max_reads.min(max_reads);
        if let Some(ms) = timeout_ms {
            self.timeout = self.timeout.min(Duration::from_millis(ms));
        }
        self
    }

    /// Start with the default limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// Maximum matches per write (default 32). Zero disables inline reads.
    pub fn max_reads(mut self, count: usize) -> Self {
        self.max_reads = count;
        self
    }

    /// Parallel reads per write (default 2). Panics if zero.
    pub fn concurrency(mut self, count: usize) -> Self {
        assert!(count > 0, "single-flight concurrency must be positive");
        self.concurrency = count;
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
        self.response_limit = bytes;
        self
    }

    /// Maximum cursor-chained pages refreshed inline for a paginated infinite query (default 5).
    /// Zero disables inline infinite-query refresh.
    pub fn max_infinite_pages(mut self, pages: usize) -> Self {
        self.max_infinite_pages = pages;
        self
    }
}

type InstallResponseMeta<TCtx> = Box<dyn Fn(&mut TCtx, ResponseMeta) + Send + Sync>;

/// Configurable builder for an Axum router serving rspc procedures over HTTP + SSE.
pub struct Endpoint<TCtx, TCtxFn, TCtxFnMarker, S> {
    procedures: Procedures<TCtx>,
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
    observer: Option<Arc<dyn CallObserver>>,
    expose_trace_id_header: bool,
    phantom: PhantomData<fn() -> (TCtxFnMarker, S)>,
}

struct EndpointConfig<TCtx, TCtxFn> {
    prefix: Arc<str>,
    procedures: Procedures<TCtx>,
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
    observer: Option<Arc<dyn CallObserver>>,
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
        if self.observer.is_some() || self.expose_trace_id_header {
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
    pub fn new(procedures: impl Borrow<Procedures<TCtx>>, ctx_fn: TCtxFn) -> Self {
        Self {
            procedures: procedures.borrow().clone(),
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
            observer: None,
            expose_trace_id_header: false,
            phantom: PhantomData,
        }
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
    /// internal/serialization failures.
    pub fn observer(mut self, observer: Arc<dyn CallObserver>) -> Self {
        self.observer = Some(observer);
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
    /// request URI path — preventing double-slash aliasing (`/rspc//key`) and ensuring `/rspc`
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
            observer: self.observer,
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

fn unavailable_for_method(method: &Method) -> Response<Body> {
    let mut resp = unavailable_response();
    if method == Method::HEAD {
        resp.body_mut().clear();
    }
    resp.map(Body::from)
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
    let started_at = Instant::now();

    // LIM-04: reject new calls immediately during graceful shutdown without reading body or
    // running application code.
    if config.shutdown.is_shutting_down() {
        let mut resp = unavailable_for_method(req.method());
        if let Some(matched) =
            lookup_procedure(&config.prefix, req.uri().path(), &config.procedures)
        {
            apply_context_headers(resp.headers_mut(), req.method(), matched.context_headers());
        }
        return resp;
    }

    let (parts, mut body) = req.into_parts();
    let method = parts.method.clone();

    // ORD-01 steps 1 to 5 (pure sans-I/O check via rspc-http; runs no application code).
    let (procedure, raw_json, mut candidates, limits) = match evaluate_head(
        &config.prefix,
        &parts,
        &config.procedures,
        config.body_limit,
    ) {
        HeadDecision::Respond(mut resp) => {
            if let Some(matched) =
                lookup_procedure(&config.prefix, parts.uri.path(), &config.procedures)
            {
                apply_context_headers(resp.headers_mut(), &method, matched.context_headers());
            }
            return resp.map(Body::from);
        }
        HeadDecision::Ready {
            procedure,
            raw_json,
        } => (procedure, raw_json, Vec::new(), config.single_flight),
        HeadDecision::ReadBody {
            procedure,
            body: mut reader,
        } => {
            let reject_body = |mut resp: Response<Vec<u8>>| {
                apply_context_headers(resp.headers_mut(), &method, procedure.context_headers());
                resp.map(Body::from)
            };
            while let Some(frame) = body.frame().await {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        tracing::warn!(error = %err, "failed reading request body");
                        return reject_body(reader.fail_io());
                    }
                };
                if let Ok(data) = frame.into_data()
                    && let Err(resp) = reader.push(&data)
                {
                    return reject_body(resp);
                }
            }
            let post = match reader.finish() {
                Ok(post) => post,
                Err(resp) => return reject_body(resp),
            };
            let limits = config
                .single_flight
                .for_request(post.max_reads, post.timeout_ms);
            (procedure, Cow::Owned(post.input), post.candidates, limits)
        }
    };

    let expected_etag = (procedure.kind() == ProcedureKind::Query)
        .then(|| extract_validator_etag(&parts.headers))
        .flatten();

    let trace_id = config.alloc_trace_id();
    let recorder = config.observer.as_ref().and_then(|observer| {
        let (key, _) =
            lookup_procedure_with_key(&config.prefix, parts.uri.path(), &config.procedures)?;
        Some(CallRecorder {
            observer: Arc::clone(observer),
            trace_id: trace_id.unwrap_or(0),
            parent_trace_id: None,
            key: key.clone(),
            kind: procedure.kind(),
            started_at,
            input_json: Some(truncate_utf8_preview(&raw_json)),
            items_emitted: 0,
            finished: false,
            refresh_exhausted: None,
        })
    });

    let mut snapshot = None;
    let refresh = !candidates.is_empty()
        && limits.max_reads > 0
        && !limits.timeout.is_zero()
        && limits.response_limit > 0;
    let response = run_call(
        &config,
        procedure,
        raw_json,
        procedure.parse_context_header(&HeaderMapLookup(&parts.headers)),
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
    )
    .await;
    let response = match response {
        CallResponse::Json(mut response, meta) => {
            // A result offer is explicit: it stands even when this call wrote nothing.
            let has_refresh_trigger = response.status().is_success()
                && (!meta.invalidations.is_empty()
                    || meta.change.is_some()
                    || candidates.iter().any(|c| c.from.is_some()));
            // A changelog-backed scope whose receipt has no certified revision has no watermark
            // to hold inline reads to. Skip them; the client reconciles through normal reads.
            let degraded_receipt = procedure
                .freshness()
                .runtime
                .as_ref()
                .is_some_and(|rt| rt.changelog.is_some())
                && meta.change.as_ref().is_some_and(|c| {
                    c.scope.is_some() && c.rev.as_deref().and_then(Revision::parse).is_none()
                });
            if response.headers().contains_key(header::SET_COOKIE) {
                // Reads would run with the previous session or workspace.
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(rspc_http::JSON_PRIVATE_CACHE_CONTROL),
                );
                if !candidates.is_empty() {
                    refresh_diagnostic(trace_id, None, "set-cookie");
                }
            } else if degraded_receipt {
                if !candidates.is_empty() {
                    refresh_diagnostic(trace_id, None, "degraded-receipt");
                }
            } else if let Some(source) =
                snapshot.as_ref().filter(|_| refresh && has_refresh_trigger)
            {
                // Result offers take their input from the confirmed result. An evicting write
                // revokes access, so none of them may run.
                let offered = candidates.len();
                let evicts = meta.change.as_ref().is_some_and(|c| !c.evict.is_empty());
                rspc_http::resolve_result_offers(
                    &mut candidates,
                    (!evicts).then(|| response.body().as_slice()),
                );
                if candidates.len() < offered {
                    let reason = if evicts {
                        "result-evict"
                    } else {
                        "result-unresolved"
                    };
                    refresh_diagnostic(trace_id, None, reason);
                }
                let matches = matching_candidates_with_freshness(
                    &candidates,
                    &meta.invalidations,
                    meta.change.as_ref(),
                    &config.procedures,
                );
                let reads = refresh_queries(
                    &config,
                    procedure,
                    matches,
                    limits,
                    source,
                    trace_id,
                    meta.change.as_ref(),
                    &mut response,
                );
                if AssertUnwindSafe(reads).catch_unwind().await.is_err() {
                    tracing::error!("single-flight processing panicked");
                }
            } else if response.status().is_success() && !candidates.is_empty() {
                if !refresh {
                    refresh_diagnostic(trace_id, None, "disabled-budget");
                } else if !has_refresh_trigger {
                    refresh_diagnostic(trace_id, None, "no-hints");
                }
            }

            apply_context_headers(response.headers_mut(), &method, procedure.context_headers());
            response.map(Body::from)
        }
        CallResponse::Subscription(response) => response,
        CallResponse::RefreshSkipped => unreachable!("primary calls have no refresh budget"),
    };
    attach_trace_id(response, trace_id, config.expose_trace_id_header)
}

// Keep the event schema independent of application data and request metadata.
fn refresh_diagnostic(trace_id: Option<u64>, index: Option<usize>, reason: &'static str) {
    tracing::debug!(target: "rspc::single_flight", trace_id, index, reason, "single-flight read");
}

enum RefreshOutcome<'a> {
    /// The read, and for a result offer the input it was resolved to.
    Single(CallResponse, Option<&'a str>),
    Infinite {
        pages: Vec<InfinitePageRefresh>,
        fresh: Option<QueryFreshness>,
    },
    InfiniteFailed(&'static str),
}

/// Ensure an inline single-flight read meets or exceeds the committed mutation's revision
/// watermark. Self-healing: if a read is unversioned, from another scope/epoch, or behind the
/// mutation revision, skip embedding it so the client falls back to normal invalidation/refetch.
fn refresh_meets_watermark(
    fresh: Option<&QueryFreshness>,
    watermark: Option<(&str, &Revision)>,
) -> bool {
    let Some((mut_scope, mut_rev)) = watermark else {
        return true;
    };
    let Some(fresh) = fresh else {
        return false;
    };
    if fresh.scope.as_deref() != Some(mut_scope) {
        return false;
    }
    let Some(q_rev) = fresh.rev.as_deref().and_then(Revision::parse) else {
        return false;
    };
    q_rev.epoch == mut_rev.epoch && q_rev.seq >= mut_rev.seq
}

/// Reuse ordinary call admission and authorization after the write has completed.
#[allow(clippy::too_many_arguments)]
async fn refresh_queries<'a, TCtx: Clone, TCtxFn>(
    config: &EndpointConfig<TCtx, TCtxFn>,
    procedure: &Procedure<TCtx>,
    candidates: impl Iterator<Item = &'a rspc_http::Candidate>,
    limits: SingleFlight,
    (root, headers): &(TCtx, axum::http::HeaderMap),
    trace_id: Option<u64>,
    mutation_change: Option<&ChangeEvent>,
    response: &mut Response<Vec<u8>>,
) {
    let mutation_watermark = mutation_change.and_then(|c| {
        let scope = c.scope.as_deref()?;
        let rev = c.rev.as_deref().and_then(Revision::parse)?;
        Some((scope, rev))
    });
    let mut budget = rspc_http::RefreshBudget::new(
        response.body().len(),
        procedure
            .policy()
            .response_limit
            .unwrap_or(config.response_limit),
        limits.response_limit,
    );
    let mut shutdown = config.shutdown.subscribe();
    let deadline = tokio::time::Instant::now() + limits.timeout;
    let exhausted = config
        .observer
        .as_ref()
        .map(|_| Arc::new(AtomicBool::new(false)));
    let mut reads = FuturesUnordered::new();
    let mut candidates = candidates.peekable();
    if candidates.peek().is_none() {
        refresh_diagnostic(trace_id, None, "no-match");
        return;
    }
    let mut remaining_reads = limits.max_reads;
    let mut matches = candidates.filter_map(|candidate| {
        let Some((key, target)) = config
            .procedures
            .get_key_value(candidate.path.join(".").as_str())
        else {
            refresh_diagnostic(trace_id, Some(candidate.index), "unknown-query");
            return None;
        };
        if target.kind() != ProcedureKind::Query || target.policy().single_flight != Some(true) {
            refresh_diagnostic(trace_id, Some(candidate.index), "query-disabled");
            return None;
        }
        // Result offers skip the classifier, the only other place that compares canonical paths.
        if candidate.from.is_some()
            && !target.canonical_path().is_empty()
            && target.canonical_path() != candidate.path.as_slice()
        {
            refresh_diagnostic(trace_id, Some(candidate.index), "unknown-query");
            return None;
        }
        if !target.context_headers().iter().all(|q| {
            procedure
                .context_headers()
                .iter()
                .any(|m| m.spec.key == q.spec.key)
        }) {
            refresh_diagnostic(trace_id, Some(candidate.index), "context-mismatch");
            return None;
        }
        let needed_reads = if let Some(requested_pages) = candidate.pages {
            if limits.max_infinite_pages == 0 || target.freshness().cursor_stepper.is_none() {
                refresh_diagnostic(trace_id, Some(candidate.index), "infinite-disabled");
                return None;
            }
            if requested_pages > limits.max_infinite_pages {
                refresh_diagnostic(trace_id, Some(candidate.index), "infinite-page-limit");
                return None;
            }
            requested_pages
        } else {
            1
        };
        if needed_reads > remaining_reads {
            refresh_diagnostic(trace_id, Some(candidate.index), "read-limit");
            return None;
        }
        remaining_reads -= needed_reads;
        Some((candidate, key, target))
    });
    // The supervised write has finished and released both guards. Dropping
    // the HTTP handler now only cancels the optional query futures.
    while budget.remaining() > 0
        && !config.shutdown.is_shutting_down()
        && tokio::time::Instant::now() < deadline
    {
        while reads.len() < limits.concurrency {
            let Some((candidate, key, target)) = matches.next() else {
                break;
            };
            let Some(permit) = config.refresh_limiter.try_acquire() else {
                refresh_diagnostic(trace_id, Some(candidate.index), "capacity");
                continue;
            };

            let remaining = budget.remaining();
            let refresh_exhausted = exhausted.clone();
            let max_infinite_pages = limits.max_infinite_pages;
            let watermark = mutation_watermark.as_ref().map(|(s, r)| (*s, r));
            let make_recorder = |input: &str, ex: Option<Arc<AtomicBool>>| {
                config.observer.as_ref().map(|observer| CallRecorder {
                    observer: Arc::clone(observer),
                    trace_id: config.alloc_trace_id().unwrap_or(0),
                    parent_trace_id: trace_id,
                    key: key.clone(),
                    kind: ProcedureKind::Query,
                    started_at: Instant::now(),
                    input_json: Some(truncate_utf8_preview(input)),
                    items_emitted: 0,
                    finished: false,
                    refresh_exhausted: ex,
                })
            };
            reads.push(
                AssertUnwindSafe(async move {
                    let _permit = permit;
                    if let Some(requested_pages) = candidate.pages {
                        let Some(stepper) = target.freshness().cursor_stepper.as_ref() else {
                            return (
                                candidate.index,
                                RefreshOutcome::InfiniteFailed("infinite-disabled"),
                            );
                        };
                        let page_cap = requested_pages.min(max_infinite_pages);
                        let mut current_input = candidate.input.clone();
                        let mut page_results = Vec::with_capacity(page_cap);
                        let mut merged_tags: Vec<String> = Vec::new();
                        let mut composite_fresh: Option<QueryFreshness> = None;
                        let mut composite_epoch: Option<String> = None;
                        let mut min_page_rev: Option<Revision> = None;
                        let mut any_unversioned = false;
                        let mut etag_seed = String::new();

                        for page_idx in 0..page_cap {
                            let expected_etag =
                                candidate.etags.get(page_idx).and_then(|e| e.clone());
                            let outcome = run_call(
                                config,
                                target,
                                Cow::Borrowed(&current_input),
                                target.parse_context_header(&HeaderMapLookup(headers)),
                                || std::future::ready(Ok(root.clone())),
                                make_recorder(&current_input, refresh_exhausted.clone()),
                                Some(remaining),
                                expected_etag,
                            )
                            .await;
                            let CallResponse::Json(read, meta) = outcome else {
                                return (
                                    candidate.index,
                                    RefreshOutcome::InfiniteFailed("response-limit"),
                                );
                            };
                            let Some(data_json) =
                                meta.data_json.filter(|_| read.status().is_success())
                            else {
                                return (
                                    candidate.index,
                                    RefreshOutcome::InfiniteFailed("read-failed"),
                                );
                            };
                            let etag = if let Some(fresh) = meta.fresh {
                                merged_tags.extend(fresh.tags.iter().cloned());
                                let page_rev = fresh.rev.as_deref().and_then(Revision::parse);
                                let page_epoch = page_rev.as_ref().map(|r| r.epoch.clone());
                                if let Some(ref parsed) = page_rev {
                                    min_page_rev = Some(match min_page_rev.take() {
                                        Some(prev) if prev.seq <= parsed.seq => prev,
                                        _ => parsed.clone(),
                                    });
                                } else {
                                    any_unversioned = true;
                                }
                                if let Some(ref mut combined) = composite_fresh {
                                    if combined.scope != fresh.scope {
                                        return (
                                            candidate.index,
                                            RefreshOutcome::InfiniteFailed("inconsistent-scope"),
                                        );
                                    }
                                    if let (Some(exp_ep), Some(cur_ep)) =
                                        (&composite_epoch, &page_epoch)
                                        && exp_ep != cur_ep
                                    {
                                        return (
                                            candidate.index,
                                            RefreshOutcome::InfiniteFailed("inconsistent-epoch"),
                                        );
                                    }
                                    combined.max_age_ms = combined
                                        .max_age_ms
                                        .into_iter()
                                        .chain(fresh.max_age_ms)
                                        .min();
                                } else {
                                    composite_epoch = page_epoch;
                                    composite_fresh = Some(fresh.clone());
                                }
                                fresh.etag
                            } else {
                                any_unversioned = true;
                                compute_etag(data_json.as_bytes())
                            };
                            etag_seed.push_str(&etag);
                            etag_seed.push(':');

                            page_results.push(if meta.unchanged {
                                InfinitePageRefresh::Unchanged { etag }
                            } else {
                                InfinitePageRefresh::Changed {
                                    data_json: data_json.clone(),
                                    etag,
                                }
                            });

                            if page_idx + 1 < page_cap {
                                match stepper(&current_input, &data_json) {
                                    Ok(Some(next_input)) => current_input = next_input,
                                    Ok(None) => break,
                                    Err(err) => {
                                        tracing::warn!(
                                            target: "rspc::single_flight",
                                            trace_id,
                                            index = candidate.index,
                                            error = %err,
                                            "infinite SFM cursor stepper failed"
                                        );
                                        return (
                                            candidate.index,
                                            RefreshOutcome::InfiniteFailed("cursor-error"),
                                        );
                                    }
                                }
                            }
                        }

                        if let Some(ref mut fresh) = composite_fresh {
                            fresh.rev = if any_unversioned {
                                None
                            } else {
                                min_page_rev.map(|r| Revision::format(&r.epoch, r.seq))
                            };
                            let max_tags = target
                                .freshness()
                                .runtime
                                .as_ref()
                                .map_or(DEFAULT_MAX_TAGS, |r| r.max_tags);
                            fresh.tags = normalize_and_collapse_tags(merged_tags, max_tags);
                            fresh.etag = compute_etag(etag_seed.as_bytes());
                        }
                        if !refresh_meets_watermark(composite_fresh.as_ref(), watermark) {
                            return (
                                candidate.index,
                                RefreshOutcome::InfiniteFailed("stale-refresh"),
                            );
                        }
                        return (
                            candidate.index,
                            RefreshOutcome::Infinite {
                                pages: page_results,
                                fresh: composite_fresh,
                            },
                        );
                    }

                    let outcome = run_call(
                        config,
                        target,
                        Cow::Borrowed(&candidate.input),
                        target.parse_context_header(&HeaderMapLookup(headers)),
                        || std::future::ready(Ok(root.clone())),
                        make_recorder(&candidate.input, refresh_exhausted),
                        Some(remaining),
                        candidate.etag.clone(),
                    )
                    .await;
                    let echo = candidate.from.is_some().then_some(candidate.input.as_str());
                    (candidate.index, RefreshOutcome::Single(outcome, echo))
                })
                .catch_unwind(),
            );
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            next = reads.next() => match next {
                None => return,
                Some(Ok((index, RefreshOutcome::Single(CallResponse::RefreshSkipped, _)))) => {
                    refresh_diagnostic(trace_id, Some(index), "response-limit")
                }
                Some(Ok((index, RefreshOutcome::Single(CallResponse::Json(read, meta), echo)))) => {
                    let reason = if !read.status().is_success() {
                        "read-failed"
                    } else if !refresh_meets_watermark(
                        meta.fresh.as_ref(),
                        mutation_watermark.as_ref().map(|(s, r)| (*s, r)),
                    ) {
                        "stale-refresh"
                    } else if budget.append(response, &read, index, echo) {
                        "included"
                    } else {
                        "response-limit"
                    };
                    refresh_diagnostic(trace_id, Some(index), reason);
                }
                Some(Ok((index, RefreshOutcome::Infinite { pages, fresh }))) => {
                    let reason = if budget.append_infinite(response, index, &pages, fresh.as_ref()) {
                        "included"
                    } else {
                        "response-limit"
                    };
                    refresh_diagnostic(trace_id, Some(index), reason);
                }
                Some(Ok((index, RefreshOutcome::InfiniteFailed(reason)))) => {
                    refresh_diagnostic(trace_id, Some(index), reason);
                }
                Some(_) => tracing::warn!(target: "rspc::single_flight", trace_id, reason = "read-failed", "single-flight query failed"),
            }
        }
    }
    let reason = if budget.remaining() == 0 {
        "response-limit"
    } else if config.shutdown.is_shutting_down() {
        "shutdown"
    } else {
        "deadline"
    };
    // Mark pending observers before dropping their futures. A disconnected
    // request drops this scope earlier and remains a genuine cancellation.
    if !config.shutdown.is_shutting_down()
        && let Some(flag) = exhausted
    {
        flag.store(true, Ordering::Relaxed);
    }
    refresh_diagnostic(trace_id, None, reason);
}

#[derive(Default)]
struct UnaryMeta {
    invalidations: Vec<rspc_procedure::Invalidation>,
    fresh: Option<QueryFreshness>,
    change: Option<ChangeEvent>,
    unchanged: bool,
    data_json: Option<String>,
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

fn unavailable(recorder: Option<CallRecorder>) -> CallResponse {
    if let Some(rec) = recorder {
        rec.finish(Some(503), CallOutcome::Unavailable, None, None);
    }
    CallResponse::Json(unavailable_response(), Box::default())
}

/// Execute one resolved procedure. The caller owns routing and HTTP response headers.
/// Parse headers with this target's parser. Context construction must start inside
/// `build_context` so it runs after admission and inside the panic boundary.
#[allow(clippy::too_many_arguments)]
async fn run_call<TCtx, TCtxFn, Fut>(
    config: &EndpointConfig<TCtx, TCtxFn>,
    procedure: &Procedure<TCtx>,
    raw_json: Cow<'_, str>,
    headers: Result<ParsedContextHeaders, ContextHeaderFailure>,
    build_context: impl FnOnce() -> Fut,
    recorder: Option<CallRecorder>,
    refresh_limit: Option<usize>,
    expected_etag: Option<String>,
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

    // CTX-03: reject invalid headers before acquiring permits or polling the context.
    let parsed_context_headers = match headers {
        Ok(parsed) => parsed,
        Err(failure) => {
            let (mut resp, mut log_err) = context_header_error_response(failure);
            if let Some(limit) = effective_response_limit
                && resp.body().len() > limit
            {
                log_err = Some(format!(
                    "context header error response ({} bytes) exceeded response limit ({limit} bytes)",
                    resp.body().len()
                ));
                resp = internal_error_response();
            }
            if let Some(msg) = &log_err {
                tracing::error!("{msg}");
            }
            if let Some(rec) = recorder {
                let status = resp.status();
                let (outcome, out_preview) = if status.is_server_error() {
                    (CallOutcome::Internal, None)
                } else {
                    (CallOutcome::ContextHeader, body_utf8_preview(resp.body()))
                };
                rec.finish(Some(status.as_u16()), outcome, out_preview, log_err);
            }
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
        // ORD-01 step 7 / ORD-03: catch both synchronous and asynchronous factory/freshness panics.
        let (ctx, pre_scope, pre_rev) = match AssertUnwindSafe(async {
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
            // Pre-read causal revision watermark: capture head BEFORE executing a query resolver
            // so the stamped revision is guaranteed <= the data snapshot read by the handler.
            let pre_scope = if procedure.freshness().enabled {
                procedure.extract_scope(&ctx)
            } else {
                None
            };
            let pre_rev = if kind == ProcedureKind::Query
                && procedure.freshness().enabled
                && !procedure.freshness().unversioned
            {
                match (&procedure.freshness().runtime, &pre_scope) {
                    (Some(rt), Some(scope)) => match &rt.changelog {
                        Some(cl) => Some(cl.head(scope).await.map_err(|err| {
                            Frame::internal(format!("freshness changelog head failed: {err}"))
                        })?),
                        None => None,
                    },
                    _ => None,
                }
            } else {
                None
            };
            Ok((ctx, pre_scope, pre_rev))
        })
        .catch_unwind()
        .await
        {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(frame)) => return Err(frame),
            Err(payload) => {
                return Err(Frame::internal(format!(
                    "context or freshness setup panicked: {}",
                    format_panic(payload.as_ref())
                )));
            }
        };

        // ORD-01 step 8 / IN-07: release the input before awaiting any middleware.
        let mut stream = {
            let mut deserializer = serde_json::Deserializer::from_str(&raw_json);
            procedure.exec_with_freshness(
                ctx,
                &mut deserializer,
                parsed_context_headers,
                pre_scope,
                pre_rev,
            )
        };
        drop(raw_json);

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
        Err(frame) => return finish_json(frame, recorder, pending),
    };

    // ORD-01 step 9: supervised mutations already hold their shutdown guard.
    if in_flight_guard.is_none() && config.shutdown.is_shutting_down() {
        drop_procedure_stream(stream);
        return unavailable(recorder);
    }
    if kind == ProcedureKind::Subscription {
        let mut response = handle_subscription(
            stream,
            config.keep_alive,
            effective_response_limit,
            config.shutdown.subscribe(),
            recorder,
        );
        if let Some(fields) = pending.and_then(|owner| owner.seal(rspc_protocol::Outcome::Ok)) {
            if fields.contains_key(header::SET_COOKIE) {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store, no-transform"),
                );
            }
            response.headers_mut().extend(fields);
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
    let unary = async move {
        let frame = call
            .unary(unary_deadline.map(tokio::time::sleep_until))
            .await;
        finish_unary(frame, recorder, tighter.is_some(), pending)
    };
    if let Some(guard) = in_flight_guard {
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let response = unary.await;
            drop(mutation_permit);
            drop(guard);
            let _ = tx.send(response);
        });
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
    recorder: Option<CallRecorder>,
    optional_limit: bool,
    pending: Option<PendingResponse>,
) -> CallResponse {
    if optional_limit && frame.limit_exceeded {
        if let Some(rec) = recorder {
            rec.finish(None, CallOutcome::RefreshSkipped, None, None);
        }
        return CallResponse::RefreshSkipped;
    }
    finish_json(frame, recorder, pending)
}

fn finish_json(
    mut frame: rspc_protocol::Frame,
    recorder: Option<CallRecorder>,
    pending: Option<PendingResponse>,
) -> CallResponse {
    let fields = pending.and_then(|owner| owner.seal(frame.outcome));
    let etag_header = (frame.outcome == rspc_protocol::Outcome::Ok)
        .then(|| frame.fresh.as_ref().map(|f| format!("\"{}\"", f.etag)))
        .flatten();
    let scoped_fresh = frame.outcome == rspc_protocol::Outcome::Ok
        && frame
            .fresh
            .as_ref()
            .and_then(|f| f.scope.as_ref())
            .is_some();
    let meta = UnaryMeta {
        invalidations: std::mem::take(&mut frame.invalidations),
        fresh: frame.fresh.take(),
        change: frame.change.take(),
        unchanged: frame.unchanged,
        data_json: frame.data_json.take(),
    };
    let log = frame.log_error.take();
    let mut response = frame_response(frame);
    if scoped_fresh {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
        );
    }
    if let Some(etag) = etag_header
        && let Ok(val) = HeaderValue::from_str(&etag)
    {
        response.headers_mut().insert(header::ETAG, val);
    }
    if let Some(fields) = fields {
        response.headers_mut().extend(fields);
    }
    record_json_response(recorder, &response, log);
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
        framer: SseFramer::with_frame_limit(response_limit),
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
                if let Some(rec) = this.recorder.take() {
                    rec.finish(Some(200), CallOutcome::Unavailable, None, None);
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
            if let Some(rec) = this.recorder.take() {
                let (outcome, out_preview) = if frame.log_error.is_some()
                    || frame.data.starts_with(r#"{"type":"failure""#)
                {
                    (CallOutcome::Internal, None)
                } else if frame.data.starts_with(r#"{"type":"middleware_error""#) {
                    (
                        CallOutcome::MiddlewareError,
                        Some(truncate_utf8_preview(&frame.data)),
                    )
                } else if frame.data.starts_with(r#"{"type":"error""#) {
                    (
                        CallOutcome::DomainError,
                        Some(truncate_utf8_preview(&frame.data)),
                    )
                } else {
                    (CallOutcome::Ok, None)
                };
                rec.finish(Some(200), outcome, out_preview, frame.log_error);
            }
        } else if let Some(rec) = this.recorder.as_mut() {
            rec.items_emitted = rec.items_emitted.saturating_add(1);
        }
        Poll::Ready(Some(Ok(Event::default().data(frame.data))))
    }
}

impl SseEnvelopeStream {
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
        self.take_stream();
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
        async fn wait(_: ()) -> Result<(), String> {
            std::future::pending().await
        }
        async fn write(_: (), changes: rspc::Invalidator) -> Result<(), String> {
            changes.invalidate(wait, ()).unwrap();
            Ok(())
        }
        let (procedures, _) = rspc::Router::new()
            .single_flight(true)
            .query("wait", wait)
            .mutation("write", write)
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
            br#"{"type":"ok","data":null,"invalidations":[{"path":["wait"],"input":null}]}"#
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
        use rspc::{ContextHeader, ContextHeaderError, middleware::Layer};

        #[derive(Clone)]
        struct Root(usize);
        struct Tenant(String);
        impl ContextHeader for Tenant {
            const KEY: &'static str = "tenant";
            const HEADER: &'static str = "x-tenant";

            fn parse(value: &str) -> Result<Self, ContextHeaderError> {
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
        let next = Arc::new(AtomicUsize::new(0));
        let (config, shutdown) = Endpoint::<_, _, _, ()>::new(procedures, move |()| {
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
                procedure.parse_context_header(&HeaderMapLookup(headers)),
                || std::future::ready(Ok((config.ctx_fn)(()))),
                None,
                None,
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
            StatusCode::UNAUTHORIZED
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
            let response = run_call(
                &config,
                &config.procedures["events"],
                Cow::Borrowed("null"),
                Ok(ParsedContextHeaders::default()),
                || async {
                    if stall_context {
                        std::future::pending::<()>().await;
                    }
                    Ok(())
                },
                None,
                None,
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
        let response =
            handle_subscription(stream, DEFAULT_KEEP_ALIVE, None, state.subscribe(), None);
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
