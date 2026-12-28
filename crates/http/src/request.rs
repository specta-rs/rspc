use std::{borrow::Cow, sync::Arc};

use http::{HeaderMap, Method, Response, header, request::Parts};
use rspc_procedure::{Procedure, ProcedureKind, Procedures};
use rspc_protocol::refresh::{
    Candidate, MAX_REFRESH_BYTES, MAX_REFRESH_CANDIDATES, Offers, OffersError,
};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;

use crate::{
    context::{HeaderLookupResult, HeaderMapLookup},
    response::{
        bad_input_response, method_not_allowed_response, not_found_response,
        payload_too_large_response, unsupported_media_type_response,
    },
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
    base_limit: usize,
    mutation: bool,
    single_flight: bool,
    buf: Vec<u8>,
}

impl BodyReader {
    /// Create a new bounded body accumulator with maximum capacity `limit` bytes (`IN-05`).
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            base_limit: limit,
            mutation: false,
            single_flight: false,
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

    /// Decode the POST envelope without normalizing the procedure's input.
    pub fn finish(self) -> Result<Post, Response<Vec<u8>>> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope<'a> {
            #[serde(borrow)]
            input: &'a RawValue,
            #[serde(default, borrow, deserialize_with = "present")]
            refresh: Option<&'a RawValue>,
            #[serde(default, borrow, rename = "maxReads", deserialize_with = "present")]
            max_reads: Option<&'a RawValue>,
            #[serde(default, borrow, rename = "timeoutMs", deserialize_with = "present")]
            timeout_ms: Option<&'a RawValue>,
        }
        fn present<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> Result<Option<&'de RawValue>, D::Error> {
            <&RawValue>::deserialize(d).map(Some)
        }
        let bad = || bad_input_response("invalid POST envelope");
        let text = std::str::from_utf8(&self.buf).map_err(|_| bad())?;
        if !text.trim_start().starts_with('{') {
            return Err(bad());
        }
        let envelope: Envelope = serde_json::from_str(text).map_err(|_| bad())?;
        let parsed = Offers::parse_parts(
            envelope.refresh,
            envelope.max_reads,
            envelope.timeout_ms,
            self.mutation,
            self.single_flight,
        )
        .map_err(|err| match err {
            OffersError::TooLarge => payload_too_large_response(),
            OffersError::Invalid(_) => bad(),
        })?;
        let (offers, extra) = match parsed {
            Some((offers, extra)) => (offers, extra),
            None => (
                Offers {
                    candidates: Vec::new(),
                    max_reads: MAX_REFRESH_CANDIDATES,
                    timeout_ms: None,
                },
                0,
            ),
        };
        if text.len().saturating_sub(extra) > self.base_limit {
            return Err(payload_too_large_response());
        }
        Ok(Post {
            input: envelope.input.get().to_owned(),
            candidates: offers.candidates,
            max_reads: offers.max_reads,
            timeout_ms: offers.timeout_ms,
        })
    }
}

#[derive(Debug)]
pub struct Post {
    pub input: String,
    pub candidates: Vec<Candidate>,
    /// Client budget for matching reads, bounded by the protocol's offer ceiling.
    pub max_reads: usize,
    /// Optional client deadline for all follow-up work after the write.
    pub timeout_ms: Option<u64>,
}

/// Extract and strictly validate the incoming `Last-Event-ID` header (`PROTOCOL.md` ORD-01 step 5a,
/// RESUME-03).
///
/// Rejects duplicate, empty, invalid, oversized, or misplaced headers with `400 BadInput` using a
/// fixed diagnostic that never echoes the header value.
pub fn extract_last_event_id(
    headers: &HeaderMap,
    resumable: bool,
) -> Result<Option<Arc<str>>, Response<Vec<u8>>> {
    let raw = match HeaderMapLookup(headers).get("last-event-id") {
        HeaderLookupResult::Missing => Ok(None),
        HeaderLookupResult::Single(raw) => Ok(Some(raw)),
        HeaderLookupResult::Duplicate => Err("duplicate Last-Event-ID header"),
        HeaderLookupResult::InvalidBytes => Err("invalid Last-Event-ID header"),
    };
    raw.and_then(|raw| rspc_procedure::validate_last_event_id(raw, resumable))
        .map_err(bad_input_response)
}

/// Dedicated RPC ETag validator request header (`PROTOCOL.md` FRESH-02).
///
/// Preferred over `If-None-Match` so conditional RPC queries returning `200 OK { unchanged: true }`
/// on GET or POST never conflict with RFC 9110 §13.1.2 HTTP precondition semantics (`304`/`412`).
pub const RSPC_ETAG_HEADER: &str = "x-rspc-etag";

fn parse_etag_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return None;
    }
    let stripped = trimmed.strip_prefix("W/").unwrap_or(trimmed).trim();
    let unquoted = stripped
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(stripped);
    (!unquoted.is_empty()).then(|| unquoted.to_owned())
}

/// Extract the RPC query validator ETag from `X-Rspc-Etag` (GET or POST, `PROTOCOL.md` FRESH-02).
///
/// Intentionally does NOT treat `If-None-Match` as an RPC `200 { unchanged: true }` trigger so
/// `If-None-Match` stays strictly compliant with RFC 9110 §13.1.2 (`304 Not Modified`) semantics.
pub fn extract_validator_etag(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(RSPC_ETAG_HEADER)?.to_str().ok()?;
    parse_etag_token(raw)
}

/// Extract the combined `If-None-Match` precondition value per RFC 9110 §5.3.
///
/// Multiple `If-None-Match` header fields are joined with `", "`. Returns `None` when absent,
/// empty, or containing non-ASCII/invalid header bytes.
pub fn extract_if_none_match(headers: &HeaderMap) -> Option<String> {
    let mut combined = String::new();
    for val in headers.get_all(header::IF_NONE_MATCH) {
        let s = val.to_str().ok()?.trim();
        if s.is_empty() {
            continue;
        }
        if !combined.is_empty() {
            combined.push_str(", ");
        }
        combined.push_str(s);
    }
    (!combined.is_empty()).then_some(combined)
}

/// Parse a non-empty percent-decoded query string parameter by exact key (`+` decoded as space).
pub fn parse_query_param(query: Option<&str>, name: &str) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, raw) = pair.split_once('=').unwrap_or((pair, ""));
        if k != name {
            return None;
        }
        let plus_as_space = raw.replace('+', " ");
        let decoded = percent_encoding::percent_decode_str(&plus_as_space)
            .decode_utf8_lossy()
            .into_owned();
        (!decoded.is_empty()).then_some(decoded)
    })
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

/// Build the single encoded path segment accepted by [`lookup_procedure`] for a router key.
pub fn procedure_path(prefix: &str, key: &str) -> String {
    const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    format!(
        "{}/{}",
        normalize_prefix(prefix),
        percent_encoding::utf8_percent_encode(key, SEGMENT)
    )
}

/// Methods accepted by [`evaluate_head`] for this kind (HTTP-03).
pub fn allowed_methods(kind: ProcedureKind) -> &'static [Method] {
    const READ: &[Method] = &[Method::GET, Method::POST];
    const WRITE: &[Method] = &[Method::POST];
    match kind {
        ProcedureKind::Query | ProcedureKind::Subscription => READ,
        ProcedureKind::Mutation => WRITE,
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

    evaluate_matched_head(parts, procedure, body_limit)
}

/// Evaluate steps 2 to 5 after a transport has resolved the registered key for telemetry.
pub fn evaluate_matched_head<'a, TCtx>(
    parts: &Parts,
    procedure: &'a Procedure<TCtx>,
    body_limit: usize,
) -> HeadDecision<'a, TCtx> {
    let is_head = parts.method == Method::HEAD;
    let kind = procedure.kind();

    // ORD-01 step 2 / HTTP-03 / HTTP-04 / HTTP-05: enforce permitted methods for the kind.
    if !allowed_methods(kind).contains(&parts.method) {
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
            let mutation = kind == ProcedureKind::Mutation;
            let single_flight = mutation && procedure.policy().single_flight == Some(true);
            // Older bindings may still offer reads after the server opts out.
            // Charge the base envelope independently when decoding it.
            let limit = if mutation {
                body_limit.saturating_add(MAX_REFRESH_BYTES)
            } else {
                body_limit
            };
            if let Some(resp) = content_length_rejection(&parts.headers, limit) {
                return HeadDecision::Respond(resp);
            }

            HeadDecision::ReadBody {
                procedure,
                body: BodyReader {
                    mutation,
                    single_flight,
                    base_limit: body_limit,
                    ..BodyReader::new(limit)
                },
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
