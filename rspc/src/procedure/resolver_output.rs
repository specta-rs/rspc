use futures_util::{Stream, TryStreamExt};
use rspc_procedure::{ProcedureError, ProcedureStream};
use serde::Serialize;
use specta::{datatype::DataType, Type, Types as SpectaTypes};

use crate::Failure;

/// [ResolverOutput::Cardinality] of a query or mutation.
pub enum Single {}
/// [ResolverOutput::Cardinality] of a subscription.
pub enum Many {}

/// Describes the output of a resolver and turns it into a [`ProcedureStream`].
///
/// A serializable value produces one item. [`crate::Stream`] flattens each
/// successful output into the stream and converts errors to [`ProcedureError`].
pub trait ResolverOutput<TError>: Sized + Send + 'static {
    /// Use [Single] for one result or [Many] for a stream.
    type Cardinality;
    type T;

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

impl<TErr, S, T> ResolverOutput<TErr> for crate::Stream<S>
where
    TErr: Failure,
    S: Stream<Item = Result<T, TErr>> + Send + 'static,
    T: ResolverOutput<TErr>,
{
    type Cardinality = Many;
    type T = T::T;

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
