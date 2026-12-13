use serde::de::DeserializeOwned;
use specta::{datatype::DataType, Type, Types as SpectaTypes};

/// Describes a procedure's input type and converts incoming data into it.
///
/// The blanket implementation uses Serde to deserialize inputs that implement
/// [`DeserializeOwned`] and [`Type`] and satisfy the trait's bounds.
pub trait ResolverInput: Sized + Send + 'static {
    fn data_type(types: &mut SpectaTypes) -> DataType;

    /// Convert the [`DynInput`](rspc_procedure::DynInput) into the type the user specified for the procedure.
    fn from_input(input: rspc_procedure::DynInput) -> Result<Self, rspc_procedure::ProcedureError>;
}

impl<T: DeserializeOwned + Type + Send + 'static> ResolverInput for T {
    fn data_type(types: &mut SpectaTypes) -> DataType {
        T::definition(types)
    }

    fn from_input(input: rspc_procedure::DynInput) -> Result<Self, rspc_procedure::ProcedureError> {
        input.deserialize()
    }
}
