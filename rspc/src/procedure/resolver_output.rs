use futures_util::{Stream, TryStreamExt};
use rspc_procedure::{ProcedureError, ProcedureStream};
use serde::Serialize;
use specta::{Type, Types as SpectaTypes, datatype::DataType};

use crate::Failure;

/// [ResolverOutput::Cardinality] of a query or mutation.
pub enum Single {}
/// [ResolverOutput::Cardinality] of a subscription.
pub enum Many {}
/// [ResolverOutput::Cardinality] of one [`crate::Tracked`] subscription item.
pub enum TrackedItem {}

mod sealed {
    pub trait StreamItem {}
    impl StreamItem for super::Single {}
    impl StreamItem for super::TrackedItem {}
}

/// Cardinalities a subscription stream may yield ([`Single`] or [`TrackedItem`]).
pub trait StreamItem: sealed::StreamItem {}
impl<T: sealed::StreamItem> StreamItem for T {}

/// Describes the output of a resolver and turns it into a [`ProcedureStream`].
///
/// A serializable value produces one item. [`crate::Tracked`] pairs one serializable subscription
/// item with an optional resume event ID. [`crate::Stream`] flattens each successful output into
/// the stream and converts errors to [`ProcedureError`].
pub trait ResolverOutput<TError>: Sized + Send + 'static {
    /// Use [Single] for one result, [TrackedItem] for one tracked subscription item, or [Many] for a stream.
    type Cardinality;
    type T;
    /// Whether this output yields tracked subscription items carrying optional event IDs.
    const TRACKED: bool = false;

    /// The type of each output item in the generated bindings.
    fn data_type(types: &mut SpectaTypes) -> DataType;

    /// Convert the resolver output into a [`Stream`].
    fn into_stream(self) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static;

    /// Convert the stream into a [`ProcedureStream`].
    fn into_procedure_stream(
        stream: impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static,
    ) -> ProcedureStream;
}

impl<T, E> ResolverOutput<E> for T
where
    T: Serialize + Type + Send + Sync + 'static,
    E: Failure,
{
    type Cardinality = Single;
    type T = T;

    fn data_type(types: &mut SpectaTypes) -> DataType {
        T::definition(types)
    }

    fn into_stream(self) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static {
        futures_util::stream::once(async move { Ok(self) })
    }

    fn into_procedure_stream(
        stream: impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static,
    ) -> ProcedureStream {
        ProcedureStream::from_stream(stream)
    }
}

impl<T, E> ResolverOutput<E> for crate::Tracked<T>
where
    T: Serialize + Type + Send + Sync + 'static,
    E: Failure,
{
    type Cardinality = TrackedItem;
    type T = crate::Tracked<T>;
    const TRACKED: bool = true;

    // Exported bindings describe the payload only; event IDs travel out-of-band.
    fn data_type(types: &mut SpectaTypes) -> DataType {
        T::definition(types)
    }

    fn into_stream(self) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static {
        futures_util::stream::once(async move { Ok(self) })
    }

    fn into_procedure_stream(
        stream: impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static,
    ) -> ProcedureStream {
        ProcedureStream::from_tracked_stream(stream.map_ok(|item| (item.id, item.data)))
    }
}

impl<TErr, S, T> ResolverOutput<TErr> for crate::Stream<S>
where
    TErr: Failure,
    S: Stream<Item = Result<T, TErr>> + Send + 'static,
    T: ResolverOutput<TErr>,
{
    type Cardinality = Many;
    type T = T::T;
    const TRACKED: bool = T::TRACKED;

    fn data_type(types: &mut SpectaTypes) -> DataType {
        T::data_type(types)
    }

    fn into_stream(self) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static {
        self.0
            .map_ok(|v| v.into_stream())
            .map_err(|err| err.into().into_procedure_error())
            .try_flatten()
    }

    fn into_procedure_stream(
        stream: impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static,
    ) -> ProcedureStream {
        T::into_procedure_stream(stream)
    }
}
