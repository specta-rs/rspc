//! rspc-binario: Binario support for rspc
//!
//! TODO:
//!  - Support for streaming the result. Right now we encode into a buffer.
//!  - Support streaming the input. The request body is buffered because Binario's decode
//!    futures are not `Send`.
//!  - Binario needs impl for `()` for procedures with no input.
//!  - Client integration
//!  - Cleanup HTTP endpoint on `example-binario`. Maybe don't use HTTP cause Axum's model doesn't mesh with Binario?
//!  - Maybe actix-web example to show portability. Might be interesting with the fact that Binario depends on `tokio::AsyncRead`.
//!
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true",
    html_favicon_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true"
)]

use std::marker::PhantomData;

use binario::{encode, Decode, Encode};
use futures_util::FutureExt;
use futures_util::{stream, Stream, StreamExt};
use rspc::{
    middleware::{Layer, Transform},
    DynInput, ProcedureError, ProcedureStream, ResolverInput, ResolverOutput,
};
use rspc_procedure::DeserializeError;
use specta::{datatype::DataType, Type, Types};

/// The raw bytes of a Binario-encoded request.
///
/// The body is buffered by the HTTP layer because Binario's `Decode` futures are not `Send`
/// (see [`decode_from_slice`]). Decoding happens in [`TypedBinarioInput::from_input`] so that a
/// malformed body becomes a [`ProcedureError::Deserialize`], which HTTP integrations map to
/// `400 BadInput`, instead of being turned into the application's domain error.
pub struct BinarioInput(Vec<u8>);

impl BinarioInput {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

pub struct TypedBinarioInput<T>(pub T);

impl<T: Decode + Type + Send + 'static> ResolverInput for TypedBinarioInput<T> {
    fn data_type(types: &mut Types) -> DataType {
        T::definition(types)
    }

    fn from_input(mut input: DynInput) -> Result<Self, ProcedureError> {
        let input = input
            .value::<Option<BinarioInput>>()?
            .take()
            .expect("unreachable");

        decode_from_slice::<T>(&input.0)
            .map(Self)
            .map_err(|err| ProcedureError::Deserialize(DeserializeError::custom(err)))
    }
}

// TODO: This should probs be a stream not a buffer.
// Binario currently only supports `impl AsyncRead` not `impl Stream`
pub struct BinarioOutput(pub Vec<u8>);

// Binario's `Encode`/`Decode` futures are not `Send`, so they can't be held across an
// `.await` in rspc's `Send` futures. Against an in-memory buffer they never return
// `Poll::Pending`, so we drive them to completion synchronously instead.
fn decode_from_slice<T: Decode>(bytes: &[u8]) -> std::io::Result<T> {
    binario::decode::<T, _>(bytes)
        .now_or_never()
        .unwrap_or_else(|| {
            Err(std::io::Error::other(
                "binario decode did not complete synchronously",
            ))
        })
}

fn encode_to_vec<T: Encode>(value: &T) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    encode(value, &mut buf).now_or_never().unwrap_or_else(|| {
        Err(std::io::Error::other(
            "binario encode did not complete synchronously",
        ))
    })?;
    Ok(buf)
}
pub struct TypedBinarioOutput<T, M>(pub T, pub PhantomData<fn() -> M>);

pub(crate) mod sealed {
    use super::*;

    pub trait ValidBinarioOutput<M>: Send + 'static {
        type T: Encode + Send + Sync + 'static;
        fn data_type(types: &mut Types) -> DataType;
        fn into_stream(
            self,
        ) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static;
    }
    pub type ValueMarker = rspc::Single;
    impl<T: Encode + Type + Send + Sync + 'static> ValidBinarioOutput<ValueMarker> for T {
        type T = T;
        fn data_type(types: &mut Types) -> DataType {
            T::definition(types)
        }
        fn into_stream(
            self,
        ) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static {
            stream::once(async move { Ok(self) })
        }
    }
    pub type StreamMarker = rspc::Many;
    impl<S: Stream + Send + Sync + 'static> ValidBinarioOutput<StreamMarker> for rspc::Stream<S>
    where
        S::Item: Encode + Type + Send + Sync + 'static,
    {
        type T = S::Item;

        fn data_type(types: &mut Types) -> DataType {
            S::Item::definition(types)
        }
        fn into_stream(
            self,
        ) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static {
            self.0.map(Ok)
        }
    }
}

impl<TError, M: 'static, T: sealed::ValidBinarioOutput<M>> ResolverOutput<TError>
    for TypedBinarioOutput<T, M>
{
    type Cardinality = M;
    type T = BinarioOutput;

    fn data_type(types: &mut Types) -> DataType {
        T::data_type(types)
    }

    fn into_stream(self) -> impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static {
        // TODO: Encoding into a buffer is not how Binario is intended to work but it's how rspc needs it.
        self.0.into_stream().then(|v| async move {
            let buf = encode_to_vec(&v?).map_err(|err| {
                // There is no dedicated serializer variant yet. An encode failure is a framework
                // failure (`PROTOCOL.md` ENV-06: `Internal`), not a domain error, so report it
                // through the same variant a panic would produce.
                ProcedureError::Unwind(Box::new(format!(
                    "failed to encode procedure output as binario: {err}"
                )))
            })?;
            Ok(BinarioOutput(buf))
        })
    }

    fn into_procedure_stream(
        stream: impl Stream<Item = Result<Self::T, ProcedureError>> + Send + 'static,
    ) -> ProcedureStream {
        ProcedureStream::from_stream_value(stream)
    }
}

pub fn binario<TCtx, TInput, TResult, M>(
) -> Transform<TCtx, TypedBinarioInput<TInput>, TypedBinarioOutput<TResult, M>, TCtx, TInput, TResult>
where
    TCtx: Send + 'static,
    TInput: Decode + Send + 'static,
    TResult: sealed::ValidBinarioOutput<M>,
{
    Layer::transform(
        move |ctx: TCtx, input: TypedBinarioInput<TInput>, next| async move {
            next.exec(ctx, input.0)
                .await
                .map(|output| output.map(|v| TypedBinarioOutput(v, PhantomData)))
        },
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    use std::fmt;

    use rspc::ResolverError;

    #[test]
    fn in_memory_round_trip_completes_synchronously() {
        let value = vec!["hello".to_string(), "world".to_string()];
        let bytes = encode_to_vec(&value).unwrap();
        let decoded: Vec<String> = decode_from_slice(&bytes).unwrap();
        assert_eq!(decoded, value);
    }

    #[derive(binario::Encode, binario::Decode)]
    struct TestInput {
        name: String,
    }

    impl Type for TestInput {
        fn definition(_types: &mut Types) -> DataType {
            DataType::Primitive(specta::datatype::Primitive::str)
        }
    }

    /// Stand-in for an application error type.
    #[derive(Debug)]
    struct DomainError;

    impl fmt::Display for DomainError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("domain error")
        }
    }

    impl std::error::Error for DomainError {}

    impl From<DeserializeError> for DomainError {
        fn from(_: DeserializeError) -> Self {
            Self
        }
    }

    impl rspc::Error for DomainError {
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::new("domain error", None::<std::io::Error>).into()
        }
    }

    impl Type for DomainError {
        fn definition(_types: &mut Types) -> DataType {
            DataType::Primitive(specta::datatype::Primitive::str)
        }
    }

    fn procedures() -> rspc::Procedures<()> {
        rspc::Router::<()>::new()
            .procedure(
                "binario",
                rspc::Procedure::builder::<DomainError>()
                    .with(binario())
                    .query(|_, input: TestInput| async move { Ok(input) }),
            )
            .build()
            .expect("router should build")
            .0
    }

    #[test]
    fn malformed_input_is_classified_as_a_deserialize_error() {
        let procedures = procedures();
        let procedure = procedures.get("binario").expect("procedure should exist");

        let mut input = Some(BinarioInput::from_bytes(Vec::new()));
        let mut stream = procedure.exec((), DynInput::new_value(&mut input));

        let err = match stream.take_immediate_error() {
            Some(err) => err,
            None => futures_executor::block_on(stream.next())
                .expect("stream should yield an item")
                .expect_err("malformed input should fail"),
        };

        assert!(
            matches!(err, ProcedureError::Deserialize(_)),
            "expected `ProcedureError::Deserialize` (BadInput), got {err:?}"
        );
    }
}
