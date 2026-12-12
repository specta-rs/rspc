use core::fmt;
use std::{
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    task::{ready, Context, Poll},
};

use futures_core::Stream;
use pin_project_lite::pin_project;
use serde::Serialize;

use crate::{DynOutput, ProcedureError};

enum Inner {
    Dyn(Pin<Box<dyn DynReturnValue>>),
    Value(Option<ProcedureError>),
}

/// Type-erased stream of procedure outputs and errors.
#[must_use = "`ProcedureStream` does nothing unless polled"]
pub struct ProcedureStream {
    inner: Inner,
}

impl From<ProcedureError> for ProcedureStream {
    fn from(err: ProcedureError) -> Self {
        Self {
            inner: Inner::Value(Some(err)),
        }
    }
}

impl ProcedureStream {
    /// TODO
    pub fn from_stream<T, S>(s: S) -> Self
    where
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        Self {
            inner: Inner::Dyn(Box::pin(GenericDynReturnValue {
                inner: s,
                poll: |s, cx| s.poll_next(cx),
                size_hint: |s| s.size_hint(),
                resolved: |_| true,
                as_value: |v| {
                    DynOutput::new_serialize(
                        v.as_mut()
                            // Error's are caught before `as_value` is called.
                            .expect("unreachable")
                            .as_mut()
                            // Attempted to access value when `Poll::Ready(None)` was not returned.
                            .expect("unreachable"),
                    )
                },
                unwound: false,
                done: false,
                value: None,
            })),
        }
    }

    /// TODO
    pub fn from_future<T, F>(f: F) -> Self
    where
        F: Future<Output = Result<T, ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        pin_project! {
            #[project = ReprProj]
            struct Repr<F> {
                #[pin]
                inner: Option<F>,
            }
        }

        Self {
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
                    if f.inner.is_some() {
                        (1, Some(1))
                    } else {
                        (0, Some(0))
                    }
                },
                as_value: |v| {
                    DynOutput::new_serialize(
                        v.as_mut()
                            // Error's are caught before `as_value` is called.
                            .expect("unreachable")
                            .as_mut()
                            // Attempted to access value when `Poll::Ready(None)` was not returned.
                            .expect("unreachable"),
                    )
                },
                resolved: |f| f.inner.is_none(),
                unwound: false,
                done: false,
                value: None,
            })),
        }
    }

    /// TODO
    pub fn from_future_stream<T, F, S>(f: F) -> Self
    where
        F: Future<Output = Result<S, ProcedureError>> + Send + 'static,
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        pin_project! {
            #[project = ReprProj]
            enum Repr<F, S> {
                Future {
                    #[pin]
                    inner: F,
                },
                Stream {
                    #[pin]
                    inner: S,
                },
                Done,
            }
        }

        Self {
            inner: Inner::Dyn(Box::pin(GenericDynReturnValue {
                inner: Repr::<F, S>::Future { inner: f },
                poll: |mut f, cx| loop {
                    let this = f.as_mut().project();
                    match this {
                        ReprProj::Future { inner } => match ready!(inner.poll(cx)) {
                            Ok(stream) => {
                                f.set(Repr::Stream { inner: stream });
                                continue;
                            }
                            Err(err) => {
                                f.set(Repr::Done);
                                return Poll::Ready(Some(Err(err)));
                            }
                        },
                        ReprProj::Stream { inner } => return inner.poll_next(cx),
                        ReprProj::Done => return Poll::Ready(None),
                    }
                },
                size_hint: |f| match f {
                    Repr::Stream { inner } => inner.size_hint(),
                    Repr::Future { .. } => (0, None),
                    Repr::Done => (0, Some(0)),
                },
                resolved: |f| !matches!(f, Repr::Future { .. }),
                as_value: |v| {
                    DynOutput::new_serialize(
                        v.as_mut()
                            // Error's are caught before `as_value` is called.
                            .expect("unreachable")
                            .as_mut()
                            // Attempted to access value when `Poll::Ready(None)` was not returned.
                            .expect("unreachable"),
                    )
                },
                unwound: false,
                done: false,
                value: None,
            })),
        }
    }

    /// TODO
    pub fn from_stream_value<T, S>(s: S) -> Self
    where
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        Self {
            inner: Inner::Dyn(Box::pin(GenericDynReturnValue {
                inner: s,
                poll: |s, cx| s.poll_next(cx),
                size_hint: |s| s.size_hint(),
                resolved: |_| true,
                // We passthrough the whole `Option` intentionally.
                as_value: |v| DynOutput::new_value(v),
                unwound: false,
                done: false,
                value: None,
            })),
        }
    }

    /// TODO
    pub fn from_future_value<T, F>(f: F) -> Self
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
                    if f.inner.is_some() {
                        (1, Some(1))
                    } else {
                        (0, Some(0))
                    }
                },
                as_value: |v| DynOutput::new_value(v),
                resolved: |f| f.inner.is_none(),
                unwound: false,
                done: false,
                value: None,
            })),
        }
    }

    /// TODO
    pub fn from_future_stream_value<T, F, S>(f: F) -> Self
    where
        F: Future<Output = Result<S, ProcedureError>> + Send + 'static,
        S: Stream<Item = Result<T, ProcedureError>> + Send + 'static,
        T: Send + Sync + 'static,
    {
        pin_project! {
            #[project = ReprProj]
            enum Repr<F, S> {
                Future {
                    #[pin]
                    inner: F,
                },
                Stream {
                    #[pin]
                    inner: S,
                },
                Done,
            }
        }

        Self {
            inner: Inner::Dyn(Box::pin(GenericDynReturnValue {
                inner: Repr::<F, S>::Future { inner: f },
                poll: |mut f, cx| loop {
                    let this = f.as_mut().project();
                    match this {
                        ReprProj::Future { inner } => match ready!(inner.poll(cx)) {
                            Ok(stream) => {
                                f.set(Repr::Stream { inner: stream });
                                continue;
                            }
                            Err(err) => {
                                f.set(Repr::Done);
                                return Poll::Ready(Some(Err(err)));
                            }
                        },
                        ReprProj::Stream { inner } => return inner.poll_next(cx),
                        ReprProj::Done => return Poll::Ready(None),
                    }
                },
                size_hint: |f| match f {
                    Repr::Stream { inner } => inner.size_hint(),
                    Repr::Future { .. } => (0, None),
                    Repr::Done => (0, Some(0)),
                },
                resolved: |f| !matches!(f, Repr::Future { .. }),
                as_value: |v| DynOutput::new_value(v),
                unwound: false,
                done: false,
                value: None,
            })),
        }
    }

    /// If this stream was created from an immediate error (such as input deserialization
    /// failure or a synchronous panic in the handler), take and return that error without
    /// polling any underlying async future or stream.
    pub fn take_immediate_error(&mut self) -> Option<ProcedureError> {
        match &mut self.inner {
            Inner::Value(err) => err.take(),
            Inner::Dyn(_) => None,
        }
    }

    /// Will return `true` if the future has resolved.
    ///
    /// For a stream created via `Self::from_future*` this will be `true` once the future has resolved and for all other streams this will always be `true`.
    pub fn resolved(&self) -> bool {
        match &self.inner {
            Inner::Dyn(stream) => stream.resolved(),
            Inner::Value(_) => true,
        }
    }

    pub fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            Inner::Dyn(stream) => stream.size_hint(),
            Inner::Value(err) => {
                if err.is_some() {
                    (1, Some(1))
                } else {
                    (0, Some(0))
                }
            }
        }
    }

    fn poll_inner(&mut self, cx: &mut Context<'_>) -> Poll<Option<()>> {
        match &mut self.inner {
            Inner::Dyn(v) => v.as_mut().poll_next_value(cx),
            Inner::Value(v) => {
                if v.is_some() {
                    Poll::Ready(Some(()))
                } else {
                    Poll::Ready(None)
                }
            }
        }
    }

    fn take_value(&mut self) -> Result<DynOutput<'_>, ProcedureError> {
        match &mut self.inner {
            Inner::Dyn(s) => s.as_mut().value(),
            Inner::Value(err) => Err(err.take().expect("value already taken")),
        }
    }

    /// TODO
    pub fn poll_next(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<DynOutput<'_>, ProcedureError>>> {
        self.poll_inner(cx).map(|v| v.map(|()| self.take_value()))
    }

    /// TODO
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
    /// Will return `true` if the future has resolved.
    ///
    /// For a stream created via `Self::from_future*` this will be `true` once the future has resolved and for all other streams this will always be `true`.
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
        as_value: fn(&mut Option<Result<T, ProcedureError>>) -> DynOutput<'_>,
        // detect when the stream has finished it's future if it has one.
        resolved: fn(&S) -> bool,
        // has the user panicked?
        unwound: bool,
        // has the inner stream finished?
        done: bool,
        // the last yielded value. We place `T` here so we can type-erase it and avoiding boxing every value.
        // Be extremely careful changing this type as it's used in `DynOutput`'s downcasting!
        value: Option<Result<T, ProcedureError>>,
    }
}

impl<S: Send, T: Send> DynReturnValue for GenericDynReturnValue<S, T> {
    fn poll_next_value(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<()>> {
        if self.unwound || self.done {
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
                *this.unwound = true;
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
        if self.unwound || self.done {
            return (0, Some(0));
        }
        (self.size_hint)(&self.inner)
    }

    fn resolved(&self) -> bool {
        (self.resolved)(&self.inner)
    }
}
