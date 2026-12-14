//! `rspc-tracing`: Structured `tracing` middleware and transport call observer for `rspc`.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true",
    html_favicon_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true"
)]

use std::{fmt, marker::PhantomData, time::Instant};

use rspc::{middleware::Middleware, CallEvent, CallObserver, CallOutcome};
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
/// `kind` fields and records `duration_ms` and `outcome` (`"ok"` / `"domain_error"`), without
/// logging raw input or output payloads.
pub fn tracing<TError, TCtx, TInput, TResult, M>() -> Middleware<TError, TCtx, TInput, TResult>
where
    TError: fmt::Debug + Send + 'static,
    TCtx: Send + 'static,
    TInput: fmt::Debug + Send + 'static,
    TResult: Traceable<M> + Send + 'static,
{
    tracing_with_config(TracingConfig::new())
}

/// Verbose tracing middleware for local development: logs `input` and `result` in addition to
/// structured span metadata. Do not attach to procedures handling passwords or tokens.
pub fn tracing_verbose<TError, TCtx, TInput, TResult, M>(
) -> Middleware<TError, TCtx, TInput, TResult>
where
    TError: fmt::Debug + Send + 'static,
    TCtx: Send + 'static,
    TInput: fmt::Debug + Send + 'static,
    TResult: Traceable<M> + Send + 'static,
{
    tracing_with_config(TracingConfig::new().log_inputs(true).log_results(true))
}

/// Configurable tracing middleware.
pub fn tracing_with_config<TError, TCtx, TInput, TResult, M>(
    config: TracingConfig,
) -> Middleware<TError, TCtx, TInput, TResult>
where
    TError: fmt::Debug + Send + 'static,
    TCtx: Send + 'static,
    TInput: fmt::Debug + Send + 'static,
    TResult: Traceable<M> + Send + 'static,
{
    Middleware::new(move |ctx, input, next| {
        let key = next.meta().name().to_string();
        let kind = next.meta().kind().to_string();
        let span = tracing::info_span!("rspc.procedure", procedure = %key, kind = %kind);

        async move {
            let input_str = config.log_inputs.then(|| format!("{input:?}"));
            let start = Instant::now();
            let result = next.exec(ctx, input).await;
            let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
            let outcome = if result.is_ok() { "ok" } else { "domain_error" };

            match (input_str, config.log_results) {
                (Some(inp), true) => {
                    info!(
                        duration_ms,
                        outcome,
                        input = %inp,
                        result = ?DebugWrapper(&result, PhantomData::<M>),
                        "procedure completed"
                    );
                }
                (Some(inp), false) => {
                    info!(duration_ms, outcome, input = %inp, "procedure completed");
                }
                (None, true) => {
                    info!(
                        duration_ms,
                        outcome,
                        result = ?DebugWrapper(&result, PhantomData::<M>),
                        "procedure completed"
                    );
                }
                (None, false) => {
                    info!(duration_ms, outcome, "procedure completed");
                }
            }

            result
        }
        .instrument(span)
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
            CallOutcome::Ok => {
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

struct DebugWrapper<'a, T: Traceable<M>, TErr, M>(&'a Result<T, TErr>, PhantomData<M>);

impl<T: Traceable<M>, TErr: fmt::Debug, M> fmt::Debug for DebugWrapper<'_, T, TErr, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Ok(v) => v.fmt(f),
            Err(e) => write!(f, "{e:?}"),
        }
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
            caller.query::<_, String, serde_json::Value>((), "echo", &"hello".to_string()),
        )
        .unwrap();
        assert_eq!(echoed, "hello");

        let ticks: Vec<u32> = futures_executor::block_on(
            caller.subscription::<_, u32, serde_json::Value>((), "ticks", &3u32),
        )
        .unwrap();
        assert_eq!(ticks, vec![0, 1, 2]);
    }
}
