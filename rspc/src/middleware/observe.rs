use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::Stream;
use pin_project_lite::pin_project;
use rspc_procedure::{CallOutcome, ProcedureError};

use super::LayerOutput;

/// Observes the resolver's stream before encoding. A transport's [crate::CallObserver]
/// reports delivery failures such as oversized frames separately.
pub trait StreamObserver: Send + 'static {
    /// Return a scope guard for this poll only. It can borrow the observer and
    /// need not be Send. It is dropped even on Pending or unwinding.
    fn enter(&self) -> impl Sized + '_ {}

    /// One successful item, without exposing its contents.
    fn on_item(&mut self) {}

    /// Called once on EOF, first error, panic during polling, or early drop.
    fn on_finish(&mut self, outcome: CallOutcome);
}

impl<T> LayerOutput<T> {
    /// Observe the output stream, including cancellation after setup.
    pub fn observe_stream(mut self, observer: impl StreamObserver) -> Self {
        self.observers.stack.push(Box::new(observer));
        self
    }

    pub(crate) fn into_stream<E>(self) -> impl Stream<Item = Result<T::T, ProcedureError>> + Send
    where
        T: crate::ResolverOutput<E>,
    {
        Observed {
            stream: self.value.into_stream(),
            observers: self.observers,
            guards: self.guards,
        }
    }
}

// Erase the guard type without boxing a guard or holding it between polls.
trait Hook: Send {
    fn scope(&self, poll: &mut dyn FnMut());
    fn item(&mut self);
    fn finish(&mut self, outcome: CallOutcome);
}

impl<O: StreamObserver> Hook for O {
    fn scope(&self, poll: &mut dyn FnMut()) {
        let _guard = self.enter();
        poll();
    }
    fn item(&mut self) {
        self.on_item();
    }
    fn finish(&mut self, outcome: CallOutcome) {
        self.on_finish(outcome);
    }
}

#[derive(Default)]
pub(super) struct Observers {
    stack: Vec<Box<dyn Hook>>,
    polling: bool,
}

impl Observers {
    fn finish(&mut self, outcome: CallOutcome) {
        for mut hook in self.stack.drain(..) {
            // A telemetry callback must not panic during cancellation or unwinding.
            let _ = catch_unwind(AssertUnwindSafe(move || hook.finish(outcome)));
        }
    }
}

impl Drop for Observers {
    fn drop(&mut self) {
        // ProcedureStream catches panics outside this stream and may drop it later.
        if !self.stack.is_empty() {
            self.finish(if self.polling {
                CallOutcome::Internal
            } else {
                CallOutcome::Cancelled
            });
        }
    }
}

pin_project! {
    struct Observed<S> {
        #[pin]
        stream: S,
        observers: Observers,
        guards: Vec<Box<dyn Send>>,
    }
}

impl<T, S: Stream<Item = Result<T, ProcedureError>>> Stream for Observed<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        fn scoped(stack: &[Box<dyn Hook>], poll: &mut dyn FnMut()) {
            match stack.split_last() {
                Some((outer, inner)) => outer.scope(&mut || scoped(inner, poll)),
                None => poll(),
            }
        }

        let mut this = self.project();
        let hooks = this.observers;
        if hooks.stack.is_empty() {
            return this.stream.poll_next(cx);
        }
        hooks.polling = true;
        let mut result = Poll::Pending;
        scoped(&hooks.stack, &mut || {
            result = this.stream.as_mut().poll_next(cx)
        });
        match &result {
            Poll::Pending => {}
            Poll::Ready(Some(Ok(_))) => hooks.stack.iter_mut().for_each(|hook| hook.item()),
            Poll::Ready(None) => hooks.finish(CallOutcome::Ok),
            Poll::Ready(Some(Err(err))) => hooks.finish(match err {
                ProcedureError::Resolver(e) if e.status() < 500 => CallOutcome::DomainError,
                ProcedureError::Middleware(e) if e.status() < 500 => CallOutcome::MiddlewareError,
                _ => CallOutcome::Internal,
            }),
        }
        hooks.polling = false;
        result
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.stream.size_hint()
    }
}
