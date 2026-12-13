use std::{any::Any, sync::Arc};

use rspc_procedure::{ContextHeaderSpec, ParsedContextHeaders, RegisteredContextHeader};

pub use rspc_procedure::ContextHeaderParseError as ContextHeaderError;

/// A typed value sent by the client in an explicit HTTP header alongside a procedure call
/// (`PROTOCOL.md` CTX-01..CTX-07).
///
/// `parse` performs pure parsing only (no I/O or verification). Verification belongs in a
/// [`crate::middleware::Layer`] where failures produce typed `middleware_error` responses.
///
/// Error messages returned by `parse` MUST NOT echo `raw` (`PROTOCOL.md` CTX-04).
pub trait ContextHeader: Sized + Send + 'static {
    /// Property name in generated TypeScript `Procedures[...]["context"]` and `contextHeaders`.
    const KEY: &'static str;
    /// Lowercase HTTP header name carrying the value (for example `"authorization"` or `"x-tenant"`).
    const HEADER: &'static str;

    /// Parse a present, non-duplicate, RFC 9110 §5.5 valid header value.
    fn parse(raw: &str) -> Result<Self, ContextHeaderError>;
}

mod sealed {
    pub trait Sealed {}
}

/// Sealed trait describing what context header a [`crate::middleware::Layer`] consumes.
///
/// Implemented exclusively by `rspc` for:
/// - `()` (no context header)
/// - `C` where `C: ContextHeader` (required context header)
/// - `Option<C>` where `C: ContextHeader` (optional context header)
pub trait FromContextHeader: sealed::Sealed + Sized + Send + 'static {
    #[doc(hidden)]
    fn registration() -> Option<RegisteredContextHeader>;

    #[doc(hidden)]
    fn extract(parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderError>;
}

impl sealed::Sealed for () {}

impl FromContextHeader for () {
    fn registration() -> Option<RegisteredContextHeader> {
        None
    }

    fn extract(_parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderError> {
        Ok(())
    }
}

fn registration<C: ContextHeader>(required: bool) -> RegisteredContextHeader {
    RegisteredContextHeader {
        spec: ContextHeaderSpec {
            key: C::KEY,
            header: C::HEADER,
            required,
        },
        parse: Arc::new(|raw| C::parse(raw).map(|v| Box::new(v) as Box<dyn Any + Send>)),
    }
}

impl<C: ContextHeader> sealed::Sealed for C {}

impl<C: ContextHeader> FromContextHeader for C {
    fn registration() -> Option<RegisteredContextHeader> {
        Some(registration::<C>(true))
    }

    fn extract(parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderError> {
        parsed.take::<C>(C::KEY).ok_or_else(|| {
            ContextHeaderError::unauthorized(format!(
                "missing required context header '{}'",
                C::KEY
            ))
        })
    }
}

impl<C: ContextHeader> sealed::Sealed for Option<C> {}

impl<C: ContextHeader> FromContextHeader for Option<C> {
    fn registration() -> Option<RegisteredContextHeader> {
        Some(registration::<C>(false))
    }

    fn extract(parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderError> {
        Ok(parsed.take::<C>(C::KEY))
    }
}
