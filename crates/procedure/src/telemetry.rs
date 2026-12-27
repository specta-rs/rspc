//! Shared instrumentation for transport adapters. Applications own the subscriber and exporters.
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use tracing::{Span, field::Empty};

use crate::{CallEvent, CallObserver, CallOutcome, ProcedureKind, SingleFlightSummary};

/// A call dropped before completion is cancelled. Only enter the span while polling.
pub struct CallSpan(pub Span);

impl std::ops::Deref for CallSpan {
    type Target = Span;

    fn deref(&self) -> &Span {
        &self.0
    }
}

impl CallSpan {
    pub fn rpc(key: &str, kind: &str) -> Self {
        Self(tracing::info_span!(target: "rspc", "rspc.call",
            otel.name = %key, otel.kind = Empty,
            "rpc.system.name" = "rspc", "rpc.method" = %key,
            "rspc.procedure.kind" = %kind, "rspc.single_flight" = Empty,
            "rpc.status_code" = Empty, "error.type" = Empty, otel.status_code = Empty,
        ))
    }

    /// Transfer responsibility for completion to a streaming response.
    pub fn take(&mut self) -> Self {
        Self(std::mem::replace(&mut self.0, Span::none()))
    }

    pub fn finish(&mut self, outcome: CallOutcome) {
        let span = std::mem::replace(&mut self.0, Span::none());
        span.record("rpc.status_code", outcome.as_str());
        if outcome.is_error() {
            span.record("error.type", outcome.as_str());
        }
        if matches!(
            outcome,
            CallOutcome::Internal | CallOutcome::Timeout | CallOutcome::Unavailable
        ) {
            span.record("otel.status_code", "ERROR");
        }
    }
}

impl Drop for CallSpan {
    fn drop(&mut self) {
        if !self.0.is_none() {
            self.finish(if std::thread::panicking() {
                CallOutcome::Internal
            } else {
                CallOutcome::Cancelled
            });
        }
    }
}

/// A shared, ordered list of observers. One panicking observer cannot suppress the others.
#[derive(Clone, Default)]
pub struct CallObservers(Arc<Vec<Arc<dyn CallObserver>>>);

impl CallObservers {
    pub fn push(&mut self, observer: Arc<dyn CallObserver>) {
        Arc::make_mut(&mut self.0).push(observer);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn start(&self, key: &str, kind: ProcedureKind, trace_id: Option<u64>) -> CallRecorder {
        CallRecorder {
            span: CallSpan::rpc(key, kind.as_str()),
            observation: (!self.is_empty()).then(|| {
                Box::new(Observation {
                    observers: self.clone(),
                    started: Instant::now(),
                    event: CallEvent {
                        trace_id: trace_id.unwrap_or_default(),
                        parent_trace_id: None,
                        key: key.to_owned().into(),
                        kind,
                        http_status: None,
                        duration: Default::default(),
                        items_emitted: 0,
                        unchanged: false,
                        single_flight: None,
                        outcome: CallOutcome::Cancelled,
                        input_json: None,
                        output_json: None,
                        internal_error: None,
                    },
                })
            }),
            refresh_exhausted: None,
        }
    }

    fn emit(&self, event: CallEvent) {
        let Some((last, rest)) = self.0.split_last() else {
            return;
        };
        let notify = |observer: &Arc<dyn CallObserver>, event| {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| observer.on_call(event))) {
                // An observer failure must not mark a successful RPC as failed.
                tracing::error!(parent: None, panic = %crate::format_panic(payload.as_ref()), "CallObserver::on_call panicked");
            }
        };
        for observer in rest {
            notify(observer, event.clone());
        }
        notify(last, event);
    }
}

struct Observation {
    observers: CallObservers,
    started: Instant,
    event: CallEvent,
}

/// Keep observer state separate from the span lifetime. Successful writes can still
/// collect refresh counts, and subscriptions can outlive their setup spans.
pub struct CallRecorder {
    pub span: CallSpan,
    observation: Option<Box<Observation>>,
    refresh_exhausted: Option<Arc<AtomicBool>>,
}

impl CallRecorder {
    pub fn inline_read(&mut self, parent: Option<u64>, exhausted: &Arc<AtomicBool>) {
        self.span.record("rspc.single_flight", true);
        self.refresh_exhausted = Some(exhausted.clone());
        if let Some(event) = self.event() {
            event.parent_trace_id = parent;
        }
    }

    pub fn event(&mut self) -> Option<&mut CallEvent> {
        self.observation.as_mut().map(|obs| &mut obs.event)
    }

    pub fn finish(&mut self, status: Option<u16>, outcome: CallOutcome) {
        self.span.finish(outcome);
        self.refresh_exhausted = None;
        if let Some(event) = self.event() {
            event.http_status = status;
            event.outcome = outcome;
        }
    }
}

impl Drop for CallRecorder {
    fn drop(&mut self) {
        if self
            .refresh_exhausted
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            self.finish(None, CallOutcome::RefreshSkipped);
        } else if std::thread::panicking() && !self.span.is_none() {
            self.finish(None, CallOutcome::Internal);
        }
        if let Some(obs) = self.observation.take() {
            let Observation {
                observers,
                started,
                mut event,
            } = *obs;
            event.duration = started.elapsed();
            observers.emit(event);
        }
    }
}

pub fn single_flight_span(offered: usize) -> Span {
    // Counts are bounded by the offer limit. Signed fields export as numeric attributes.
    tracing::info_span!(target: "rspc", "rspc.single_flight",
        offered = offered as i64, refreshed = Empty, unchanged = Empty, skipped = Empty,
    )
}

impl SingleFlightSummary {
    pub fn record(&self, span: &Span) {
        span.record("refreshed", self.refreshed as i64)
            .record("unchanged", self.unchanged as i64)
            .record("skipped", self.skipped as i64);
    }
}
