//! HTTP header lookup, validation, and naming for [`rspc_procedure::CallContext`].

use http::HeaderMap;

/// Outcome of reading a single HTTP header from a request (`PROTOCOL.md` CTX-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderLookupResult<'a> {
    /// No header with this name was present.
    Missing,
    /// Exactly one valid UTF-8 header value was present.
    Single(&'a str),
    /// Two or more headers with this name were present (rejected as duplicate).
    Duplicate,
    /// Header value contained non-UTF-8 bytes.
    InvalidBytes,
}

/// Read-only lookup over HTTP request headers (`PROTOCOL.md` CTX-03).
pub trait HeaderLookup {
    fn lookup_header(&self, name: &str) -> HeaderLookupResult<'_>;
}

/// Sans-I/O [`HeaderLookup`] adapter over an [`http::HeaderMap`] (`PROTOCOL.md` CTX-03).
pub struct HeaderMapLookup<'a>(pub &'a HeaderMap);

impl<'a> HeaderMapLookup<'a> {
    /// Look up `name` preserving the `'a` lifetime of the underlying [`HeaderMap`].
    pub fn get(&self, name: &str) -> HeaderLookupResult<'a> {
        let mut iter = self.0.get_all(name).iter();
        let Some(first) = iter.next() else {
            return HeaderLookupResult::Missing;
        };
        if iter.next().is_some() {
            return HeaderLookupResult::Duplicate;
        }
        match first.to_str() {
            Ok(s) => HeaderLookupResult::Single(s),
            Err(_) => HeaderLookupResult::InvalidBytes,
        }
    }
}

impl HeaderLookup for HeaderMapLookup<'_> {
    fn lookup_header(&self, name: &str) -> HeaderLookupResult<'_> {
        self.get(name)
    }
}

/// HTTP wire representation of one [`rspc_procedure::CallContext`] key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HttpScheme {
    /// Ordinary HTTP header (`400 BadContext` on missing or invalid).
    Header,
    /// `Authorization: Bearer <token>` (`401 BadContext` on missing or invalid; strips
    /// case-insensitive `"Bearer "` before calling `CallContext::parse`).
    Bearer,
    /// Named API-key credential header (`401 BadContext` on missing or invalid).
    ApiKey,
}

impl HttpScheme {
    /// Whether missing or invalid values under this scheme return HTTP `401 Unauthorized` instead
    /// of `400 Bad Request`.
    pub const fn is_auth(self) -> bool {
        matches!(self, Self::Bearer | Self::ApiKey)
    }

    /// Stable name used in contract hashes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Header => "header",
            Self::Bearer => "bearer",
            Self::ApiKey => "api-key",
        }
    }
}

/// Resolved HTTP header mapping for one declared [`rspc_procedure::CallContext`] key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpContextBinding {
    /// Logical [`rspc_procedure::CallContext::KEY`].
    pub key: &'static str,
    /// Lowercase HTTP header name.
    pub header: String,
    /// HTTP wire scheme controlling `Bearer` stripping and `401` vs `400` status mapping.
    pub scheme: HttpScheme,
    /// Mirrors [`rspc_procedure::CallContext::SENSITIVE`].
    pub sensitive: bool,
}

/// Derive the default lowercase HTTP header name (`x-rspc-ctx-<kebab>`) for a
/// [`rspc_procedure::CallContext::KEY`].
///
/// Uppercase ASCII letters split into `-<lower>` (unless preceded by a separator), and `_` / `.`
/// separators normalize to `-` so proxies such as nginx do not strip default headers.
pub fn default_header_name(key: &str) -> String {
    let mut out = String::with_capacity("x-rspc-ctx-".len() + key.len() + 4);
    out.push_str("x-rspc-ctx-");
    for byte in key.bytes() {
        if byte.is_ascii_uppercase() {
            if !out.ends_with('-') {
                out.push('-');
            }
            out.push(byte.to_ascii_lowercase() as char);
        } else if matches!(byte, b'_' | b'.') {
            out.push('-');
        } else {
            out.push(byte as char);
        }
    }
    out
}

/// Validate a lowercase HTTP header field name (RFC 9110 `token`, lowercase ASCII only).
pub fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| {
            matches!(
                b,
                b'a'..=b'z'
                    | b'0'..=b'9'
                    | b'!'
                    | b'#'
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

/// Fetch-forbidden request headers, protocol-owned headers, and the reserved `x-rspc-*` prefix
/// cannot be chosen by explicit `.header::<C>(...)` / `.api_key::<C>(...)` mappings.
pub fn is_reserved_header_name(name: &str) -> bool {
    if name.starts_with("proxy-") || name.starts_with("sec-") || name.starts_with("x-rspc-") {
        return true;
    }
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "accept-encoding"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "cache-control"
            | "connection"
            | "content-length"
            | "content-type"
            | "cookie"
            | "date"
            | "dnt"
            | "expect"
            | "host"
            | "if-match"
            | "if-none-match"
            | "keep-alive"
            | "last-event-id"
            | "origin"
            | "pragma"
            | "range"
            | "referer"
            | "set-cookie"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "via"
    )
}

/// Strip the case-insensitive `"Bearer "` prefix from an HTTP `Authorization` header value.
///
/// Returns `None` if the scheme is missing or applied twice. A client that frames an already
/// framed token must fail here, not hand `"Bearer ..."` to `CallContext::parse`.
pub(crate) fn strip_bearer_prefix(raw: &str) -> Option<&str> {
    fn strip(raw: &str) -> Option<&str> {
        let (scheme, token) = raw.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then_some(token)
    }
    strip(raw).filter(|token| strip(token).is_none())
}
