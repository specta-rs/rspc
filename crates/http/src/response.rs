use http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header};
use rspc_procedure::{ContextEntry, DynOutput, ProcedureError, ProcedureKind};
use rspc_protocol::{Encoder, Frame, Outcome, refresh::RefreshBudget};
pub use rspc_protocol::{format_panic, format_procedure_error};

use crate::HttpMapping;

/// `Content-Type` header for unary JSON responses (`RES-01`).
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// `Cache-Control` header for unary JSON responses (`RES-01`).
pub const JSON_CACHE_CONTROL: &str = "no-store";

/// `Cache-Control` header for non-SSE responses of procedures declaring context header (`CTX-05`).
pub const JSON_PRIVATE_CACHE_CONTROL: &str = "private, no-store";

const NOT_FOUND_JSON: &str =
    r#"{"type":"failure","code":"NotFound","message":"procedure not found"}"#;
const METHOD_NOT_ALLOWED_JSON: &str =
    r#"{"type":"failure","code":"MethodNotAllowed","message":"method not allowed"}"#;
const UNSUPPORTED_MEDIA_TYPE_JSON: &str = r#"{"type":"failure","code":"UnsupportedMediaType","message":"content-type must be application/json"}"#;
const PAYLOAD_TOO_LARGE_JSON: &str =
    r#"{"type":"failure","code":"PayloadTooLarge","message":"request body too large"}"#;
const FORBIDDEN_JSON: &str =
    r#"{"type":"failure","code":"Forbidden","message":"request forbidden"}"#;

fn json_response(
    is_head: bool,
    status: StatusCode,
    allow: Option<&'static str>,
    bytes: impl Into<Vec<u8>>,
) -> Response<Vec<u8>> {
    let bytes = bytes.into();
    let content_length = bytes.len();
    let body = if is_head { Vec::new() } else { bytes };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(JSON_CONTENT_TYPE),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_CACHE_CONTROL),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
    if let Some(allow) = allow {
        headers.insert(header::ALLOW, HeaderValue::from_static(allow));
    }
    resp
}

/// Build a `404 NotFound` JSON response (`HTTP-01`, `HTTP-02`, `HTTP-05`).
pub fn not_found_response(is_head: bool) -> Response<Vec<u8>> {
    json_response(is_head, StatusCode::NOT_FOUND, None, NOT_FOUND_JSON)
}

/// Build a `405 MethodNotAllowed` JSON response with `Allow` header (`HTTP-03`, `HTTP-04`, `HTTP-05`).
pub fn method_not_allowed_response(is_head: bool, kind: ProcedureKind) -> Response<Vec<u8>> {
    let allow = if crate::allowed_methods(kind).contains(&Method::GET) {
        "GET, POST"
    } else {
        "POST"
    };
    json_response(
        is_head,
        StatusCode::METHOD_NOT_ALLOWED,
        Some(allow),
        METHOD_NOT_ALLOWED_JSON,
    )
}

/// Build a `415 UnsupportedMediaType` JSON response (`IN-03`).
pub fn unsupported_media_type_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        None,
        UNSUPPORTED_MEDIA_TYPE_JSON,
    )
}

/// Build a `413 PayloadTooLarge` JSON response (`IN-05`).
pub fn payload_too_large_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::PAYLOAD_TOO_LARGE,
        None,
        PAYLOAD_TOO_LARGE_JSON,
    )
}

/// Build a `403 Forbidden` JSON response (for example, disallowed browser Origin or missing upload header).
pub fn forbidden_response() -> Response<Vec<u8>> {
    json_response(false, StatusCode::FORBIDDEN, None, FORBIDDEN_JSON)
}

/// Build a `400 BadInput` JSON response (`IN-02`, `IN-06`, `IN-07`).
pub fn bad_input_response(message: &str) -> Response<Vec<u8>> {
    frame_response(Frame::bad_input(message))
}

pub fn internal_error_response() -> Response<Vec<u8>> {
    frame_response(Frame::internal(""))
}

pub fn timeout_response() -> Response<Vec<u8>> {
    frame_response(Frame::timeout())
}

pub fn unavailable_response() -> Response<Vec<u8>> {
    frame_response(Frame::unavailable())
}

/// Project a v3 outcome onto HTTP without reserializing the envelope.
pub fn frame_response(frame: Frame) -> Response<Vec<u8>> {
    let has_scope = frame
        .fresh
        .as_ref()
        .and_then(|f| f.scope.as_ref())
        .is_some();
    let status = match frame.outcome {
        Outcome::Ok | Outcome::Done => StatusCode::OK,
        Outcome::Domain => StatusCode::UNPROCESSABLE_ENTITY,
        Outcome::Middleware(s) => {
            StatusCode::from_u16(s).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY)
        }
        Outcome::BadInput => StatusCode::BAD_REQUEST,
        Outcome::BadContext(s) => StatusCode::from_u16(s).unwrap_or(StatusCode::BAD_REQUEST),
        Outcome::Timeout => StatusCode::GATEWAY_TIMEOUT,
        Outcome::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Outcome::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut resp = json_response(false, status, None, frame.json);
    if has_scope {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
        );
    }
    resp
}

/// Returns `true` for HTTP and CDN cache-control directive headers:
/// `Cache-Control`, `CDN-Cache-Control`, RFC 9213 targeted `*-CDN-Cache-Control`
/// (such as `Cloudflare-CDN-Cache-Control` or `Vercel-CDN-Cache-Control`),
/// `Surrogate-Control`, `Expires`, `X-Accel-Expires`, and `Edge-Control`.
pub fn is_cache_directive_header(name: &str) -> bool {
    is_cdn_cache_directive_header(name)
        || name.eq_ignore_ascii_case("cache-control")
        || name.eq_ignore_ascii_case("expires")
}

fn is_cdn_cache_directive_header(name: &str) -> bool {
    const TARGETED_SUFFIX: &str = "-cdn-cache-control";
    name.eq_ignore_ascii_case("cdn-cache-control")
        || name.eq_ignore_ascii_case("surrogate-control")
        || name.eq_ignore_ascii_case("x-accel-expires")
        || name.eq_ignore_ascii_case("edge-control")
        || (name.len() > TARGETED_SUFFIX.len()
            && name.as_bytes()[name.len() - TARGETED_SUFFIX.len()..]
                .eq_ignore_ascii_case(TARGETED_SUFFIX.as_bytes()))
}

/// Remove all HTTP and CDN cache-directive headers from `headers`.
pub fn strip_cache_directive_headers(headers: &mut HeaderMap) {
    let to_remove: Vec<http::HeaderName> = headers
        .keys()
        .filter(|name| is_cache_directive_header(name.as_str()))
        .cloned()
        .collect();
    for name in to_remove {
        headers.remove(name);
    }
}

fn inspect_cache_directive(
    segment: &str,
    check_bypass_cache: bool,
    saw_any: &mut bool,
    has_disallow: &mut bool,
) {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return;
    }
    *saw_any = true;
    let name = trimmed.split('=').next().unwrap_or("").trim();
    if name.eq_ignore_ascii_case("no-store")
        || (check_bypass_cache && name.eq_ignore_ascii_case("bypass-cache"))
    {
        *has_disallow = true;
    }
}

fn parse_cache_directives<'a>(
    values: impl Iterator<Item = &'a HeaderValue>,
    check_bypass_cache: bool,
) -> (bool, bool) {
    let mut saw_any = false;
    let mut has_disallow = false;
    for value in values {
        let Ok(raw) = value.to_str() else {
            return (false, true);
        };
        let bytes = raw.as_bytes();
        let mut start = 0;
        let mut in_quotes = false;
        let mut escaped = false;
        for (idx, &b) in bytes.iter().enumerate() {
            if in_quotes {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_quotes = false;
                }
            } else if b == b'"' {
                in_quotes = true;
            } else if b == b',' {
                inspect_cache_directive(
                    &raw[start..idx],
                    check_bypass_cache,
                    &mut saw_any,
                    &mut has_disallow,
                );
                start = idx + 1;
            }
        }
        inspect_cache_directive(
            &raw[start..],
            check_bypass_cache,
            &mut saw_any,
            &mut has_disallow,
        );
    }
    (saw_any, has_disallow)
}

/// Returns `true` when HTTP or CDN cache-directive headers permit caching or conditional
/// revalidation and `Set-Cookie` is absent.
///
/// Recognizes both standard `Cache-Control` (RFC 9111) and CDN-targeted directives
/// (`CDN-Cache-Control`, `*-CDN-Cache-Control`, `Surrogate-Control`, `X-Accel-Expires`,
/// `Edge-Control`) per RFC 9213, so `Cache-Control: no-store` paired with
/// `CDN-Cache-Control: max-age=60` is treated as cacheable.
pub fn response_is_http_cacheable(headers: &HeaderMap) -> bool {
    if headers.contains_key(header::SET_COOKIE) {
        return false;
    }

    for name in headers.keys() {
        let key = name.as_str();
        if !is_cdn_cache_directive_header(key) {
            continue;
        }
        if key.eq_ignore_ascii_case("x-accel-expires") {
            let mut saw_any = false;
            let mut disabled = false;
            for val in headers.get_all(name) {
                match val.to_str().map(str::trim) {
                    Ok("") => {}
                    Ok(v) if v == "0" || v.eq_ignore_ascii_case("off") => {
                        saw_any = true;
                        disabled = true;
                    }
                    Ok(_) => saw_any = true,
                    Err(_) => disabled = true,
                }
            }
            if saw_any && !disabled {
                return true;
            }
        } else {
            let check_bypass = key.eq_ignore_ascii_case("edge-control");
            let (saw_any, has_disallow) =
                parse_cache_directives(headers.get_all(name).iter(), check_bypass);
            if saw_any && !has_disallow {
                return true;
            }
        }
    }

    let (saw_any, has_no_store) =
        parse_cache_directives(headers.get_all(header::CACHE_CONTROL).iter(), false);
    saw_any && !has_no_store
}

/// Evaluate an HTTP `If-None-Match` field value against `current_opaque_tag` (the unquoted
/// entity-tag value) using RFC 9110 §13.1.2 weak comparison.
///
/// Supports `*`, comma-separated lists of strong (`"tag"`) and weak (`W/"tag"`) entity-tags,
/// and commas occurring inside quoted opaque-tags.
pub fn if_none_match_matches(if_none_match: &str, current_opaque_tag: &str) -> bool {
    let trimmed = if_none_match.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "*" {
        return true;
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        // Optional case-sensitive `W/` weak indicator (RFC 9110 §8.8.3).
        if bytes[i..].starts_with(b"W/") {
            i += 2;
        }

        if bytes.get(i) != Some(&b'"') {
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        i += 1;
        let tag_start = i;
        while i < bytes.len() && bytes[i] != b'"' {
            i += 1;
        }
        if i >= bytes.len() {
            return false;
        }
        let tag = &trimmed[tag_start..i];
        i += 1;

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let valid_delim = i == bytes.len() || bytes[i] == b',';
        if !valid_delim {
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        if tag == current_opaque_tag {
            return true;
        }
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
    }
    false
}

/// Attach a weak full-body `ETag` (`W/"<hash>"`) to a cacheable JSON `GET` response and evaluate
/// an optional `If-None-Match` precondition per RFC 9110 §13.1.2 / §15.4.5.
///
/// Returns `true` when the response was converted to `304 Not Modified` (body cleared and
/// `Content-Type`/`Content-Length` removed while preserving `ETag`, cache directives, `Vary`,
/// and other staged headers).
pub fn apply_http_cache_validator(
    response: &mut Response<Vec<u8>>,
    if_none_match: Option<&str>,
) -> bool {
    let opaque = rspc_procedure::freshness::compute_etag(response.body());
    if let Ok(etag_val) = HeaderValue::from_str(&format!("W/\"{opaque}\"")) {
        response.headers_mut().insert(header::ETAG, etag_val);
    }
    if if_none_match.is_some_and(|raw| if_none_match_matches(raw, &opaque)) {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response.body_mut().clear();
        response.headers_mut().remove(header::CONTENT_TYPE);
        response.headers_mut().remove(header::CONTENT_LENGTH);
        return true;
    }
    false
}

/// Merge `names` into `Vary`, splitting comma-separated values, keeping existing entries,
/// skipping case-insensitive duplicates, and canonicalizing any list containing `*` to `*`.
pub fn append_vary<'a>(headers: &mut HeaderMap, names: impl IntoIterator<Item = &'a str>) {
    let existing = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let incoming = names
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let mut vary_names: Vec<String> = Vec::new();
    for name in existing.chain(incoming) {
        if name == "*" {
            headers.insert(header::VARY, HeaderValue::from_static("*"));
            return;
        }
        if !vary_names.iter().any(|v| v.eq_ignore_ascii_case(&name)) {
            vary_names.push(name);
        }
    }
    if !vary_names.is_empty()
        && let Ok(val) = HeaderValue::from_str(&vary_names.join(", "))
    {
        headers.insert(header::VARY, val);
    }
}

/// Apply `Vary` on `GET` for procedures declaring [`rspc_procedure::CallContext`] without
/// altering `Cache-Control` (`PROTOCOL.md` CTX-05).
pub fn apply_context_vary(
    headers: &mut HeaderMap,
    method: &Method,
    mapping: &HttpMapping,
    contexts: &[ContextEntry],
) {
    if !contexts.is_empty() && method == Method::GET {
        append_vary(headers, mapping.header_names_for(contexts));
    }
}

/// Apply `Cache-Control: private, no-store` (and `Vary` on `GET`) to non-SSE responses of
/// procedures or routes that declare [`rspc_procedure::CallContext`] (`PROTOCOL.md` CTX-05).
pub fn apply_context_headers(
    headers: &mut HeaderMap,
    method: &Method,
    mapping: &HttpMapping,
    contexts: &[ContextEntry],
) {
    if contexts.is_empty() {
        return;
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
    );
    apply_context_vary(headers, method, mapping, contexts);
}

/// Apply `Vary: Last-Event-ID` on `GET` for resumable subscriptions without altering
/// `Cache-Control` (`PROTOCOL.md` RESUME-03).
pub fn apply_resumable_vary(headers: &mut HeaderMap, method: &Method) {
    if method == Method::GET {
        append_vary(headers, ["Last-Event-ID"]);
    }
}

/// Apply `Cache-Control: private, no-store` (and `Vary: Last-Event-ID` on `GET`) to non-SSE
/// responses of resumable subscription procedures (`PROTOCOL.md` RESUME-03).
pub fn apply_resumable_headers(headers: &mut HeaderMap, method: &Method) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
    );
    apply_resumable_vary(headers, method);
}

/// Outcome of feeding one item from a unary (query or mutation) `ProcedureStream` into
/// [`UnaryCollector`].
#[derive(Debug)]
pub enum UnaryStep {
    /// First item was `Ok(T)` and serialized cleanly. The driver MUST poll the procedure stream
    /// once more to confirm end-of-stream (`RES-02`).
    PollEnd,
    /// Terminal HTTP response is ready. The driver MUST drop the procedure stream and send
    /// `response`.
    Respond {
        response: Response<Vec<u8>>,
        /// Confirmed freshness metadata on a successful query.
        fresh: Option<Box<rspc_procedure::freshness::QueryFreshness>>,
        /// Confirmed change metadata on a successful mutation.
        change: Option<Box<rspc_procedure::freshness::ChangeEvent>>,
        /// True when a conditional query matched the client's ETag.
        unchanged: bool,
        /// Raw serialized `data` JSON for freshness-enabled queries.
        data_json: Option<String>,
        /// Async mutation deps pending recording into a `ChangeLog`.
        pending_change: Option<Box<rspc_protocol::PendingChange>>,
        /// Populated for `500 Internal` responses so the driver can log the cause (`ENV-06`).
        log_error: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct CollectorFreshness {
    kind: ProcedureKind,
    freshness: Option<rspc_procedure::StreamFreshness>,
    expected_etag: Option<String>,
}

/// HTTP projection of the shared unary state machine.
#[derive(Debug)]
pub struct UnaryCollector {
    encoder: Encoder,
    limit: Option<usize>,
    freshness: Option<CollectorFreshness>,
}
impl Default for UnaryCollector {
    fn default() -> Self {
        Self::with_response_limit(None)
    }
}

impl UnaryCollector {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_response_limit(limit: Option<usize>) -> Self {
        Self {
            encoder: Encoder::unary(limit),
            limit,
            freshness: None,
        }
    }
    fn rebuild_encoder(&mut self) {
        self.encoder = match &self.freshness {
            Some(f) => Encoder::unary_with_freshness(
                self.limit,
                f.kind,
                f.freshness.clone(),
                f.expected_etag.clone(),
            ),
            None => Encoder::unary(self.limit),
        };
    }
    pub fn with_freshness(
        mut self,
        kind: ProcedureKind,
        freshness: Option<rspc_procedure::StreamFreshness>,
        expected_etag: Option<String>,
    ) -> Self {
        self.freshness = Some(CollectorFreshness {
            kind,
            freshness,
            expected_etag,
        });
        self.rebuild_encoder();
        self
    }
    pub fn on_next(&mut self, item: Option<Result<DynOutput, ProcedureError>>) -> UnaryStep {
        match self.encoder.on_next(item) {
            None => UnaryStep::PollEnd,
            Some(mut frame) => {
                let fresh = frame.fresh.clone().map(Box::new);
                let change = frame.change.take().map(Box::new);
                let unchanged = frame.unchanged;
                let data_json = frame.data_json.take();
                let pending_change = frame.pending_change.take();
                let log_error = frame.log_error.take();
                let response = frame_response(frame);
                UnaryStep::Respond {
                    fresh,
                    change,
                    unchanged,
                    data_json,
                    pending_change,
                    log_error,
                    response,
                }
            }
        }
    }
}

/// Add inline reads to a confirmed mutation response (SFM-04).
pub fn apply_refreshed(base: &mut Response<Vec<u8>>, reads: RefreshBudget) {
    if base.status() != StatusCode::OK || !reads.splice(base.body_mut()) {
        return;
    }
    let len = base.body().len();
    let headers = base.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
    );
}
