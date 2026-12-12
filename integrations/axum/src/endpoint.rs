use std::{
    borrow::Borrow,
    convert::Infallible,
    marker::PhantomData,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::Response,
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
    apply_sse_headers, evaluate_head, format_panic, handle_immediate_error,
    internal_error_response, normalize_prefix, HeadDecision, SseFramer, UnaryCollector, UnaryStep,
};
use rspc_procedure::{ProcedureKind, ProcedureStream, Procedures};

use crate::extractors::TCtxFunc;

pub use rspc_http::{DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE};

/// Mount an rspc `Procedures` router at `prefix` (e.g. `"/rspc"` or `"/"`) with default settings
/// (2 MiB body limit, 15s SSE keepalive), ready to pass to [`axum::Router::merge`].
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

/// Configurable builder for an Axum router serving rspc procedures over HTTP + SSE.
pub struct Endpoint<TCtx, TCtxFn, TCtxFnMarker, S> {
    procedures: Procedures<TCtx>,
    ctx_fn: TCtxFn,
    body_limit: usize,
    keep_alive: Duration,
    phantom: PhantomData<fn() -> (TCtxFnMarker, S)>,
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
            keep_alive: DEFAULT_KEEP_ALIVE,
            phantom: PhantomData,
        }
    }

    /// Configure the maximum accepted POST request body size in bytes (`PROTOCOL.md` IN-05).
    pub fn body_limit(mut self, bytes: usize) -> Self {
        self.body_limit = bytes;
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
        let normalized = normalize_prefix(prefix);
        let prefix_arc: Arc<str> = Arc::from(normalized.as_str());
        let procedures = Arc::new(self.procedures);
        let ctx_fn = self.ctx_fn;
        let body_limit = self.body_limit;
        let keep_alive = self.keep_alive;

        let make_handler = || {
            let procedures = Arc::clone(&procedures);
            let ctx_fn = ctx_fn.clone();
            let prefix_arc = Arc::clone(&prefix_arc);
            move |State(state): State<S>, req: Request| {
                let procedures = Arc::clone(&procedures);
                let ctx_fn = ctx_fn.clone();
                let prefix_arc = Arc::clone(&prefix_arc);
                async move {
                    handle_request(
                        req,
                        state,
                        &prefix_arc,
                        &procedures,
                        ctx_fn,
                        body_limit,
                        keep_alive,
                    )
                    .await
                }
            }
        };

        if normalized.is_empty() {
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
        }
    }
}

async fn handle_request<TCtx, TCtxFn, TCtxFnMarker, TState>(
    req: Request,
    state: TState,
    prefix: &str,
    procedures: &Procedures<TCtx>,
    ctx_fn: TCtxFn,
    body_limit: usize,
    keep_alive: Duration,
) -> Response<Body>
where
    TCtx: Send + Sync + 'static,
    TCtxFn: TCtxFunc<TCtx, TState, TCtxFnMarker>,
    TState: Send + Sync + 'static,
{
    let (parts, mut body) = req.into_parts();

    // ORD-01 steps 1 to 5 (pure sans-I/O check via rspc-http; runs no application code).
    let (procedure, raw_json) = match evaluate_head(prefix, &parts, procedures, body_limit) {
        HeadDecision::Respond(resp) => return resp.map(Body::from),
        HeadDecision::Ready {
            procedure,
            raw_json,
        } => (procedure, raw_json),
        HeadDecision::ReadBody {
            procedure,
            body: mut reader,
        } => {
            while let Some(frame_res) = body.frame().await {
                match frame_res {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data() {
                            if let Err(resp) = reader.push(&data) {
                                return resp.map(Body::from);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed reading request body");
                        return reader.fail_io().map(Body::from);
                    }
                }
            }
            match reader.finish() {
                Ok(raw_json) => (procedure, raw_json),
                Err(resp) => return resp.map(Body::from),
            }
        }
    };

    let kind = procedure.kind();

    // ORD-01 step 6 / ORD-03: context build, catching both sync and async panics.
    let ctx = match AssertUnwindSafe(async { ctx_fn.exec(parts, &state).await })
        .catch_unwind()
        .await
    {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(())) => {
            tracing::error!("context construction failed");
            return internal_error_response().map(Body::from);
        }
        Err(payload) => {
            tracing::error!(panic = %format_panic(payload.as_ref()), "context construction panicked");
            return internal_error_response().map(Body::from);
        }
    };

    // ORD-01 step 7 / IN-07: deserialize directly from the validated JSON text and drop input
    // immediately so slow calls do not retain up to `body_limit` bytes in memory.
    let mut stream = {
        let mut deserializer = serde_json::Deserializer::from_str(&raw_json);
        procedure.exec_with_deserializer(ctx, &mut deserializer)
    };
    drop(raw_json);

    if let Some(err) = stream.take_immediate_error() {
        let (resp, log_err) = handle_immediate_error(err);
        if let Some(msg) = log_err {
            tracing::error!("{msg}");
        }
        drop_procedure_stream(stream);
        return resp.map(Body::from);
    }

    // ORD-01 step 8: dispatch by kind.
    match kind {
        ProcedureKind::Query | ProcedureKind::Mutation => handle_unary(stream).await,
        ProcedureKind::Subscription => handle_subscription(stream, keep_alive),
    }
}

async fn handle_unary(mut stream: ProcedureStream) -> Response<Body> {
    let mut collector = UnaryCollector::new();
    loop {
        let item = stream.next().await;
        match collector.on_next(item) {
            UnaryStep::PollEnd => continue,
            UnaryStep::Respond {
                response,
                log_error,
            } => {
                // ORD-03 / CANCEL-01: drop the procedure promptly, but contain a panic from an
                // application `Drop` impl so the decided response is still sent.
                drop_procedure_stream(stream);
                if let Some(msg) = log_error {
                    tracing::error!("{msg}");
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

fn handle_subscription(stream: ProcedureStream, keep_alive: Duration) -> Response<Body> {
    let sse = Sse::new(SseEnvelopeStream {
        stream: Some(stream),
        framer: SseFramer::new(),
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
}

impl Stream for SseEnvelopeStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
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

        if let Some(msg) = frame.log_error {
            tracing::error!("{msg}");
        }
        if frame.is_terminal {
            // SSE-05 / SSE-06 / SSE-07: drop procedure immediately on terminal frame. The drop is
            // contained (`ORD-03`) so a panicking application `Drop` impl cannot swallow the
            // terminal frame.
            this.take_stream();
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
