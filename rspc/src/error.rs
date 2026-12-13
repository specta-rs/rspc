use std::convert::Infallible;

use rspc_procedure::{ProcedureError, ResolverError};
use specta::Type;

// TODO: Drop bounds on this cause they can be added at the impl.
pub trait Error: Type + 'static {
    fn into_procedure_error(self) -> ProcedureError;

    /// HTTP status code used when this error is returned from a typed middleware [`crate::middleware::Layer`].
    ///
    /// Defaults to `422` (`Unprocessable Entity`). Statuses in `400..=499` are sent as-is;
    /// statuses `>= 500` are converted to `500 Internal` with no details leaked (`PROTOCOL.md` ENV-06).
    fn http_status(&self) -> u16 {
        422
    }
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
