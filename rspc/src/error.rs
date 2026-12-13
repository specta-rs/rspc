use std::convert::Infallible;

use rspc_procedure::{ProcedureError, ResolverError};
use specta::Type;

// TODO: Drop bounds on this cause they can be added at the impl.
pub trait Error: Type + 'static {
    fn into_procedure_error(self) -> ProcedureError;
}

impl Error for Infallible {
    fn into_procedure_error(self) -> ProcedureError {
        match self {}
    }
}

impl Error for String {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}
