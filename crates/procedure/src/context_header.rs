use std::{
    any::Any,
    borrow::Cow,
    collections::HashMap,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

/// Metadata describing one context header value declared by a procedure's middleware chain
/// (`PROTOCOL.md` CTX-01).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextHeaderSpec {
    /// TypeScript key name in `Procedures[...]["context"]` and `contextHeaders` (e.g. `"auth"`).
    pub key: &'static str,
    /// Lowercase HTTP header name carrying the value (e.g. `"authorization"`).
    pub header: &'static str,
    /// `true` for required `C: ContextHeader`, `false` for optional `Option<C>`.
    pub required: bool,
}

/// Error returned by a [`ContextHeader`] parser when a header value is malformed or rejected.
///
/// `message` MUST NOT contain the raw header value (`PROTOCOL.md` CTX-04).
/// Status codes `400..=499` are sent to the client as `failure` code `ContextHeader`;
/// status codes `>= 500` are converted to `500 Internal` with no detail leaked (`ENV-06`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextHeaderParseError {
    status: u16,
    message: Cow<'static, str>,
}

impl ContextHeaderParseError {
    fn missing(key: &str) -> Self {
        Self::unauthorized(format!("missing required context header '{key}'"))
    }

    /// Create a parse error with an explicit HTTP status code and safe human-readable message.
    pub fn new(status: u16, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    /// Create a `400 Bad Request` context header parse error.
    pub fn bad_request(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(400, message)
    }

    /// Create a `401 Unauthorized` context header parse error.
    pub fn unauthorized(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(401, message)
    }

    /// HTTP status code associated with this error.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Safe human-readable error message (MUST NOT contain raw header values).
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ContextHeaderParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ContextHeaderParseError {}

/// Failure produced when extracting and parsing a procedure's declared context headers.
pub enum ContextHeaderFailure {
    /// A header was missing (when required), duplicate, invalid per RFC 9110 §5.5, or rejected by
    /// the parser (`status >= 500` must be treated as `500 Internal` by the transport).
    Rejected(ContextHeaderParseError),
    /// A `ContextHeader::parse` implementation panicked (`ORD-03`, `ENV-06`).
    Panicked(Box<dyn Any + Send>),
}

impl fmt::Debug for ContextHeaderFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(err) => f.debug_tuple("Rejected").field(err).finish(),
            Self::Panicked(_) => f.write_str("Panicked(<payload>)"),
        }
    }
}

/// Result of looking up one header name in an incoming request (`PROTOCOL.md` CTX-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderLookupResult<'a> {
    /// The header is absent.
    Missing,
    /// Exactly one header value was present and contains valid UTF-8 text.
    Single(&'a str),
    /// The header appeared more than once on the request.
    Duplicate,
    /// The header value contained non-ASCII or invalid bytes.
    InvalidBytes,
}

/// Transport-provided header lookup passed into [`crate::Procedure::parse_context_header`].
pub trait HeaderLookup {
    fn lookup_header(&self, name: &str) -> HeaderLookupResult<'_>;
}

/// Type-erased parser function registered per context header key.
pub type ContextHeaderParser =
    Arc<dyn Fn(&str) -> Result<Box<dyn Any + Send>, ContextHeaderParseError> + Send + Sync>;

/// One registered context header extractor attached to a built [`crate::Procedure`].
#[derive(Clone)]
pub struct RegisteredContextHeader {
    pub spec: ContextHeaderSpec,
    pub parse: ContextHeaderParser,
}

impl fmt::Debug for RegisteredContextHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredContextHeader")
            .field("spec", &self.spec)
            .finish()
    }
}

/// Map of parsed, type-erased context header values for one procedure invocation.
#[derive(Default)]
pub struct ParsedContextHeaders {
    values: HashMap<&'static str, Box<dyn Any + Send>>,
    /// Validated `Last-Event-ID` of a resumed subscription (`PROTOCOL.md` RESUME-03).
    pub last_event_id: Option<Arc<str>>,
}

impl ParsedContextHeaders {
    /// Insert one parsed context header value under its declared `key`.
    pub fn insert(&mut self, key: &'static str, value: Box<dyn Any + Send>) {
        self.values.insert(key, value);
    }

    /// Take and downcast the parsed context header value for `key`, if present.
    pub fn take<T: 'static>(&mut self, key: &'static str) -> Option<T> {
        let boxed = self.values.remove(key)?;
        boxed.downcast::<T>().ok().map(|b| *b)
    }

    /// Returns `true` if no context header values were stored.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

impl fmt::Debug for ParsedContextHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedContextHeaders")
            .field("count", &self.values.len())
            .finish()
    }
}

/// RFC 9110 §5.5 field value check: only visible ASCII (`0x21..=0x7E`), SP (`0x20`), and HTAB
/// (`0x09`) are permitted.
pub fn is_valid_field_value(raw: &str) -> bool {
    raw.bytes()
        .all(|b| b == b'\t' || b == b' ' || (0x21..=0x7E).contains(&b))
}

/// Validate a lowercase HTTP header token (`[a-z0-9!#$%&'*+.^_`|~-]+`, RFC 9110 §5.6.2).
pub fn is_valid_header_name(header: &str) -> bool {
    !header.is_empty()
        && header.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "content-type",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "last-event-id",
    "origin",
    "referer",
    "rspc-protocol",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
    "x-rspc-etag",
    "x-rspc-trace-id",
];

/// Returns `true` if `header` (assumed lowercase) is forbidden for context header because it
/// carries ambient credentials, is owned by the protocol, or is a Fetch forbidden request header.
pub fn is_reserved_header_name(header: &str) -> bool {
    RESERVED_HEADERS.contains(&header) || header.starts_with("proxy-") || header.starts_with("sec-")
}

/// Validate a TypeScript identifier for `ContextHeader::KEY`.
pub fn is_valid_context_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !matches!(
            key,
            "__proto__" | "constructor" | "prototype" | "toString" | "valueOf" | "toJSON" | "then"
        )
}

/// Parse all declared context headers in registration order (`PROTOCOL.md` CTX-03, CTX-04).
pub fn parse_context_headers(
    specs: &[RegisteredContextHeader],
    headers: &dyn HeaderLookup,
) -> Result<ParsedContextHeaders, ContextHeaderFailure> {
    let mut parsed = ParsedContextHeaders::default();

    for entry in specs {
        let key = entry.spec.key;
        let raw = match headers.lookup_header(entry.spec.header) {
            HeaderLookupResult::Missing if !entry.spec.required => continue,
            HeaderLookupResult::Missing => Err(ContextHeaderParseError::missing(key)),
            HeaderLookupResult::Duplicate => Err(ContextHeaderParseError::bad_request(format!(
                "duplicate context header for '{key}'"
            ))),
            HeaderLookupResult::Single(raw) if is_valid_field_value(raw) => Ok(raw),
            HeaderLookupResult::Single(_) | HeaderLookupResult::InvalidBytes => {
                Err(ContextHeaderParseError::bad_request(format!(
                    "invalid context header value for '{key}'"
                )))
            }
        }
        .map_err(ContextHeaderFailure::Rejected)?;
        let value = catch_unwind(AssertUnwindSafe(|| (entry.parse)(raw)))
            .map_err(ContextHeaderFailure::Panicked)?
            .map_err(ContextHeaderFailure::Rejected)?;
        parsed.insert(key, value);
    }

    Ok(parsed)
}

/// A typed value sent by the client in an explicit HTTP header alongside a procedure call
/// (`PROTOCOL.md` CTX-01..CTX-07).
///
/// `parse` performs pure parsing only (no I/O or verification). Verification belongs in asynchronous
/// middleware where failures produce typed `middleware_error` responses.
///
/// Error messages returned by `parse` MUST NOT echo `raw` (`PROTOCOL.md` CTX-04).
pub trait ContextHeader: Sized + Send + 'static {
    /// Property name in generated TypeScript `Procedures[...]["context"]` and `contextHeaders`.
    const KEY: &'static str;
    /// Lowercase HTTP header name carrying the value (for example `"authorization"` or `"x-tenant"`).
    const HEADER: &'static str;

    /// Parse a present, non-duplicate, RFC 9110 §5.5 valid header value.
    fn parse(raw: &str) -> Result<Self, ContextHeaderParseError>;
}

mod sealed {
    pub trait Sealed {}
}

/// Sealed trait describing what context header middleware consumes.
///
/// Implemented exclusively by `rspc` for:
/// - `()` (no context header)
/// - `C` where `C: ContextHeader` (required context header)
/// - `Option<C>` where `C: ContextHeader` (optional context header)
pub trait FromContextHeader: sealed::Sealed + Sized + Send + 'static {
    #[doc(hidden)]
    fn registration() -> Option<RegisteredContextHeader>;

    #[doc(hidden)]
    fn extract(parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderParseError>;
}

impl sealed::Sealed for () {}

impl FromContextHeader for () {
    fn registration() -> Option<RegisteredContextHeader> {
        None
    }

    fn extract(_parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderParseError> {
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

    fn extract(parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderParseError> {
        parsed
            .take(C::KEY)
            .ok_or_else(|| ContextHeaderParseError::missing(C::KEY))
    }
}

impl<C: ContextHeader> sealed::Sealed for Option<C> {}

impl<C: ContextHeader> FromContextHeader for Option<C> {
    fn registration() -> Option<RegisteredContextHeader> {
        Some(registration::<C>(false))
    }

    fn extract(parsed: &mut ParsedContextHeaders) -> Result<Self, ContextHeaderParseError> {
        Ok(parsed.take::<C>(C::KEY))
    }
}
