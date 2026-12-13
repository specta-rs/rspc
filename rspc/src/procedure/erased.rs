use std::{borrow::Cow, panic::Location, sync::Arc};

use rspc_procedure::ContextHeaderSpec;
use specta::Types as SpectaTypes;

use crate::{procedure::ProcedureType, ProcedureKind, State};

pub type ProcedureSetupFn = Box<dyn FnOnce(&mut State, Cow<'static, str>) + 'static>;

pub struct ErasedProcedure<TCtx> {
    pub(crate) setup: Vec<ProcedureSetupFn>,
    pub(crate) location: Location<'static>,
    pub(crate) kind: ProcedureKind,
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
    pub(crate) context_headers: Vec<ContextHeaderSpec>,
    pub(crate) inner: Box<
        dyn FnOnce(
            Cow<'static, str>,
            Arc<State>,
            &mut SpectaTypes,
        ) -> (rspc_procedure::Procedure<TCtx>, ProcedureType),
    >,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`

impl<TCtx> ErasedProcedure<TCtx> {
    // TODO: Expose all fields

    // TODO: Make `pub`
    // pub(crate) fn kind(&self) -> ProcedureKind2 {
    //     self.kind
    // }

    // /// Export the [Specta](https://docs.rs/specta) types for this procedure.
    // ///
    // /// TODO - Use this with `rspc::typescript`
    // ///
    // /// # Usage
    // ///
    // /// ```rust
    // /// todo!(); # TODO: Example
    // /// ```
    // pub fn ty(&self) -> &ProcedureTypeDefinition {
    //     &self.ty
    // }

    // /// Execute a procedure with the given context and input.
    // ///
    // /// This will return a [`ProcedureStream`] which can be used to stream the result of the procedure.
    // ///
    // /// # Usage
    // ///
    // /// ```rust
    // /// use serde_json::Value;
    // ///
    // /// fn run_procedure(procedure: Procedure) -> Vec<Value> {
    // ///     procedure
    // ///         .exec((), Value::Null)
    // ///         .collect::<Vec<_>>()
    // ///         .await
    // ///         .into_iter()
    // ///         .map(|result| result.serialize(serde_json::value::Serializer).unwrap())
    // ///         .collect::<Vec<_>>()
    // /// }
    // /// ```
    // pub fn exec<'de, T: ProcedureInput<'de>>(
    //     &self,
    //     ctx: TCtx,
    //     input: T,
    // ) -> Result<ProcedureStream, InternalError> {
    //     match input.into_deserializer() {
    //         Ok(deserializer) => {
    //             let mut input = <dyn erased_serde::Deserializer>::erase(deserializer);
    //             (self.handler)(ctx, &mut input)
    //         }
    //         Err(input) => (self.handler)(ctx, &mut AnyInput(Some(input.into_value()))),
    //     }
    // }
}
