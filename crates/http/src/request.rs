use std::{borrow::Cow, sync::Arc};

use http::{HeaderMap, Method, Response, header, request::Parts};
use rspc_procedure::{HeaderLookup, HeaderLookupResult, Procedure, ProcedureKind, Procedures};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;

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
        let bad = || bad_input_response("invalid POST envelope");
        let text = std::str::from_utf8(&self.buf).map_err(|_| bad())?;
        if !text.trim_start().starts_with('{') {
            return Err(bad());
        }
        let envelope: Envelope = serde_json::from_str(text).map_err(|_| bad())?;
        let mut limit_bytes = 0;
        let mut limit = |field: Option<&RawValue>, prefix: &str| -> Result<Option<u64>, _> {
            let Some(raw) = field else { return Ok(None) };
            if envelope.refresh.is_none() {
                return Err(bad());
            }
            limit_bytes += prefix.len() + raw.get().len();
            serde_json::from_str(raw.get()).map(Some).map_err(|_| bad())
        };
        let max_reads = limit(envelope.max_reads, r#","maxReads":"#)?
            .unwrap_or(u64::MAX)
            .min(MAX_REFRESH_CANDIDATES as u64) as usize;
        let timeout_ms = limit(envelope.timeout_ms, r#","timeoutMs":"#)?;
        let mut candidates = Vec::new();
        let extra = if let Some(raw) = envelope.refresh {
            if !self.mutation || !raw.get().starts_with('[') {
                return Err(bad());
            }
            let bytes = raw.get().len() + r#","refresh":"#.len() + limit_bytes;
            if bytes > MAX_REFRESH_BYTES {
                return Err(payload_too_large_response());
            }
            if self.single_flight && max_reads > 0 && timeout_ms != Some(0) {
                let items: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| bad())?;
                candidates = items
                    .into_iter()
                    .take(MAX_REFRESH_CANDIDATES)
                    .enumerate()
                    .filter_map(|(index, item)| Candidate::parse(index, item.get()))
                    .collect();
            }
            bytes
        } else {
            0
        };
        if text.len().saturating_sub(extra) > self.base_limit {
            return Err(payload_too_large_response());
        }
        Ok(Post {
            input: envelope.input.get().to_owned(),
            candidates,
            max_reads,
            timeout_ms,
        })
    }
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

const MAX_REFRESH_BYTES: usize = 8192;

/// Maximum number of candidate positions inspected in one mutation (SFM-01).
pub const MAX_REFRESH_CANDIDATES: usize = 32;

#[derive(Debug)]
pub struct Post {
    pub input: String,
    pub candidates: Vec<Candidate>,
    /// Client budget for matching reads, bounded by the protocol's offer ceiling.
    pub max_reads: usize,
    /// Optional client deadline for all follow-up work after the write.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub index: usize,
    pub path: Vec<String>,
    pub input: String,
    value: serde_json::Value,
    /// Optional cached ETag for ordinary single-page SFM (`unchanged: true` shortcut).
    pub etag: Option<String>,
    /// Optional forwarded read tags (for dynamic/repo-tracked queries).
    pub tags: Vec<String>,
    /// Optional loaded page count for server-side cursor-chained infinite SFM.
    pub pages: Option<usize>,
    /// Optional per-page ETags for infinite SFM (`etags[i]` corresponds to page `i`).
    pub etags: Vec<Option<String>>,
    /// A result offer: member names leading to one scalar in the mutation's `data`. Its `input`
    /// stays empty until [`resolve_result_offers`] fills it from the confirmed result.
    pub from: Option<Vec<String>>,
}

impl Candidate {
    fn parse(index: usize, text: &str) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Descriptor<'a> {
            path: Vec<String>,
            #[serde(default, borrow, deserialize_with = "present")]
            input: Option<&'a RawValue>,
            #[serde(default)]
            from: Option<Vec<String>>,
            #[serde(default)]
            etag: Option<String>,
            #[serde(default)]
            tags: Vec<String>,
            #[serde(default)]
            pages: Option<usize>,
            #[serde(default)]
            etags: Vec<Option<String>>,
        }
        if !text.starts_with('{') {
            return None;
        }
        let Descriptor {
            path,
            input,
            from,
            etag,
            tags,
            pages,
            etags,
        } = serde_json::from_str(text).ok()?;
        if path.is_empty() || path.iter().any(String::is_empty) {
            return None;
        }
        if pages == Some(0) {
            return None;
        }
        // A result offer names its source and nothing else.
        if let Some(names) = &from
            && (input.is_some()
                || etag.is_some()
                || pages.is_some()
                || !tags.is_empty()
                || !etags.is_empty()
                || names.len() > 4
                || names.iter().any(String::is_empty))
        {
            return None;
        }
        let (input, value) = match (input, &from) {
            (Some(raw), _) => {
                let input = raw.get().to_owned();
                let value = serde_json::from_str(&input).ok()?;
                if !unambiguous(&input, &value) {
                    return None;
                }
                (input, value)
            }
            (None, Some(_)) => Default::default(),
            (None, None) => return None,
        };
        Some(Self {
            index,
            path,
            input,
            value,
            etag: etag.filter(|s| !s.is_empty()),
            tags: tags.into_iter().filter(|s| !s.is_empty()).collect(),
            pages,
            etags,
            from,
        })
    }
}

/// Resolve every result offer against the confirmed mutation response, in place. An offer whose
/// source is missing or is not one bounded scalar is dropped; `None` drops them all.
///
/// The scalar is a JSON string of at most 256 bytes (at most 258 raw JSON bytes including quotes)
/// or a canonical integer with `|n| < 2^53`. It becomes the target's whole input, byte for byte.
pub fn resolve_result_offers(candidates: &mut Vec<Candidate>, ok_body: Option<&[u8]>) {
    use serde::Deserializer;
    use std::collections::HashMap;

    #[derive(Deserialize)]
    struct Ok<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        data: &'a RawValue,
    }
    struct Members<'a>(&'a [&'a str]);
    impl<'de> serde::de::Visitor<'de> for Members<'_> {
        type Value = Vec<Option<&'de RawValue>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut found = vec![None; self.0.len()];
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if let Some(pos) = self.0.iter().position(|&want| want == key.as_ref()) {
                    found[pos] = Some(map.next_value()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }
    fn bounded_scalar(raw: &str) -> Option<String> {
        let ok = if raw.starts_with('"') {
            raw.len() <= 258 && serde_json::from_str::<String>(raw).is_ok()
        } else {
            raw.parse::<i64>()
                .is_ok_and(|n| n.unsigned_abs() < 1 << 53 && n.to_string() == raw)
        };
        ok.then(|| raw.to_owned())
    }
    if candidates.iter().all(|c| c.from.is_none()) {
        return;
    }
    let data = ok_body
        .and_then(|body| serde_json::from_slice::<Ok>(body).ok())
        .filter(|ok| ok.kind == "ok")
        .map(|ok| ok.data.get());

    // Resolve level-by-level, sharing each JSON object scan across all offers at the same node.
    let mut current: Vec<Option<&str>> = candidates
        .iter()
        .map(|c| c.from.as_ref().and(data))
        .collect();
    type ParentGroup<'r, 'k> = (&'r str, Vec<(usize, &'k str)>);
    for depth in 0..4 {
        let mut by_parent: HashMap<usize, ParentGroup<'_, '_>> = HashMap::new();
        for (idx, c) in candidates.iter().enumerate() {
            let Some(raw) = current[idx] else { continue };
            let Some(name) = c.from.as_ref().and_then(|f| f.get(depth)) else {
                continue;
            };
            by_parent
                .entry(raw.as_ptr() as usize)
                .or_insert_with(|| (raw, Vec::new()))
                .1
                .push((idx, name.as_str()));
        }
        if by_parent.is_empty() {
            break;
        }
        for (raw, group) in by_parent.into_values() {
            let mut keys: Vec<&str> = Vec::with_capacity(group.len());
            for &(_, name) in &group {
                if !keys.contains(&name) {
                    keys.push(name);
                }
            }
            let values = serde_json::Deserializer::from_str(raw)
                .deserialize_map(Members(&keys))
                .ok();
            for (idx, name) in group {
                current[idx] = values
                    .as_ref()
                    .and_then(|vals| keys.iter().position(|&k| k == name).and_then(|p| vals[p]))
                    .map(RawValue::get);
            }
        }
    }

    let mut idx = 0;
    candidates.retain_mut(|c| {
        let cur = current[idx];
        idx += 1;
        if c.from.is_none() {
            return true;
        }
        let Some(input) = cur.and_then(bounded_scalar) else {
            return false;
        };
        c.value = serde_json::from_str(&input).unwrap_or_default();
        c.input = input;
        true
    });
}

// The JSON is already valid. A Value can silently collapse duplicate names
// or round a number. Check the original tokens before trusting it for matching.
fn unambiguous(raw: &str, value: &serde_json::Value) -> bool {
    use serde_json::Value;

    fn members(value: &Value) -> usize {
        match value {
            Value::Object(map) => map.len() + map.values().map(members).sum::<usize>(),
            Value::Array(items) => items.iter().map(members).sum(),
            _ => 0,
        }
    }

    let mut count = 0;
    let mut bytes = raw.bytes().enumerate().peekable();
    while let Some((start, byte)) = bytes.next() {
        match byte {
            b'"' => {
                while let Some((_, c)) = bytes.next() {
                    match c {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b':' => count += 1,
            b'-' | b'0'..=b'9' => {
                while bytes
                    .next_if(|(_, c)| matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
                    .is_some()
                {}
                let end = bytes.peek().map_or(raw.len(), |(i, _)| *i);
                let token = &raw[start..end];
                let Ok(n) = token.parse::<serde_json::Number>() else {
                    return false;
                };
                if n.to_string() != token
                    || n.as_f64()
                        .is_some_and(|v| v.abs() >= 9_007_199_254_740_992.0)
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    count == members(value)
}

/// Exhaustive policy decision for an SFM candidate against freshness events.
///
/// `Evict` is structurally evaluated before `Refresh`, making tag-over-evict bypasses impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateAction {
    Evict,
    Refresh,
    Ignore,
}

/// Classify a single SFM candidate against freshness [`rspc_procedure::freshness::ChangeEvent`]
/// tags and evictions.
pub fn classify_candidate<TCtx>(
    c: &Candidate,
    change: Option<&rspc_procedure::freshness::ChangeEvent>,
    procedures: &Procedures<TCtx>,
) -> CandidateAction {
    let Some(change) = change else {
        return CandidateAction::Ignore;
    };
    let target = procedures.get(c.path.join(".").as_str());
    // Eviction ALWAYS dominates freshness write tags.
    if !change.evict.is_empty() {
        if rspc_procedure::freshness::tags_hit(&c.tags, &change.evict) {
            return CandidateAction::Evict;
        }
        if let Some(target) = target
            && (target.canonical_path().is_empty() || target.canonical_path() == c.path.as_slice())
            && rspc_procedure::freshness::tags_hit(
                target.freshness().static_reads.as_ref(),
                &change.evict,
            )
        {
            return CandidateAction::Evict;
        }
    }
    if change.tags.is_empty() {
        return CandidateAction::Ignore;
    }
    let Some(target) = target else {
        return CandidateAction::Ignore;
    };
    // Verify canonical segmented path equality so literal dots cannot collide.
    if !target.canonical_path().is_empty() && target.canonical_path() != c.path.as_slice() {
        return CandidateAction::Ignore;
    }
    let static_reads = target.freshness().static_reads.as_ref();
    let tag_match = rspc_procedure::freshness::tags_hit(static_reads, &change.tags)
        || rspc_procedure::freshness::tags_hit(&c.tags, &change.tags);
    if tag_match {
        CandidateAction::Refresh
    } else {
        CandidateAction::Ignore
    }
}

/// Match SFM candidates against freshness [`rspc_procedure::freshness::ChangeEvent`] tags
/// (against target static reads and candidate forwarded tags).
///
/// Evicted tags (`change.evict`) never trigger inline SFM refresh — clients remove evicted entries.
#[deny(clippy::wildcard_enum_match_arm)]
pub fn matching_candidates<'a, TCtx>(
    candidates: &'a [Candidate],
    change: Option<&'a rspc_procedure::freshness::ChangeEvent>,
    procedures: &'a Procedures<TCtx>,
) -> impl Iterator<Item = &'a Candidate> {
    let mut accepted: Vec<&'a Candidate> = Vec::new();
    candidates.iter().filter(move |c| {
        // A resolved result offer is explicit: it needs no tag match.
        let should_run = c.from.is_some()
            || matches!(
                classify_candidate(c, change, procedures),
                CandidateAction::Refresh
            );
        if !should_run {
            return false;
        }
        let duplicate = accepted
            .iter()
            .any(|prev| prev.path == c.path && prev.value == c.value && prev.pages == c.pages);
        if duplicate {
            return false;
        }
        accepted.push(c);
        true
    })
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
    rspc_procedure::parse_last_event_id(&HeaderMapLookup(headers), resumable)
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
