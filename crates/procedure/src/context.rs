//! Typed, transport-neutral per-call context values (`PROTOCOL.md` section 8).

use std::{
    any::{Any, TypeId, type_name},
    borrow::Cow,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

/// Maximum number of context entries accepted on a single procedure call.
pub const MAX_CONTEXT_ENTRIES: usize = 64;

/// Maximum UTF-8 byte length of a single context value.
pub const MAX_CONTEXT_VALUE_BYTES: usize = 16 * 1024;

/// Maximum aggregate byte length (keys + values) of all context entries on a single call.
pub const MAX_CONTEXT_BYTES: usize = 64 * 1024;

/// A typed, transport-neutral value attached to a call by the client, such as a session token
/// or active organization ID (`PROTOCOL.md` CTX-01..CTX-07).
///
/// Middleware takes a [`ContextArg`] as its second parameter: `C` (required), `Option<C>`
/// (optional), or a tuple of up to 4 context arguments. TypeScript binds values via
/// `withContext(client, { [KEY]: ... })`.
///
/// `parse` performs pure synchronous parsing only. Async verification (JWKS, database lookups,
/// network calls) belongs in middleware so failures produce typed `middleware_error` responses.
///
/// ```
/// use rspc_procedure::CallContext;
///
/// struct OrganizationId(String);
///
/// impl CallContext for OrganizationId {
///     const KEY: &'static str = "organization";
///     const SENSITIVE: bool = false;
///
///     fn parse(raw: &str) -> Result<Self, &'static str> {
///         raw.starts_with("org_")
///             .then(|| Self(raw.to_owned()))
///             .ok_or("organization id must start with org_")
///     }
/// }
/// ```
///
/// Error messages are `&'static str`, so a parser cannot echo raw credentials back to the client:
/// ```compile_fail
/// struct Echo;
///
/// impl rspc_procedure::CallContext for Echo {
///     const KEY: &'static str = "echo";
///
///     fn parse(raw: &str) -> Result<Self, &'static str> {
///         Err(raw)
///     }
/// }
/// ```
pub trait CallContext: Sized + Send + 'static {
    /// Context key identifier (1..=64 ASCII bytes, starts with `a-z`, ends with `A-Za-z0-9`,
    /// optional single interior `-`, `_`, or `.` separators, not a reserved JavaScript identifier),
    /// unique per router.
    const KEY: &'static str;

    /// Sensitive by default (`true`).
    ///
    /// Sensitive values require an async provider with a separate cache ID in TypeScript (never
    /// a literal string in cache keys or devtools) and must be explicitly configured on HTTP
    /// plans via `.bearer::<C>()`, `.api_key::<C>(...)`, `.header::<C>(...)`, or
    /// `.default_header::<C>()`.
    const SENSITIVE: bool = true;

    /// Pure synchronous parsing of one present, portable printable-ASCII value.
    fn parse(raw: &str) -> Result<Self, &'static str>;
}

/// Transport-neutral metadata describing one [`CallContext`] declared by a procedure or route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextSpec {
    /// Logical key name ([`CallContext::KEY`]).
    pub key: &'static str,
    /// `true` for required `C`, `false` for optional `Option<C>`.
    pub required: bool,
    /// Sensitivity flag ([`CallContext::SENSITIVE`]).
    pub sensitive: bool,
    /// Rust [`TypeId`] of the implementing [`CallContext`] type.
    pub type_id: TypeId,
    /// Human-readable Rust type name for build diagnostics.
    pub type_name: &'static str,
}

impl ContextSpec {
    /// Returns `true` if both specs describe the same [`CallContext`] type and sensitivity.
    /// Procedures in a router may differ only in `required`.
    pub fn same_declaration(&self, other: &Self) -> bool {
        self.key == other.key && self.sensitive == other.sensitive && self.type_id == other.type_id
    }
}

/// Machine-readable reason carried on `BadContext` failure envelopes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextErrorReason {
    /// A required context key was omitted.
    Missing,
    /// A supplied value was malformed or rejected by [`CallContext::parse`].
    Invalid,
    /// The same context key appeared more than once on one call.
    Duplicate,
    /// An undeclared context key was supplied.
    Unknown,
    /// Entry count, individual value length, or aggregate byte size exceeded limits.
    TooLarge,
}

/// Failure produced while preparing a call's resume position and context values before admission
/// or application code runs.
pub enum PrepareError {
    /// Context validation or parsing failed with a safe, non-echoing diagnostic.
    BadContext {
        /// Registered key name when the error pertains to a known key; `None` for global limits
        /// or unknown caller-supplied keys (unknown key text is never echoed).
        key: Option<&'static str>,
        reason: ContextErrorReason,
        message: Cow<'static, str>,
    },
    /// `Last-Event-ID` was malformed, oversized, or sent to a non-resumable procedure.
    BadResume(&'static str),
    /// A [`CallContext::parse`] implementation panicked (`PROTOCOL.md` ORD-03, ENV-06).
    ParserPanicked {
        key: &'static str,
        payload: Box<dyn Any + Send>,
    },
    /// Internal framework invariant violation (never exposes detail to clients).
    Internal(&'static str),
}

impl PrepareError {
    /// Construct a [`PrepareError::BadContext`] failure.
    pub fn bad_context(
        key: Option<&'static str>,
        reason: ContextErrorReason,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self::BadContext {
            key,
            reason,
            message: message.into(),
        }
    }
}

impl fmt::Debug for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadContext {
                key,
                reason,
                message,
            } => f
                .debug_struct("BadContext")
                .field("key", key)
                .field("reason", reason)
                .field("message", message)
                .finish(),
            Self::BadResume(msg) => f.debug_tuple("BadResume").field(msg).finish(),
            Self::ParserPanicked { key, .. } => {
                f.debug_struct("ParserPanicked").field("key", key).finish()
            }
            Self::Internal(msg) => f.debug_tuple("Internal").field(msg).finish(),
        }
    }
}

type ParsedValue = Box<dyn Any + Send>;
type ContextParser = fn(&str) -> Result<ParsedValue, &'static str>;

/// One declared [`CallContext`] slot paired with its plain function-pointer parser.
#[derive(Clone, Copy)]
pub struct ContextEntry {
    pub spec: ContextSpec,
    parse: ContextParser,
}

impl ContextEntry {
    /// Construct a [`ContextEntry`] for `C`.
    pub fn of<C: CallContext>(required: bool) -> Self {
        Self {
            spec: ContextSpec {
                key: C::KEY,
                required,
                sensitive: C::SENSITIVE,
                type_id: TypeId::of::<C>(),
                type_name: type_name::<C>(),
            },
            parse: |raw| C::parse(raw).map(|v| Box::new(v) as ParsedValue),
        }
    }
}

impl fmt::Debug for ContextEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.spec.fmt(f)
    }
}

/// Prepared, single-use parsed context slots and call metadata for one procedure invocation.
///
/// Every declared entry gets an explicit slot (`Some(ParsedValue)` when supplied, `None` when an
/// optional key was omitted). Extracting a key removes its slot so double extraction or missing
/// preparation is distinguishable from an absent optional value.
#[derive(Default)]
pub struct ParsedContext {
    values: Vec<(&'static str, Option<ParsedValue>)>,
    /// Validated `Last-Event-ID` of a resumed subscription (`PROTOCOL.md` RESUME-03).
    pub last_event_id: Option<Arc<str>>,
}

impl ParsedContext {
    /// Validate and parse raw `(key, value)` context pairs against `entries` in chain order.
    pub fn prepare<'a>(
        entries: &[ContextEntry],
        values: impl IntoIterator<Item = (&'a str, &'a str)>,
        last_event_id: Option<Arc<str>>,
    ) -> Result<Self, PrepareError> {
        let mut raw_slots: Vec<Option<&'a str>> = vec![None; entries.len()];
        let mut total_bytes = 0usize;

        for (count, (name, value)) in values.into_iter().enumerate() {
            if count >= MAX_CONTEXT_ENTRIES {
                return Err(PrepareError::bad_context(
                    None,
                    ContextErrorReason::TooLarge,
                    "too many context entries",
                ));
            }
            let Some(idx) = entries.iter().position(|e| e.spec.key == name) else {
                return Err(PrepareError::bad_context(
                    None,
                    ContextErrorReason::Unknown,
                    "unknown context key",
                ));
            };
            let key = entries[idx].spec.key;
            if raw_slots[idx].is_some() {
                return Err(PrepareError::bad_context(
                    Some(key),
                    ContextErrorReason::Duplicate,
                    format!("duplicate context '{key}'"),
                ));
            }
            if value.len() > MAX_CONTEXT_VALUE_BYTES {
                return Err(PrepareError::bad_context(
                    Some(key),
                    ContextErrorReason::TooLarge,
                    format!("context '{key}' exceeds maximum value size"),
                ));
            }
            total_bytes = total_bytes
                .saturating_add(key.len())
                .saturating_add(value.len());
            if total_bytes > MAX_CONTEXT_BYTES {
                return Err(PrepareError::bad_context(
                    None,
                    ContextErrorReason::TooLarge,
                    "total context size exceeds limit",
                ));
            }
            if !is_valid_context_value(value) {
                return Err(PrepareError::bad_context(
                    Some(key),
                    ContextErrorReason::Invalid,
                    format!(
                        "invalid context '{key}': expected non-empty printable ASCII without surrounding spaces"
                    ),
                ));
            }
            raw_slots[idx] = Some(value);
        }

        let mut parsed = Vec::with_capacity(entries.len());
        for (entry, raw) in entries.iter().zip(raw_slots) {
            let key = entry.spec.key;
            let value = match raw {
                Some(raw) => {
                    let v = catch_unwind(AssertUnwindSafe(|| (entry.parse)(raw)))
                        .map_err(|payload| PrepareError::ParserPanicked { key, payload })?
                        .map_err(|msg| {
                            PrepareError::bad_context(Some(key), ContextErrorReason::Invalid, msg)
                        })?;
                    Some(v)
                }
                None if entry.spec.required => {
                    return Err(PrepareError::bad_context(
                        Some(key),
                        ContextErrorReason::Missing,
                        format!("missing required context '{key}'"),
                    ));
                }
                None => None,
            };
            parsed.push((key, value));
        }

        Ok(Self {
            values: parsed,
            last_event_id,
        })
    }

    /// Consume the prepared slot for `C`.
    ///
    /// Returns `Ok(Some(v))` if present, `Ok(None)` if an optional slot was absent, or `Err` if
    /// the slot was never prepared, was already consumed, or has the wrong Rust type.
    pub fn take<C: CallContext>(&mut self) -> Result<Option<C>, &'static str> {
        let idx = self
            .values
            .iter()
            .position(|(k, _)| *k == C::KEY)
            .ok_or("call context slot was not prepared or already consumed")?;
        let (_, slot) = self.values.swap_remove(idx);
        match slot {
            None => Ok(None),
            Some(boxed) => boxed
                .downcast::<C>()
                .map(|b| Some(*b))
                .map_err(|_| "call context type mismatch"),
        }
    }

    /// Returns `true` if no unconsumed context slots remain.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

impl fmt::Debug for ParsedContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedContext")
            .field("remaining_slots", &self.values.len())
            .field("has_last_event_id", &self.last_event_id.is_some())
            .finish()
    }
}

const RESERVED_CONTEXT_KEYS: &[&str] = &[
    // JS/Object prototype & thenable properties
    "constructor",
    "prototype",
    "toString",
    "valueOf",
    "toJSON",
    "then",
    // JS/TS reserved keywords
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

/// Validate a [`CallContext::KEY`]: 1..=64 ASCII bytes starting with `[a-z]`, ending with
/// `[A-Za-z0-9]`, containing only ASCII alphanumerics or single interior `-`, `_`, or `.`
/// separators, and excluding JavaScript reserved keywords and prototype/thenable property names.
///
/// Every valid key is also a valid OpenAPI `components.securitySchemes` key and normalizes to a
/// valid RFC 9110 HTTP header token in `rspc-http`.
pub fn is_valid_context_key(key: &str) -> bool {
    let is_sep = |b: u8| matches!(b, b'-' | b'_' | b'.');
    let bytes = key.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || is_sep(b))
        && !bytes.windows(2).any(|w| is_sep(w[0]) && is_sep(w[1]))
        && !RESERVED_CONTEXT_KEYS.contains(&key)
}

/// Validate a portable context value across all transports: non-empty printable ASCII
/// (`0x20..=0x7E`), at most [`MAX_CONTEXT_VALUE_BYTES`], with no leading or trailing spaces.
pub fn is_valid_context_value(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_CONTEXT_VALUE_BYTES
        && raw.bytes().all(|b| (0x20..=0x7E).contains(&b))
        && !raw.starts_with(' ')
        && !raw.ends_with(' ')
}

mod sealed {
    pub trait Sealed {}
}

/// Sealed trait describing the second parameter accepted by middleware layers and file route
/// authenticators.
///
/// Implemented for `()`, `C`, `Option<C>` where `C: CallContext`, and tuples of up to 4
/// context arguments.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a valid call context argument",
    note = "take `()`, a type implementing `CallContext`, `Option<C>`, or a tuple of these"
)]
pub trait ContextArg: sealed::Sealed + Sized + Send + 'static {
    #[doc(hidden)]
    fn entries(out: &mut Vec<ContextEntry>);

    #[doc(hidden)]
    fn extract(parsed: &mut ParsedContext) -> Result<Self, &'static str>;
}

impl sealed::Sealed for () {}

impl ContextArg for () {
    fn entries(_out: &mut Vec<ContextEntry>) {}

    fn extract(_parsed: &mut ParsedContext) -> Result<Self, &'static str> {
        Ok(())
    }
}

impl<C: CallContext> sealed::Sealed for C {}

impl<C: CallContext> ContextArg for C {
    fn entries(out: &mut Vec<ContextEntry>) {
        out.push(ContextEntry::of::<C>(true));
    }

    fn extract(parsed: &mut ParsedContext) -> Result<Self, &'static str> {
        parsed
            .take::<C>()?
            .ok_or("missing required prepared call context")
    }
}

impl<C: CallContext> sealed::Sealed for Option<C> {}

impl<C: CallContext> ContextArg for Option<C> {
    fn entries(out: &mut Vec<ContextEntry>) {
        out.push(ContextEntry::of::<C>(false));
    }

    fn extract(parsed: &mut ParsedContext) -> Result<Self, &'static str> {
        parsed.take::<C>()
    }
}

macro_rules! impl_tuple_context_arg {
    ($($arg:ident),+) => {
        impl<$($arg: ContextArg),+> sealed::Sealed for ($($arg,)+) {}

        impl<$($arg: ContextArg),+> ContextArg for ($($arg,)+) {
            fn entries(out: &mut Vec<ContextEntry>) {
                $($arg::entries(out);)+
            }

            fn extract(parsed: &mut ParsedContext) -> Result<Self, &'static str> {
                Ok(($($arg::extract(parsed)?,)+))
            }
        }
    };
}

impl_tuple_context_arg!(A, B);
impl_tuple_context_arg!(A, B, C);
impl_tuple_context_arg!(A, B, C, D);

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Token(String);

    impl CallContext for Token {
        const KEY: &'static str = "token";

        fn parse(raw: &str) -> Result<Self, &'static str> {
            match raw {
                "panic" => panic!("TOP_SECRET"),
                "bad" => Err("malformed token"),
                _ => Ok(Self(raw.to_owned())),
            }
        }
    }

    #[derive(Debug, PartialEq)]
    struct Org(String);

    impl CallContext for Org {
        const KEY: &'static str = "org";
        const SENSITIVE: bool = false;

        fn parse(raw: &str) -> Result<Self, &'static str> {
            Ok(Self(raw.to_owned()))
        }
    }

    fn run<H: ContextArg>(pairs: &[(&str, &str)]) -> Result<H, PrepareError> {
        let mut entries = Vec::new();
        H::entries(&mut entries);
        let mut parsed = ParsedContext::prepare(&entries, pairs.iter().copied(), None)?;
        Ok(H::extract(&mut parsed).unwrap())
    }

    #[test]
    fn key_and_value_validation() {
        for ok in [
            "a",
            "clerkAuth",
            "org2",
            "tenant-id",
            "org_id",
            "acme.tenant",
            "auth.org_2-id",
            "a-B",
            "a".repeat(64).as_str(),
        ] {
            assert!(is_valid_context_key(ok), "{ok:?}");
        }
        for bad in [
            "",
            "Auth",
            "1a",
            "-a",
            "_a",
            ".a",
            "a-",
            "a_",
            "a.",
            "a--b",
            "a__b",
            "a..b",
            "a-_b",
            "a.-b",
            "a:b",
            "a/b",
            "a b",
            "$a",
            "then",
            "toString",
            "class",
            "default",
            "constructor",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_context_key(bad), "{bad:?}");
        }

        assert!(is_valid_context_value("tok_123 ~!"));
        for bad in ["", " tok", "tok ", "a\tb", "a\nb", "café", "\u{7f}"] {
            assert!(!is_valid_context_value(bad), "{bad:?}");
        }
    }

    #[test]
    fn tuple_and_optional_single_use_slots() {
        type Both = (Token, Option<Org>);
        assert_eq!(
            run::<Both>(&[("token", "abc"), ("org", "o1")]).unwrap(),
            (Token("abc".into()), Some(Org("o1".into())))
        );
        assert_eq!(
            run::<Both>(&[("token", "abc")]).unwrap(),
            (Token("abc".into()), None)
        );

        let mut entries = Vec::new();
        <Option<Org>>::entries(&mut entries);
        let mut parsed = ParsedContext::prepare(&entries, [], None).unwrap();
        assert_eq!(<Option<Org>>::extract(&mut parsed), Ok(None));
        assert!(<Option<Org>>::extract(&mut parsed).is_err());
    }

    #[test]
    fn rejects_unknown_duplicate_oversized_invalid_and_panic() {
        assert!(matches!(
            run::<Token>(&[]),
            Err(PrepareError::BadContext {
                key: Some("token"),
                reason: ContextErrorReason::Missing,
                ..
            })
        ));
        assert!(matches!(
            run::<Token>(&[("secretKeyName", "val")]),
            Err(PrepareError::BadContext {
                key: None,
                reason: ContextErrorReason::Unknown,
                ..
            })
        ));
        assert!(matches!(
            run::<Token>(&[("token", "a"), ("token", "b")]),
            Err(PrepareError::BadContext {
                key: Some("token"),
                reason: ContextErrorReason::Duplicate,
                ..
            })
        ));
        let huge = "x".repeat(MAX_CONTEXT_VALUE_BYTES + 1);
        assert!(matches!(
            run::<Token>(&[("token", huge.as_str())]),
            Err(PrepareError::BadContext {
                key: Some("token"),
                reason: ContextErrorReason::TooLarge,
                ..
            })
        ));
        assert!(matches!(
            run::<Token>(&[("token", "bad")]),
            Err(PrepareError::BadContext {
                key: Some("token"),
                reason: ContextErrorReason::Invalid,
                message,
            }) if message == "malformed token"
        ));
        assert!(matches!(
            run::<Token>(&[("token", "panic")]),
            Err(PrepareError::ParserPanicked { key: "token", .. })
        ));
    }
}
