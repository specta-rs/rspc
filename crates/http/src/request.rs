use std::borrow::Cow;

use http::{header, request::Parts, HeaderMap, Method, Response};
use rspc_procedure::{HeaderLookup, HeaderLookupResult, Procedure, ProcedureKind, Procedures};
use serde::de::IgnoredAny;

/// Sans-I/O [`HeaderLookup`] adapter over an [`http::HeaderMap`] (`PROTOCOL.md` CTX-03).
pub struct HeaderMapLookup<'a>(pub &'a HeaderMap);

impl HeaderLookup for HeaderMapLookup<'_> {
    fn lookup_header(&self, name: &str) -> HeaderLookupResult<'_> {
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

use crate::response::{
    bad_input_response, method_not_allowed_response, not_found_response,
    payload_too_large_response, unsupported_media_type_response,
};

/// Result of evaluating `ORD-01` steps 1 to 5 on an HTTP request head.
pub enum HeadDecision<'a, TCtx> {
    /// Steps 1 to 5 failed (`404`, `405`, `415`, `413`, or `GET` `400`).
    /// Send immediately without running any application code (`ORD-02`).
    Respond(Response<Vec<u8>>),
    /// `POST` passed steps 1 to 4. Read body chunks into `body` (`IN-05`), then call
    /// [`BodyReader::finish`] to complete step 5.
    ReadBody {
        procedure: &'a Procedure<TCtx>,
        body: BodyReader,
    },
    /// `GET` passed steps 1 to 5. Proceed to step 6 (context build) and step 7 (deserialization).
    Ready {
        procedure: &'a Procedure<TCtx>,
        raw_json: Cow<'static, str>,
    },
}

/// Bounded sans-I/O accumulator for `POST` request bodies (`IN-04`, `IN-05`, `IN-06`).
#[derive(Debug)]
pub struct BodyReader {
    limit: usize,
    buf: Vec<u8>,
}

impl BodyReader {
    /// Create a new bounded body accumulator with maximum capacity `limit` bytes (`IN-05`).
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            buf: Vec::new(),
        }
    }

    /// Maximum permitted body size in bytes.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Append the next body chunk. Returns `Err(413 PayloadTooLarge)` immediately without
    /// buffering if the chunk would exceed `limit` (`IN-05`).
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), Response<Vec<u8>>> {
        if self.buf.len().saturating_add(chunk.len()) > self.limit {
            return Err(payload_too_large_response());
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    /// Convert a client-side body read error (such as incorrect chunk framing or an incomplete
    /// body) into `400 BadInput` with a constant message that never leaks inner error sources
    /// (`IN-06`, `ENV-05`, `ENV-06`).
    pub fn fail_io(self) -> Response<Vec<u8>> {
        bad_input_response("failed reading request body")
    }

    /// Validate the buffered bytes once EOF is reached (`IN-04`, `IN-06`).
    ///
    /// A zero-length body becomes `"null"`. Otherwise, the bytes must be UTF-8 text containing
    /// exactly one JSON value (validated with `IgnoredAny` to avoid pre-auth AST heap
    /// amplification).
    pub fn finish(self) -> Result<Cow<'static, str>, Response<Vec<u8>>> {
        if self.buf.is_empty() {
            return Ok(Cow::Borrowed("null"));
        }
        let text = String::from_utf8(self.buf)
            .map_err(|e| bad_input_response(&format!("invalid UTF-8 in input: {e}")))?;
        serde_json::from_str::<IgnoredAny>(&text)
            .map_err(|e| bad_input_response(&e.to_string()))?;
        Ok(Cow::Owned(text))
    }
}

/// Normalize a mount prefix to either `""` (for `"/"` or `""`) or `"/segment..."` with no
/// trailing slash.
pub fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

/// Match a raw undecoded request path against `prefix` and `procedures` (`HTTP-01`, `HTTP-02`).
///
/// `prefix` should already be normalized via [`normalize_prefix`].
pub fn lookup_procedure<'a, TCtx>(
    prefix: &str,
    raw_path: &str,
    procedures: &'a Procedures<TCtx>,
) -> Option<&'a Procedure<TCtx>> {
    lookup_procedure_with_key(prefix, raw_path, procedures).map(|(_, proc)| proc)
}

/// Like [`lookup_procedure`], returning both the matched procedure key and [`Procedure`] reference.
pub fn lookup_procedure_with_key<'a, TCtx>(
    prefix: &str,
    raw_path: &str,
    procedures: &'a Procedures<TCtx>,
) -> Option<(&'a Cow<'static, str>, &'a Procedure<TCtx>)> {
    let after_prefix = raw_path.strip_prefix(prefix)?;
    let segment = after_prefix.strip_prefix('/')?;
    if segment.is_empty() || segment.contains('/') {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .ok()?;
    if decoded.contains('/') {
        return None;
    }
    procedures.get_key_value(decoded.as_ref())
}

/// Run `ORD-01` steps 1 to 5 on an HTTP request head without executing any application code
/// (`ORD-02`).
///
/// `prefix` must be normalized via [`normalize_prefix`].
pub fn evaluate_head<'a, TCtx>(
    prefix: &str,
    parts: &Parts,
    procedures: &'a Procedures<TCtx>,
    body_limit: usize,
) -> HeadDecision<'a, TCtx> {
    let is_head = parts.method == Method::HEAD;

    // ORD-01 step 1 / HTTP-01 / HTTP-02: exact single percent-decoded path segment lookup.
    let Some(procedure) = lookup_procedure(prefix, parts.uri.path(), procedures) else {
        return HeadDecision::Respond(not_found_response(is_head));
    };

    let kind = procedure.kind();

    // ORD-01 step 2 / HTTP-03 / HTTP-04 / HTTP-05: enforce permitted methods for the kind.
    let allowed = match kind {
        ProcedureKind::Query | ProcedureKind::Subscription => {
            matches!(parts.method, Method::GET | Method::POST)
        }
        ProcedureKind::Mutation => parts.method == Method::POST,
    };

    if !allowed {
        return HeadDecision::Respond(method_not_allowed_response(is_head, kind));
    }

    match parts.method {
        Method::GET => match extract_get_json(parts.uri.query()) {
            Ok(raw_json) => HeadDecision::Ready {
                procedure,
                raw_json,
            },
            Err(msg) => HeadDecision::Respond(bad_input_response(&msg)),
        },
        Method::POST => {
            // ORD-01 step 3 / IN-03: require Content-Type: application/json on POST.
            if !is_json_content_type(&parts.headers) {
                return HeadDecision::Respond(unsupported_media_type_response());
            }

            // ORD-01 step 4 / IN-05: reject Content-Length above limit without reading the body.
            if let Some(resp) = content_length_rejection(&parts.headers, body_limit) {
                return HeadDecision::Respond(resp);
            }

            HeadDecision::ReadBody {
                procedure,
                body: BodyReader::new(body_limit),
            }
        }
        _ => HeadDecision::Respond(method_not_allowed_response(is_head, kind)),
    }
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let mut saw_any = false;
    for val in headers.get_all(header::CONTENT_TYPE) {
        saw_any = true;
        let Ok(s) = val.to_str() else {
            return false;
        };
        // RFC 9110 permits optional whitespace around `;` (e.g. `application/json ; charset=utf-8`).
        let essence = s.split(';').next().unwrap_or("").trim();
        if !essence.eq_ignore_ascii_case("application/json") {
            return false;
        }
    }
    saw_any
}

/// ORD-01 step 4 / IN-05: reject a `Content-Length` that cannot be a permitted body size without
/// reading the body.
///
/// - A syntactically valid length above `limit`, or one that overflows `usize` (so it is larger
///   than any possible limit), becomes `413 PayloadTooLarge`.
/// - A value that is not a non-negative decimal integer becomes `400 BadInput` (`IN-06` permits
///   the HTTP layer to reject bad framing before routing).
fn content_length_rejection(headers: &HeaderMap, limit: usize) -> Option<Response<Vec<u8>>> {
    for val in headers.get_all(header::CONTENT_LENGTH) {
        let Ok(s) = val.to_str() else {
            return Some(bad_input_response("invalid Content-Length header"));
        };
        let s = s.trim();
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Some(bad_input_response("invalid Content-Length header"));
        }
        match s.parse::<usize>() {
            Ok(len) if len > limit => return Some(payload_too_large_response()),
            Ok(_) => {}
            // A decimal digit string too large for `usize` is certainly above the limit.
            Err(_) => return Some(payload_too_large_response()),
        }
    }
    None
}

fn decode_form_component_strict(raw: &[u8]) -> Result<String, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let (Some(&hi), Some(&lo)) = (raw.get(i + 1), raw.get(i + 2)) else {
                    return Err("incomplete percent-encoding in query parameter".to_string());
                };
                let Some(hi_v) = hex_val(hi) else {
                    return Err("invalid percent-encoding in query parameter".to_string());
                };
                let Some(lo_v) = hex_val(lo) else {
                    return Err("invalid percent-encoding in query parameter".to_string());
                };
                out.push((hi_v << 4) | lo_v);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|e| format!("invalid UTF-8 in input: {e}"))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn extract_get_json(query: Option<&str>) -> Result<Cow<'static, str>, String> {
    let Some(query) = query else {
        return Ok(Cow::Borrowed("null"));
    };

    let mut found: Option<String> = None;
    for pair in query.as_bytes().split(|&b| b == b'&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = match pair.iter().position(|&b| b == b'=') {
            Some(eq) => (&pair[..eq], &pair[eq + 1..]),
            None => (pair, &[][..]),
        };
        let Ok(key) = decode_form_component_strict(raw_k) else {
            continue;
        };
        if key == "input" {
            if found.is_some() {
                return Err("duplicate 'input' query parameter".to_string());
            }
            found = Some(decode_form_component_strict(raw_v)?);
        }
    }

    match found {
        None => Ok(Cow::Borrowed("null")),
        Some(s) if s.is_empty() => Ok(Cow::Borrowed("null")),
        Some(s) => {
            serde_json::from_str::<IgnoredAny>(&s).map_err(|e| e.to_string())?;
            Ok(Cow::Owned(s))
        }
    }
}
