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

/// A resolver or middleware error and the type exposed to callers.
/// An [Error] exposes itself. [Fault] keeps private sources out of that type.
pub trait Failure: Into<Fault<Self::Public>> + 'static {
    type Public: Error;
}

impl<E: Error> Failure for E {
    type Public = E;
}

impl<E: Error> Failure for Fault<E> {
    type Public = E;
}

/// A public error `E` or a private operational failure. Only `E` appears in
/// bindings, procedure references and [`crate::TestCaller`] domain errors.
///
/// ```
/// use rspc::{internal, Fault};
///
/// # fn lookup(id: u32) -> std::io::Result<Option<String>> { Ok(None) }
/// async fn read(_: (), id: u32) -> Result<String, Fault<String>> {
///     let row = lookup(id).map_err(internal)?;
///     Ok(row.ok_or_else(|| "not found".to_owned())?)
/// }
/// let _ = rspc::Router::new().query("read", read);
/// ```
#[derive(Debug)]
pub enum Fault<E> {
    Public(E),
    Internal(Internal),
}

impl<E: Error> From<E> for Fault<E> {
    fn from(error: E) -> Self {
        Self::Public(error)
    }
}

impl<E: Error> From<Internal> for Fault<E> {
    fn from(error: Internal) -> Self {
        Self::Internal(error)
    }
}

impl<E: Error> Fault<E> {
    pub(crate) fn into_procedure_error(self) -> ProcedureError {
        match self {
            Self::Public(error) => error.into_procedure_error(),
            Self::Internal(error) => error.0.into(),
        }
    }
}

/// A private source marked by [internal]. Its debug output is for local use only.
#[derive(Debug)]
pub struct Internal(pub(crate) ResolverError);

/// Mark a source for local diagnostics and return a fixed `500 Internal` to the client.
/// Use `.map_err(rspc::internal)?` in a handler returning `Result<T, Fault<E>>`.
pub fn internal(source: impl std::error::Error + Send + 'static) -> Internal {
    Internal(ResolverError::internal(source))
}
