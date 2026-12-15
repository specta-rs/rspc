use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::StreamExt;

/// A [stream](futures_util::Stream) of resolver outputs. The
/// [subscription builder](crate::ProcedureBuilder::subscription) wraps the
/// returned stream automatically. Each successful item becomes one event.
///
/// Queries and mutations require exactly one result. Collect the items
/// into a `Vec` to return a list in one response.
///
/// ```compile_fail
/// let _ = rspc::Procedure::builder::<String>().query(|_: (), _: ()| async {
///     Ok(rspc::Stream(futures_util::stream::empty::<Result<u32, String>>()))
/// });
/// ```
///
/// ```rust
/// use futures_util::stream;
/// use rspc::Procedure;
///
/// let _events = Procedure::builder::<String>().subscription(|_: (), n: u32| async move {
///     Ok(stream::iter((0..n).map(Ok::<_, String>)))
/// });
/// ```
pub struct Stream<S: futures_util::Stream>(pub S);

// WARNING: We can not add an implementation for `Debug` without breaking `rspc_tracing`

impl<S: futures_util::Stream + Default> Default for Stream<S> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<S: futures_util::Stream + Clone> Clone for Stream<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S: futures_util::Stream> futures_util::Stream for Stream<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // TODO: Using `pin-project-lite` would be nice but I don't think it supports tuple variants and I don't want the macros of `pin-project`.
        unsafe { self.map_unchecked_mut(|v| &mut v.0) }.poll_next_unpin(cx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}
