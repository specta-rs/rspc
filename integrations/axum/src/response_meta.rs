use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, Weak},
};

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use rspc_protocol::Outcome;

/// Staged HTTP fields for primary calls, including subscription setup. Install with
/// [`crate::Endpoint::response_meta`]. The default handle is inactive.
///
/// # HTTP and CDN caching
///
/// Responses default to `Cache-Control: no-store` (or `private, no-store` for contextual,
/// resumable, or scoped calls). Successful `GET` queries may opt into HTTP or CDN caching by
/// staging `Cache-Control`, `CDN-Cache-Control`, targeted `*-CDN-Cache-Control`,
/// `Surrogate-Control`, `Expires`, `Vary`, or cache-tag headers (`Surrogate-Key`, `Cache-Tag`).
/// Cache-directive headers are ignored on `POST`, subscriptions, errors, `Set-Cookie`, and
/// `X-Rspc-Etag` unchanged responses; `Vary` is always merged with transport-managed entries.
/// Cacheable `GET` queries automatically emit a weak full-body `ETag`, handle `If-None-Match`
/// with `304 Not Modified`, and omit `X-Rspc-Trace-Id`.
///
/// Three rules before enabling shared caching on a query:
/// - **CDN hits bypass the server**: `ctx_fn`, auth, middleware, and rate limits do not run on a
///   cache hit, and `Authorization` + `public`/`s-maxage` permits shared storage. Only cache
///   intentionally shared reads (use a separate `credentials: "omit"` client transport for public
///   CDN traffic).
/// - **Do not combine CDN caching with `change_feed()` / versioned queries**: stale cached
///   revisions trigger client freshness rejections. Use unscoped or `.unversioned()` queries for
///   CDN-cached endpoints.
/// - **Prefer `max-age=0, s-maxage=N` (or `CDN-Cache-Control`)**: browser `max-age` survives
///   logout and ignores CDN purges, and most CDNs ignore `Vary` unless configured in the cache
///   key.
#[derive(Clone, Debug, Default)]
pub struct ResponseMeta {
    staged: Weak<Mutex<Option<Fields>>>,
    rejection: Option<u16>,
}

/// A rejected write leaves the staged fields unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResponseMetaError {
    Closed,
    InvalidName,
    InvalidValue,
    Reserved,
    InvalidStatus,
    TooManyHeaders,
}

impl fmt::Display for ResponseMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Closed => "response metadata is unavailable or sealed",
            Self::InvalidName => "invalid response header name",
            Self::InvalidValue => "invalid response header value",
            Self::Reserved => "reserved response header",
            Self::InvalidStatus => "middleware rejection status must be 400–499",
            Self::TooManyHeaders => "too many response headers",
        })
    }
}

impl std::error::Error for ResponseMetaError {}

// None selects success. Keep each rejection independent, including a middleware
// 422 which has the same HTTP status as a domain error.
type Fields = HashMap<Option<u16>, HeaderMap>;

pub(crate) struct PendingResponse(Arc<Mutex<Option<Fields>>>);

impl PendingResponse {
    pub(crate) fn new() -> (Self, ResponseMeta) {
        let staged = Arc::new(Mutex::new(Some(Fields::new())));
        let reply = ResponseMeta {
            staged: Arc::downgrade(&staged),
            rejection: None,
        };
        (Self(staged), reply)
    }

    pub(crate) fn seal(self, outcome: Outcome) -> Option<HeaderMap> {
        // Take under the same lock as writers, including any racing with this poll.
        let mut fields = self.0.lock().ok()?.take()?;
        fields.remove(&match outcome {
            Outcome::Ok => None,
            Outcome::Middleware(status) => Some(status),
            _ => return None,
        })
    }
}

impl ResponseMeta {
    /// Stage writes only for a matching `middleware_error`. Writes through this
    /// handle reject statuses outside 400–499. This never changes the status.
    pub fn on_middleware_error(&self, status: u16) -> Self {
        Self {
            staged: self.staged.clone(),
            rejection: Some(status),
        }
    }

    /// Replace all staged values of an application header in this scope.
    pub fn set(&self, name: &str, value: impl AsRef<str>) -> Result<(), ResponseMetaError> {
        self.write(
            application_header(name, self.rejection.is_some())?,
            value.as_ref(),
            false,
        )
    }

    /// Add another value without replacing earlier values.
    pub fn append(&self, name: &str, value: impl AsRef<str>) -> Result<(), ResponseMetaError> {
        self.write(
            application_header(name, self.rejection.is_some())?,
            value.as_ref(),
            true,
        )
    }

    /// Append one serialized `Set-Cookie` field. Checks the cookie pair and
    /// HTTP field syntax. The application supplies and validates the attributes.
    /// A committed cookie disables inline single-flight reads.
    pub fn append_cookie(&self, cookie: impl AsRef<str>) -> Result<(), ResponseMetaError> {
        let cookie = cookie.as_ref();
        let pair = cookie.split(';').next().unwrap_or_default();
        let (name, value) = pair
            .split_once('=')
            .ok_or(ResponseMetaError::InvalidValue)?;
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        // RFC 6265 cookie-name is a token and cookie-octet excludes separators.
        if HeaderName::from_bytes(name.as_bytes()).is_err()
            || !value
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b',' | b';' | b'\\'))
        {
            return Err(ResponseMetaError::InvalidValue);
        }
        self.write(header::SET_COOKIE, cookie, true)
    }

    fn write(&self, name: HeaderName, value: &str, append: bool) -> Result<(), ResponseMetaError> {
        use ResponseMetaError::*;
        if self.rejection.is_some_and(|s| !(400..=499).contains(&s)) {
            return Err(InvalidStatus);
        }
        let value = HeaderValue::from_str(value).map_err(|_| InvalidValue)?;
        let staged = self.staged.upgrade().ok_or(Closed)?;
        let mut guard = staged.lock().map_err(|_| Closed)?;
        let fields = guard
            .as_mut()
            .ok_or(Closed)?
            .entry(self.rejection)
            .or_default();
        // Leave room for the JSON, cache, Vary and trace fields at commit.
        fields.try_reserve(8).map_err(|_| TooManyHeaders)?;
        if append {
            fields.append(name, value);
        } else {
            fields.insert(name, value);
        }
        Ok(())
    }
}

fn application_header(name: &str, is_rejection: bool) -> Result<HeaderName, ResponseMetaError> {
    let name =
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| ResponseMetaError::InvalidName)?;
    if matches!(
        name.as_str(),
        "status"
            | "allow"
            | "date"
            | "rspc-protocol"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "content-type"
            | "content-encoding"
            | "content-range"
            | "pragma"
            | "age"
            | "etag"
            | "last-event-id"
            | "last-modified"
            | "x-accel-buffering"
            | "x-rspc-trace-id"
            | "traceparent"
            | "tracestate"
            | "set-cookie"
    ) || (is_rejection && rspc_http::is_cache_directive_header(name.as_str()))
    {
        return Err(ResponseMetaError::Reserved);
    }
    Ok(name)
}
