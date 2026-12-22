//! `rspc-tracing`: Structured `tracing` middleware and transport call observer for `rspc`.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true",
    html_favicon_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true"
)]

use std::{convert::Infallible, fmt, future::Future, marker::PhantomData, time::Instant};

use rspc::{
    CallEvent, CallObserver, CallOutcome, ProcedureKind, ProcedureMeta,
    middleware::{DownstreamErrorKind, Layer, LayerError, LayerOutput, StreamObserver, Transform},
};
use tracing::{error, info, warn};
use tracing_futures::Instrument;

mod traceable;

pub use traceable::{DebugMarker, StreamMarker, Traceable};

/// Configuration for the [`tracing_with_config`] middleware.
#[derive(Clone, Copy, Debug, Default)]
pub struct TracingConfig {
    log_inputs: bool,
    log_results: bool,
}

impl TracingConfig {
    /// Safe default: logs procedure key, kind, elapsed time, and ok/error status without dumping
    /// raw input or output payloads (which may contain credentials or PII).
    pub const fn new() -> Self {
        Self {
            log_inputs: false,
            log_results: false,
        }
    }

    /// Log `{input:?}` on every call. Enable only for procedures that do not receive secrets.
    pub const fn log_inputs(mut self, enabled: bool) -> Self {
        self.log_inputs = enabled;
        self
    }

    /// Log `{result:?}` on every call. Enable only for procedures that do not return secrets.
    pub const fn log_results(mut self, enabled: bool) -> Self {
        self.log_results = enabled;
        self
    }
}

/// Safe default tracing middleware: opens a structured `rspc.procedure` span with `procedure` and
/// `kind` fields and records `duration_ms` and `outcome` for setup or unary execution, without
/// logging raw input or output payloads.
///
/// Apply to an entire group with `router.with(rspc_tracing::tracing)`.
pub fn tracing<C: Send + 'static>() -> Layer<C> {
    Layer::around(|ctx, (), meta, next| {
        trace(
            meta,
            async move { next.exec(ctx).await.map_err(LayerError::Downstream) },
            None,
            |_| None,
        )
    })
}

/// Verbose tracing middleware for local development: logs `input` and `result` in addition to
/// structured span metadata. Do not attach to procedures handling passwords or tokens.
pub fn tracing_verbose<TCtx, TInput, TResult, M>() -> Transform<TCtx, TInput, TResult>
where
    TCtx: Send + 'static,
    TInput: fmt::Debug + Send + 'static,
    TResult: Traceable<M> + Send + 'static,
{
    tracing_with_config(TracingConfig::new().log_inputs(true).log_results(true))
}

struct StreamTrace {
    span: tracing::Span,
    opened: Instant,
    items: u64,
}

impl StreamObserver for StreamTrace {
    fn enter(&self) -> impl Sized + '_ {
        self.span.enter()
    }

    fn on_item(&mut self) {
        self.items += 1;
    }

    fn on_finish(&mut self, outcome: CallOutcome) {
        info!(parent: &self.span,
            lifetime_ms = self.opened.elapsed().as_secs_f64() * 1000.0,
            items_emitted = self.items, outcome = outcome.as_str(), "subscription closed");
    }
}

type Reply<T> = Result<LayerOutput<T>, LayerError<Infallible>>;

async fn trace<T>(
    meta: ProcedureMeta,
    future: impl Future<Output = Reply<T>>,
    input: Option<String>,
    format_result: impl FnOnce(&Reply<T>) -> Option<String>,
) -> Reply<T> {
    let streaming = meta.kind() == ProcedureKind::Subscription;
    let span = tracing::info_span!("rspc.procedure", procedure = %meta.name(), kind = %meta.kind());
    async {
        let start = Instant::now();
        let result = future.await;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        let outcome = match &result {
            Ok(_) => "ok",
            Err(LayerError::Downstream(e)) if e.status() >= 500 => "internal",
            Err(LayerError::Downstream(e)) if e.kind() == DownstreamErrorKind::BadInput => {
                "bad_input"
            }
            Err(LayerError::Downstream(e)) if e.kind() == DownstreamErrorKind::Domain => {
                "domain_error"
            }
            Err(_) => "middleware_error",
        };
        let message = if streaming {
            "subscription setup finished"
        } else {
            "procedure completed"
        };
        let output = format_result(&result);
        info!(
            duration_ms,
            outcome,
            input = input.as_deref(),
            result = output.as_deref(),
            "{message}"
        );
        if streaming {
            result.map(|reply| {
                reply.observe_stream(StreamTrace {
                    span: span.clone(),
                    opened: Instant::now(),
                    items: 0,
                })
            })
        } else {
            result
        }
    }
    .instrument(span.clone())
    .await
}

/// Configurable tracing middleware. A subscription keeps the span open
/// through the last item or cancellation, including idle time.
pub fn tracing_with_config<TCtx, TInput, TResult, M>(
    config: TracingConfig,
) -> Transform<TCtx, TInput, TResult>
where
    TCtx: Send + 'static,
    TInput: fmt::Debug + Send + 'static,
    TResult: Traceable<M> + Send + 'static,
{
    Layer::transform(move |ctx, input, next| {
        let logged = config.log_inputs.then(|| format!("{input:?}"));
        trace(next.meta(), next.exec(ctx, input), logged, move |result| {
            config.log_results.then(|| match result {
                Ok(reply) => format!("{:?}", DebugWrapper(reply.value(), PhantomData::<M>)),
                Err(err) => format!("{err:?}"),
            })
        })
    })
}

/// Transport-level [`CallObserver`] emitting structured `tracing` events for every procedure call,
/// including pre-execution failures (`BadInput`, `Unavailable`), timeouts (`Timeout`),
/// cancellations (`Cancelled`), and internal/serialization failures (`Internal`).
#[derive(Clone, Copy, Debug, Default)]
pub struct TracingObserver;

impl TracingObserver {
    pub const fn new() -> Self {
        Self
    }
}

impl CallObserver for TracingObserver {
    fn on_call(&self, event: CallEvent) {
        let duration_ms = event.duration.as_secs_f64() * 1000.0;
        let outcome = event.outcome.as_str();
        let kind = event.kind.to_string();
        match event.outcome {
            CallOutcome::Ok | CallOutcome::RefreshSkipped => {
                info!(
                    trace_id = event.trace_id,
                    parent_trace_id = event.parent_trace_id,
                    procedure = %event.key,
                    kind = %kind,
                    http_status = event.http_status,
                    duration_ms,
                    items_emitted = event.items_emitted,
                    outcome,
                    "rspc call finished"
                );
            }
            CallOutcome::DomainError
            | CallOutcome::MiddlewareError
            | CallOutcome::ContextHeader
            | CallOutcome::BadInput
            | CallOutcome::Timeout
            | CallOutcome::Unavailable
            | CallOutcome::Cancelled => {
                warn!(
                    trace_id = event.trace_id,
                    parent_trace_id = event.parent_trace_id,
                    procedure = %event.key,
                    kind = %kind,
                    http_status = event.http_status,
                    duration_ms,
                    items_emitted = event.items_emitted,
                    outcome,
                    "rspc call did not succeed"
                );
            }
            CallOutcome::Internal => {
                error!(
                    trace_id = event.trace_id,
                    parent_trace_id = event.parent_trace_id,
                    procedure = %event.key,
                    kind = %kind,
                    http_status = event.http_status,
                    duration_ms,
                    items_emitted = event.items_emitted,
                    outcome,
                    internal_error = event.internal_error.as_deref().unwrap_or(""),
                    "rspc call failed internally"
                );
            }
        }
    }
}

struct DebugWrapper<'a, T, M>(&'a T, PhantomData<M>);

impl<T: Traceable<M>, M> fmt::Debug for DebugWrapper<'_, T, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use rspc::{Procedure, ProcedureError, ResolverError, Router, TestCaller};
    use serde::Serialize;
    use specta::Type;

    #[derive(Debug, Serialize, Type)]
    struct DummyErr;

    impl rspc::Error for DummyErr {
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::new(self, None::<std::io::Error>).into()
        }
    }

    #[test]
    fn tracing_middleware_handles_unary_and_streaming_outputs_without_panicking() {
        let router = Router::<()>::new()
            .procedure(
                "echo",
                Procedure::builder::<DummyErr>()
                    .with(tracing())
                    .query(|_, msg: String| async move { Ok(msg) }),
            )
            .procedure(
                "ticks",
                Procedure::builder::<DummyErr>()
                    .with(tracing_verbose())
                    .subscription(|_, count: u32| async move {
                        Ok(futures::stream::iter((0..count).map(Ok::<_, DummyErr>)))
                    }),
            );

        let caller = TestCaller::new(router).unwrap();
        let echoed: String = futures_executor::block_on(
            caller.query_by_key::<_, String, serde_json::Value>((), "echo", &"hello".to_string()),
        )
        .unwrap();
        assert_eq!(echoed, "hello");

        let ticks: Vec<u32> = futures_executor::block_on(
            caller.subscription_by_key::<_, u32, serde_json::Value>((), "ticks", &3u32),
        )
        .unwrap();
        assert_eq!(ticks, vec![0, 1, 2]);
    }
}
