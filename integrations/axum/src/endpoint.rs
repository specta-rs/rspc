use std::{
    borrow::{Borrow, Cow},
    convert::Infallible,
    future::Future,
    marker::PhantomData,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderName, HeaderValue, Method, Response, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Sse,
    },
    routing::any,
    Router,
};
use futures_core::Stream;
use futures_util::FutureExt;
use http_body_util::BodyExt;
use rspc_http::{
    apply_context_headers, apply_sse_headers, context_header_error_response, evaluate_head,
    format_panic, handle_immediate_error_with_limit, internal_error_response, lookup_procedure,
    lookup_procedure_with_key, normalize_prefix, timeout_response, unavailable_response,
    HeadDecision, HeaderMapLookup, SseFramer, UnaryCollector, UnaryStep,
};
use rspc_procedure::{
    CallEvent, CallObserver, CallOutcome, ConcurrencyLimit, ConcurrencyLimiter, ProcedureKind,
    ProcedureStream, Procedures,
};
use tokio::sync::{oneshot, watch, Notify};

use crate::extractors::TCtxFunc;

pub use rspc_http::{
    DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE, DEFAULT_MAX_CONCURRENT_MUTATIONS,
    DEFAULT_RESPONSE_LIMIT,
};

const TRACE_ID_HEADER: HeaderName = HeaderName::from_static("x-rspc-trace-id");
const MAX_OBSERVED_PAYLOAD_BYTES: usize = 4096;

/// Mount an rspc `Procedures` router at `prefix` (e.g. `"/rspc"` or `"/"`) with default settings
/// (2 MiB body limit, 8 MiB response limit, 15s SSE keepalive), ready to pass to
/// [`axum::Router::merge`].
pub fn endpoint<TCtx, TCtxFnMarker, TCtxFn, S>(
    prefix: &str,
    procedures: impl Borrow<Procedures<TCtx>>,
    ctx_fn: TCtxFn,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    TCtx: Send + Sync + 'static,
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
        let _ = self.state.shutdown_tx.send(true);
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

struct CallRecorder {
    observer: Arc<dyn CallObserver>,
    trace_id: u64,
    key: Cow<'static, str>,
    kind: ProcedureKind,
    started_at: Instant,
    input_json: Option<String>,
    items_emitted: u64,
    finished: bool,
}

impl CallRecorder {
    fn finish(
        mut self,
        http_status: Option<u16>,
        outcome: CallOutcome,
        output_json: Option<String>,
        internal_error: Option<String>,
    ) {
        self.finished = true;
        let event = CallEvent {
            trace_id: self.trace_id,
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
            tracing::error!(
                panic = %format_panic(payload.as_ref()),
                "CallObserver::on_call panicked"
            );
        }
    }
}

impl Drop for CallRecorder {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let event = CallEvent {
                trace_id: self.trace_id,
                key: self.key.clone(),
                kind: self.kind,
                http_status: None,
                duration: self.started_at.elapsed(),
                items_emitted: self.items_emitted,
                outcome: CallOutcome::Cancelled,
                input_json: self.input_json.take(),
                output_json: None,
                internal_error: None,
            };
            if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| {
                self.observer.on_call(event);
            })) {
                tracing::error!(
                    panic = %format_panic(payload.as_ref()),
                    "CallObserver::on_call panicked on drop"
                );
            }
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
    if expose {
        if let Some(id) = trace_id {
            resp.headers_mut()
                .insert(TRACE_ID_HEADER, HeaderValue::from(id));
        }
    }
    resp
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

/// Configurable builder for an Axum router serving rspc procedures over HTTP + SSE.
pub struct Endpoint<TCtx, TCtxFn, TCtxFnMarker, S> {
    procedures: Procedures<TCtx>,
    ctx_fn: TCtxFn,
    body_limit: usize,
    response_limit: Option<usize>,
    keep_alive: Duration,
    timeout: Option<Duration>,
    supervise_mutations: bool,
    max_concurrent_mutations: Option<Option<usize>>,
    observer: Option<Arc<dyn CallObserver>>,
    expose_trace_id_header: bool,
    phantom: PhantomData<fn() -> (TCtxFnMarker, S)>,
}

struct EndpointConfig<TCtx, TCtxFn> {
    prefix: Arc<str>,
    procedures: Procedures<TCtx>,
    ctx_fn: TCtxFn,
    body_limit: usize,
    response_limit: Option<usize>,
    keep_alive: Duration,
    timeout: Option<Duration>,
    supervise_mutations: bool,
    mutation_limiter: EndpointMutationLimiter,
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
    TCtx: Send + Sync + 'static,
    TCtxFnMarker: Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, S, TCtxFnMarker>,
{
    pub fn new(procedures: impl Borrow<Procedures<TCtx>>, ctx_fn: TCtxFn) -> Self {
        Self {
            procedures: procedures.borrow().clone(),
            ctx_fn,
            body_limit: DEFAULT_BODY_LIMIT,
            response_limit: Some(DEFAULT_RESPONSE_LIMIT),
            keep_alive: DEFAULT_KEEP_ALIVE,
            timeout: None,
            supervise_mutations: false,
            max_concurrent_mutations: None,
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
            body_limit: self.body_limit,
            response_limit: self.response_limit,
            keep_alive: self.keep_alive,
            timeout: self.timeout,
            supervise_mutations: self.supervise_mutations,
            mutation_limiter,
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
    TCtx: Send + Sync + 'static,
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
    let (procedure, raw_json) = match evaluate_head(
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
        } => (procedure, raw_json),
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
                if let Ok(data) = frame.into_data() {
                    if let Err(resp) = reader.push(&data) {
                        return reject_body(resp);
                    }
                }
            }
            match reader.finish() {
                Ok(raw_json) => (procedure, raw_json),
                Err(resp) => return reject_body(resp),
            }
        }
    };

    let kind = procedure.kind();
    let context_headers = procedure.context_headers();
    let trace_id = config.alloc_trace_id();
    let expose_trace_id = config.expose_trace_id_header;
    let finish_json = |mut resp: Response<Body>| {
        apply_context_headers(resp.headers_mut(), &method, context_headers);
        attach_trace_id(resp, trace_id, expose_trace_id)
    };
    let unavailable = |recorder: Option<CallRecorder>| {
        if let Some(rec) = recorder {
            rec.finish(Some(503), CallOutcome::Unavailable, None, None);
        }
        finish_json(unavailable_response().map(Body::from))
    };
    let recorder = config.observer.as_ref().and_then(|observer| {
        let (key, _) =
            lookup_procedure_with_key(&config.prefix, parts.uri.path(), &config.procedures)?;
        Some(CallRecorder {
            observer: Arc::clone(observer),
            trace_id: trace_id.unwrap_or(0),
            key: key.clone(),
            kind,
            started_at,
            input_json: Some(truncate_utf8_preview(&raw_json)),
            items_emitted: 0,
            finished: false,
        })
    });

    let policy = procedure.policy();
    let effective_timeout = policy.timeout.unwrap_or(config.timeout);
    let effective_response_limit = policy.response_limit.unwrap_or(config.response_limit);
    let is_supervised = kind == ProcedureKind::Mutation
        && policy
            .supervise_mutations
            .unwrap_or(config.supervise_mutations);

    // CTX-03: parse declared context headers before mutation permits and ctx_fn.
    let parsed_context_headers = match procedure
        .parse_context_header(&HeaderMapLookup(&parts.headers))
    {
        Ok(parsed) => parsed,
        Err(failure) => {
            let (mut resp, mut log_err) = context_header_error_response(failure);
            if let Some(limit) = effective_response_limit {
                if resp.body().len() > limit {
                    log_err = Some(format!(
                            "context header error response ({} bytes) exceeded response limit ({limit} bytes)",
                            resp.body().len()
                        ));
                    resp = internal_error_response();
                }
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
            return finish_json(resp.map(Body::from));
        }
    };

    // LIM-03: enforce concurrent mutation limit before running context construction.
    let mutation_permit = if kind == ProcedureKind::Mutation {
        let limiter = match &policy.max_concurrent_mutations {
            ConcurrencyLimit::Limited(limiter) => Some(limiter),
            ConcurrencyLimit::Unlimited => None,
            ConcurrencyLimit::Inherit => config.mutation_limiter_for(is_supervised),
        };
        if let Some(limiter) = limiter {
            match limiter.try_acquire() {
                Some(permit) => Some(permit),
                None => return unavailable(recorder),
            }
        } else {
            None
        }
    } else {
        None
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

    // ORD-01 step 6 / ORD-03: context build, catching both sync and async panics.
    let ctx = match AssertUnwindSafe(async { config.ctx_fn.exec(parts, &state).await })
        .catch_unwind()
        .await
    {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(())) => {
            tracing::error!("context construction failed");
            if let Some(rec) = recorder {
                rec.finish(
                    Some(500),
                    CallOutcome::Internal,
                    None,
                    Some("context construction failed".to_string()),
                );
            }
            return finish_json(internal_error_response().map(Body::from));
        }
        Err(payload) => {
            let msg = format!(
                "context construction panicked: {}",
                format_panic(payload.as_ref())
            );
            tracing::error!(panic = %format_panic(payload.as_ref()), "context construction panicked");
            if let Some(rec) = recorder {
                rec.finish(Some(500), CallOutcome::Internal, None, Some(msg));
            }
            return finish_json(internal_error_response().map(Body::from));
        }
    };

    // ORD-01 step 7 / IN-07: deserialize directly from the validated JSON text and drop input
    // immediately so slow calls do not retain up to `body_limit` bytes in memory.
    let mut stream = {
        let mut deserializer = serde_json::Deserializer::from_str(&raw_json);
        procedure.exec_with_deserializer_and_context(ctx, &mut deserializer, parsed_context_headers)
    };
    drop(raw_json);

    if let Some(err) = stream.take_immediate_error() {
        let (resp, log_err) = handle_immediate_error_with_limit(err, effective_response_limit);
        if let Some(msg) = &log_err {
            tracing::error!("{msg}");
        }
        if let Some(rec) = recorder {
            let status = resp.status();
            let (outcome, out_preview) = classify_json_outcome(status, resp.body());
            rec.finish(Some(status.as_u16()), outcome, out_preview, log_err);
        }
        drop_procedure_stream(stream);
        return finish_json(resp.map(Body::from));
    }

    // ORD-01 step 8: dispatch by kind.
    match (kind, in_flight_guard) {
        (ProcedureKind::Mutation, Some(guard)) => {
            let (tx, rx) = oneshot::channel();
            tokio::spawn(async move {
                let resp = run_unary(
                    stream,
                    effective_response_limit,
                    effective_timeout,
                    recorder,
                )
                .await;
                drop(mutation_permit);
                drop(guard);
                let _ = tx.send(resp);
            });
            let resp = rx
                .await
                .unwrap_or_else(|_| internal_error_response().map(Body::from));
            finish_json(resp)
        }
        (ProcedureKind::Query | ProcedureKind::Mutation, _) => {
            if config.shutdown.is_shutting_down() {
                drop_procedure_stream(stream);
                return unavailable(recorder);
            }
            let resp = run_unary(
                stream,
                effective_response_limit,
                effective_timeout,
                recorder,
            )
            .await;
            drop(mutation_permit);
            finish_json(resp)
        }
        (ProcedureKind::Subscription, _) => {
            if config.shutdown.is_shutting_down() {
                drop_procedure_stream(stream);
                return unavailable(recorder);
            }
            let resp = handle_subscription(
                stream,
                config.keep_alive,
                effective_response_limit,
                config.shutdown.subscribe(),
                recorder,
            );
            attach_trace_id(resp, trace_id, expose_trace_id)
        }
    }
}

async fn run_unary(
    mut stream: ProcedureStream,
    response_limit: Option<usize>,
    timeout: Option<Duration>,
    mut recorder: Option<CallRecorder>,
) -> Response<Body> {
    let mut collector = UnaryCollector::with_response_limit(response_limit);
    let deadline = timeout.map(|dur| tokio::time::Instant::now() + dur);
    loop {
        let item = match deadline {
            Some(at) => match tokio::time::timeout_at(at, stream.next()).await {
                Ok(item) => item,
                Err(_) => {
                    drop_procedure_stream(stream);
                    if let Some(rec) = recorder.take() {
                        rec.finish(Some(504), CallOutcome::Timeout, None, None);
                    }
                    return timeout_response().map(Body::from);
                }
            },
            None => stream.next().await,
        };
        match collector.on_next(item) {
            UnaryStep::PollEnd => continue,
            UnaryStep::Respond {
                response,
                log_error,
            } => {
                // ORD-03 / CANCEL-01: drop the procedure promptly, but contain a panic from an
                // application `Drop` impl so the decided response is still sent.
                drop_procedure_stream(stream);
                if let Some(msg) = &log_error {
                    tracing::error!("{msg}");
                }
                if let Some(mut rec) = recorder.take() {
                    let status = response.status();
                    let (outcome, out_preview) = classify_json_outcome(status, response.body());
                    if outcome == CallOutcome::Ok {
                        rec.items_emitted = 1;
                    }
                    rec.finish(Some(status.as_u16()), outcome, out_preview, log_error);
                }
                return response.map(Body::from);
            }
        }
    }
}

/// Drop the procedure stream, containing any panic from an application `Drop` impl (`ORD-03`).
///
/// A panicking destructor must not unwind through the handler or the response body and close the
/// connection with no response; it is logged instead (`ENV-06`: the payload never reaches the
/// client).
fn drop_procedure_stream(stream: ProcedureStream) {
    if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(stream))) {
        tracing::error!(
            panic = %format_panic(payload.as_ref()),
            "dropping procedure stream panicked"
        );
    }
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

        if let Some(shutdown_wait) = this.shutdown_wait.as_mut() {
            if let Poll::Ready(triggered) = shutdown_wait.as_mut().poll(cx) {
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

    #[test]
    fn mutation_cap_defaults_depend_on_supervise_mutations() {
        let (procedures, _) = rspc::Router::<()>::new().build().unwrap();

        let (cfg_default, _) = Endpoint::<(), _, _, ()>::new(&procedures, || {}).build_config("");
        assert!(cfg_default.mutation_limiter_for(false).is_none());
        assert_eq!(
            cfg_default
                .mutation_limiter_for(true)
                .expect("supervised mutations should default to a concurrency cap")
                .limit(),
            DEFAULT_MAX_CONCURRENT_MUTATIONS
        );

        let (cfg_opt_out, _) = Endpoint::<(), _, _, ()>::new(&procedures, || {})
            .supervise_mutations(true)
            .max_concurrent_mutations(None)
            .build_config("");
        assert!(cfg_opt_out.mutation_limiter_for(true).is_none());
        assert!(cfg_opt_out.mutation_limiter_for(false).is_none());

        let (cfg_explicit, _) = Endpoint::<(), _, _, ()>::new(&procedures, || {})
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
