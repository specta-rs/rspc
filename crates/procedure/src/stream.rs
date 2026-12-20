use core::fmt;
use std::{
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures_core::Stream;
use pin_project_lite::pin_project;
use serde::Serialize;

use crate::{DynOutput, ProcedureError};

enum Inner {
    Setup(Pin<Box<dyn Future<Output = Result<ProcedureStream, ProcedureError>> + Send>>),
    Dyn(Pin<Box<dyn DynReturnValue>>),
    Value(Option<ProcedureError>),
}

/// Type-erased stream of procedure outputs and errors.
#[must_use = "`ProcedureStream` does nothing unless polled"]
pub struct ProcedureStream {
    inner: Inner,
    freshness: Option<StreamFreshness>,
}

impl From<ProcedureError> for ProcedureStream {
    fn from(err: ProcedureError) -> Self {
        Self {
            freshness: None,
            inner: Inner::Value(Some(err)),
        }
    }
}

// Value outputs downcast the entire slot and take ownership. Serializable outputs
// borrow the successful item until the next poll.
type OutputFn<T> = fn(&mut Option<Result<T, ProcedureError>>) -> DynOutput<'_>;

fn serialize_item<T: Serialize + Send + Sync>(
    slot: &mut Option<Result<T, ProcedureError>>,
) -> DynOutput<'_> {
    // GenericDynReturnValue::value handles errors before calling this.
    let Some(Ok(value)) = slot else {
        unreachable!()
    };
    DynOutput::new_serialize(value)
}

fn serialize_tracked_item<T: Serialize + Send + Sync>(
    slot: &mut Option<Result<(Option<String>, T), ProcedureError>>,
) -> DynOutput<'_> {
    // GenericDynReturnValue::value handles errors before calling this.
    let Some(Ok((id, value))) = slot else {
        unreachable!()
    };
    DynOutput::new_serialize(value).with_event_id(id.as_deref())
}

/// Metadata carried on a [`ProcedureStream`] for freshness encoding after a unary call succeeds.
#[derive(Debug, Clone)]
pub struct StreamFreshness {
    pub deps: crate::freshness::Deps,
    pub runtime: Option<crate::freshness::FreshnessRuntime>,
    pub scope: Option<String>,
    pub rev: Option<String>,
    pub unversioned: bool,
    pub max_age: Option<std::time::Duration>,
}

impl ProcedureStream {
    /// Attach request-scoped freshness metadata to this stream.
    pub fn with_freshness(mut self, freshness: Option<StreamFreshness>) -> Self {
        self.freshness = freshness;
        self
    }

    /// Set the resolved freshness scope and pre-read causal revision watermark on this stream.
    pub fn set_freshness_context(&mut self, scope: Option<String>, rev: Option<String>) {
        if let Some(freshness) = &mut self.freshness {
            if scope.is_some() {
                freshness.scope = scope;
            }
            freshness.rev = rev;
        }
    }

    /// Take the request-scoped freshness context before polling so the protocol encoder can
    /// finalize it only after the procedure confirms `Ok`.
    pub fn take_freshness(&mut self) -> Option<StreamFreshness> {
        self.freshness.take()
    }

    /// Wrap a stream of serializable items.
    pub fn from_stream<T, S>(s: S) -> Self
    where
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        Self::wrap_stream(s, serialize_item)
    }

    /// Wrap a stream of tracked serializable items carrying optional event IDs.
    pub fn from_tracked_stream<T, S>(s: S) -> Self
    where
        S: Stream<Item = Result<(Option<String>, T), ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        Self::wrap_stream(s, serialize_tracked_item)
    }

    /// Wrap a future yielding one serializable item.
    pub fn from_future<T, F>(f: F) -> Self
    where
        F: Future<Output = Result<T, ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        Self::wrap_future(f, serialize_item)
    }

    /// Wrap a future that resolves to a stream of serializable items.
    pub fn from_future_stream<T, F, S>(f: F) -> Self
    where
        F: Future<Output = Result<S, ProcedureError>> + Send + 'static,
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        Self::wrap_future_stream(f, serialize_item)
    }

    /// Wrap a stream of owned values for [`DynOutput::as_value`].
    pub fn from_stream_value<T, S>(s: S) -> Self
    where
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        Self::wrap_stream(s, |v| DynOutput::new_value(v))
    }

    /// Wrap a future yielding one owned value for [`DynOutput::as_value`].
    pub fn from_future_value<T, F>(f: F) -> Self
    where
        F: Future<Output = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        Self::wrap_future(f, |v| DynOutput::new_value(v))
    }

    /// Wrap a future that resolves to a stream of owned values for [`DynOutput::as_value`].
    pub fn from_future_stream_value<T, F, S>(f: F) -> Self
    where
        F: Future<Output = Result<S, ProcedureError>> + Send + 'static,
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        Self::wrap_future_stream(f, |v| DynOutput::new_value(v))
    }

    fn wrap_stream<T, S>(s: S, as_value: OutputFn<T>) -> Self
    where
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        Self {
            freshness: None,
            inner: Inner::Dyn(Box::pin(GenericDynReturnValue {
                inner: s,
                poll: |s, cx| s.poll_next(cx),
                size_hint: |s| s.size_hint(),
                resolved: |_| true,
                as_value,
                done: false,
                value: None,
            })),
        }
    }

    fn wrap_future<T, F>(f: F, as_value: OutputFn<T>) -> Self
    where
        F: Future<Output = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        pin_project! {
            #[project = ReprProj]
            struct Repr<F> {
                #[pin]
                inner: Option<F>,
            }
        }

        Self {
            freshness: None,
            inner: Inner::Dyn(Box::pin(GenericDynReturnValue {
                inner: Repr { inner: Some(f) },
                poll: |f, cx| {
                    let mut this = f.project();
                    let v = match this.inner.as_mut().as_pin_mut() {
                        Some(fut) => ready!(fut.poll(cx)),
                        None => return Poll::Ready(None),
                    };

                    this.inner.set(None);
                    Poll::Ready(Some(v))
                },
                size_hint: |f| {
                    let remaining = usize::from(f.inner.is_some());
                    (remaining, Some(remaining))
                },
                as_value,
                resolved: |f| f.inner.is_none(),
                done: false,
                value: None,
            })),
        }
    }

    fn wrap_future_stream<T, F, S>(f: F, as_value: OutputFn<T>) -> Self
    where
        F: Future<Output = Result<S, ProcedureError>> + Send + 'static,
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        Self::from_setup(async move { Ok(Self::wrap_stream(f.await?, as_value)) })
    }

    /// Defer construction of the item stream until middleware and resolver setup finish.
    /// Dropping the stream cancels whichever phase is active.
    pub fn from_setup(
        setup: impl Future<Output = Result<ProcedureStream, ProcedureError>> + Send + 'static,
    ) -> Self {
        Self {
            freshness: None,
            inner: Inner::Setup(Box::pin(setup)),
        }
    }

    /// Finish stream setup without polling any items. Consumes an immediate or
    /// setup error exactly once, leaving the stream exhausted on rejection.
    /// Plain streams and single-value futures have no separate setup phase.
    ///
    /// Optional: [Self::next] also drives setup, yielding rejection as the first
    /// error or polling the first item in the same poll on success.
    pub async fn setup(&mut self) -> Result<(), ProcedureError> {
        poll_fn(|cx| self.poll_setup(cx)).await;
        match self.take_immediate_error() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn poll_setup(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while let Inner::Setup(future) = &mut self.inner {
            let result = catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx)));
            let next = match result {
                Ok(Poll::Pending) => return Poll::Pending,
                Ok(Poll::Ready(Ok(stream))) => stream.inner,
                Ok(Poll::Ready(Err(err))) => Inner::Value(Some(err)),
                Err(payload) => Inner::Value(Some(ProcedureError::Unwind(payload))),
            };
            // Install the next phase before dropping the completed future so
            // even a panicking destructor cannot cause a second setup poll.
            let previous = std::mem::replace(&mut self.inner, next);
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(previous))) {
                self.inner = Inner::Value(Some(ProcedureError::Unwind(payload)));
            }
        }
        Poll::Ready(())
    }

    /// If this stream was created from an immediate error (such as input deserialization
    /// failure or a synchronous panic in the handler), take and return that error without
    /// polling any underlying async future or stream.
    pub fn take_immediate_error(&mut self) -> Option<ProcedureError> {
        match &mut self.inner {
            Inner::Value(err) => err.take(),
            Inner::Setup(_) | Inner::Dyn(_) => None,
        }
    }

    /// True once any setup or single-value future has resolved.
    pub fn resolved(&self) -> bool {
        match &self.inner {
            Inner::Setup(_) => false,
            Inner::Dyn(stream) => stream.resolved(),
            Inner::Value(_) => true,
        }
    }

    pub fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            Inner::Setup(_) => (0, None),
            Inner::Dyn(stream) => stream.size_hint(),
            Inner::Value(err) => err.iter().size_hint(),
        }
    }

    fn poll_inner(&mut self, cx: &mut Context<'_>) -> Poll<Option<()>> {
        ready!(self.poll_setup(cx));
        match &mut self.inner {
            Inner::Setup(_) => unreachable!(),
            Inner::Dyn(v) => v.as_mut().poll_next_value(cx),
            Inner::Value(v) => Poll::Ready(v.as_ref().map(|_| ())),
        }
    }

    fn take_value(&mut self) -> Result<DynOutput<'_>, ProcedureError> {
        match &mut self.inner {
            Inner::Setup(_) => unreachable!(),
            Inner::Dyn(s) => s.as_mut().value(),
            Inner::Value(err) => Err(err.take().expect("value already taken")),
        }
    }

    /// Poll setup and then the next item.
    pub fn poll_next(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<DynOutput<'_>, ProcedureError>>> {
        self.poll_inner(cx).map(|v| v.map(|()| self.take_value()))
    }

    /// Await setup and then the next item.
    pub async fn next(&mut self) -> Option<Result<DynOutput<'_>, ProcedureError>> {
        poll_fn(|cx| self.poll_inner(cx))
            .await
            .map(|()| self.take_value())
    }

    /// Map each item yielded by this stream into an owned value.
    pub fn map<F: FnMut(Result<DynOutput<'_>, ProcedureError>) -> T, T>(
        self,
        map: F,
    ) -> ProcedureStreamMap<F, T> {
        ProcedureStreamMap { stream: self, map }
    }
}

pub struct ProcedureStreamMap<F: FnMut(Result<DynOutput<'_>, ProcedureError>) -> T, T> {
    stream: ProcedureStream,
    map: F,
}

impl<F: FnMut(Result<DynOutput<'_>, ProcedureError>) -> T, T> ProcedureStreamMap<F, T> {
    /// True once any setup or single-value future has resolved.
    pub fn resolved(&self) -> bool {
        self.stream.resolved()
    }
}

// TODO: Drop `Unpin` requirement
impl<F: FnMut(Result<DynOutput<'_>, ProcedureError>) -> T + Unpin, T> Stream
    for ProcedureStreamMap<F, T>
{
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        this.stream
            .poll_inner(cx)
            .map(|v| v.map(|()| (this.map)(this.stream.take_value())))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.stream.size_hint()
    }
}

impl fmt::Debug for ProcedureStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcedureStream")
            .field("resolved", &self.resolved())
            .field("size_hint", &self.size_hint())
            .finish()
    }
}

trait DynReturnValue: Send {
    fn poll_next_value(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<()>>;
    fn value(self: Pin<&mut Self>) -> Result<DynOutput<'_>, ProcedureError>;
    fn size_hint(&self) -> (usize, Option<usize>);
    fn resolved(&self) -> bool;
}

pin_project! {
    struct GenericDynReturnValue<S, T> {
        #[pin]
        inner: S,
        // `Stream::poll`
        poll: fn(Pin<&mut S>, &mut Context) -> Poll<Option<Result<T, ProcedureError>>>,
        // `Stream::size_hint`
        size_hint: fn(&S) -> (usize, Option<usize>),
        // convert the current value to a `DynOutput`
        as_value: OutputFn<T>,
        // detect when the stream has finished it's future if it has one.
        resolved: fn(&S) -> bool,
        // Fused after either EOF or a panic.
        done: bool,
        // the last yielded value. We place `T` here so we can type-erase it and avoiding boxing every value.
        // Be extremely careful changing this type as it's used in `DynOutput`'s downcasting!
        value: Option<Result<T, ProcedureError>>,
    }
}

impl<S: Send, T: Send> DynReturnValue for GenericDynReturnValue<S, T> {
    fn poll_next_value(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<()>> {
        if self.done {
            // The stream is fused once completed or unwound.
            return Poll::Ready(None);
        }

        let this = self.as_mut().project();
        let r = catch_unwind(AssertUnwindSafe(|| {
            let _ = this.value.take(); // Reset value to ensure `take` being misused causes it to panic.
            (this.poll)(this.inner, cx).map(|v| {
                v.map(|v| {
                    *this.value = Some(v);
                })
            })
        }));

        match r {
            Ok(Poll::Ready(None)) => {
                *this.done = true;
                Poll::Ready(None)
            }
            Ok(v) => v,
            Err(err) => {
                *this.done = true;
                *this.value = Some(Err(ProcedureError::Unwind(err)));
                Poll::Ready(Some(()))
            }
        }
    }

    fn value(self: Pin<&mut Self>) -> Result<DynOutput<'_>, ProcedureError> {
        let this = self.project();
        match this.value {
            Some(Err(_)) => {
                let Some(Err(err)) = this.value.take() else {
                    unreachable!(); // checked above
                };
                Err(err)
            }
            v => Ok((this.as_value)(v)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.done {
            return (0, Some(0));
        }
        (self.size_hint)(&self.inner)
    }

    fn resolved(&self) -> bool {
        (self.resolved)(&self.inner)
    }
}
