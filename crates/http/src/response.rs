use http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header};
use rspc_procedure::{
    ContextHeaderFailure, DynOutput, ProcedureError, ProcedureKind, RegisteredContextHeader,
};
use rspc_protocol::{Encoder, Frame, Outcome};
pub use rspc_protocol::{format_panic, format_procedure_error};
use serde::Serialize;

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

#[derive(Serialize)]
struct FailureEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    code: &'static str,
    message: &'a str,
}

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
    let etag = frame.fresh.as_ref().map(|f| f.etag.clone());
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
    if let Some(tag) = etag
        && let Ok(val) = HeaderValue::from_str(&format!("\"{tag}\""))
    {
        resp.headers_mut().insert(header::ETAG, val);
    }
    resp
}

/// Build a `ContextHeader` failure response (`PROTOCOL.md` CTX-03, CTX-04, ENV-04, ENV-06).
///
/// Parser errors with status `>= 500` and caught panics become constant `500 Internal` responses
/// with details returned in `log_error` only.
pub fn context_header_error_response(
    failure: ContextHeaderFailure,
) -> (Response<Vec<u8>>, Option<String>) {
    match failure {
        ContextHeaderFailure::Rejected(err) => {
            let raw_status = err.status();
            if raw_status >= 500 {
                return (
                    internal_error_response(),
                    Some(format!(
                        "context header parser returned {raw_status}: {}",
                        err.message()
                    )),
                );
            }
            let status = if (400..=499).contains(&raw_status) {
                StatusCode::from_u16(raw_status).unwrap_or(StatusCode::BAD_REQUEST)
            } else {
                StatusCode::BAD_REQUEST
            };
            let bytes = serde_json::to_vec(&FailureEnvelope {
                kind: "failure",
                code: "ContextHeader",
                message: err.message(),
            })
            .unwrap_or_else(|_| {
                r#"{"type":"failure","code":"ContextHeader","message":"invalid context header"}"#
                    .as_bytes()
                    .to_vec()
            });
            (json_response(false, status, None, bytes), None)
        }
        ContextHeaderFailure::Panicked(payload) => (
            internal_error_response(),
            Some(format!(
                "context header parser panicked: {}",
                format_panic(payload.as_ref())
            )),
        ),
    }
}

/// Merge `names` into `Vary`, keeping existing entries and skipping case-insensitive duplicates.
pub(crate) fn append_vary<'a>(headers: &mut HeaderMap, names: impl IntoIterator<Item = &'a str>) {
    let existing = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let mut vary_names: Vec<String> = Vec::new();
    for name in existing.chain(names.into_iter().map(str::to_owned)) {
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

/// Apply `Cache-Control: private, no-store` (and `Vary` on `GET`) to non-SSE responses of
/// procedures that declare context header (`PROTOCOL.md` CTX-05).
pub fn apply_context_headers(
    headers: &mut HeaderMap,
    method: &Method,
    contexts: &[RegisteredContextHeader],
) {
    if contexts.is_empty() {
        return;
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
    );
    if method == Method::GET {
        append_vary(headers, contexts.iter().map(|ctx| ctx.spec.header));
    }
}

/// Apply `Cache-Control: private, no-store` (and `Vary: Last-Event-ID` on `GET`) to non-SSE
/// responses of resumable subscription procedures (`PROTOCOL.md` RESUME-03).
pub fn apply_resumable_headers(headers: &mut HeaderMap, method: &Method) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
    );
    if method == Method::GET {
        append_vary(headers, ["Last-Event-ID"]);
    }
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

/// One page outcome inside a cursor-chained infinite SFM refresh entry.
#[derive(Debug, Clone)]
pub enum InfinitePageRefresh {
    Changed { data_json: String, etag: String },
    Unchanged { etag: String },
}

/// Default aggregate optional output cap, including framing, independent of LIM-02.
pub const DEFAULT_REFRESH_OUTPUT_LIMIT: usize = 256 * 1024;

pub struct RefreshBudget {
    remaining: usize,
    first: bool,
}

impl RefreshBudget {
    pub fn new(base_bytes: usize, limit: Option<usize>, refresh_limit: usize) -> Self {
        Self {
            remaining: limit
                .unwrap_or(usize::MAX)
                .saturating_sub(base_bytes)
                .min(refresh_limit),
            first: true,
        }
    }

    pub fn remaining(&self) -> usize {
        self.remaining
    }

    fn commit_entry(&mut self, base: &mut Response<Vec<u8>>, payload: &[u8]) -> bool {
        if base.status() != StatusCode::OK {
            return false;
        }
        let first = self.first;
        if !base.body().ends_with(if first { b"}" } else { b"]}" }) {
            return false;
        }
        let prefix = if first {
            br#","refreshed":["#.as_slice()
        } else {
            b",".as_slice()
        };
        let extra = prefix.len() + payload.len() + usize::from(first);
        if extra > self.remaining {
            return false;
        }
        self.first = false;
        self.remaining -= extra;
        let bytes = base.body_mut();
        bytes.truncate(bytes.len() - if first { 1 } else { 2 });
        bytes.extend_from_slice(prefix);
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(b"]}");
        let len = bytes.len();
        base.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        base.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
        );
        true
    }

    /// Append a complete successful query (changed or `unchanged: true`, with optional `fresh`)
    /// to a confirmed mutation. Never reserializes the base or partially extends it when full.
    ///
    /// `echo` is the exact JSON input a result offer was resolved to. The client keys the slot
    /// by it, so such a slot always carries `data`.
    pub fn append(
        &mut self,
        base: &mut Response<Vec<u8>>,
        read: &Response<Vec<u8>>,
        index: usize,
        echo: Option<&str>,
    ) -> bool {
        fn raw_present<'de, D>(
            deserializer: D,
        ) -> Result<Option<&'de serde_json::value::RawValue>, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            serde::Deserialize::deserialize(deserializer).map(Some)
        }
        #[derive(serde::Deserialize)]
        struct Success<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
            #[serde(default, borrow, deserialize_with = "raw_present")]
            data: Option<&'a serde_json::value::RawValue>,
            #[serde(default)]
            unchanged: bool,
            #[serde(default, borrow)]
            fresh: Option<&'a serde_json::value::RawValue>,
        }
        if read.status() != StatusCode::OK || base.status() != StatusCode::OK {
            return false;
        }
        let Ok(result) = serde_json::from_slice::<Success>(read.body()) else {
            return false;
        };
        if result.kind != "ok" {
            return false;
        }
        let mut entry = Vec::with_capacity(64 + result.data.map_or(0, |d| d.get().len()));
        entry.extend_from_slice(format!(r#"{{"index":{index}"#).as_bytes());
        if let Some(input) = echo {
            if result.unchanged {
                return false;
            }
            entry.extend_from_slice(br#","input":"#);
            entry.extend_from_slice(input.as_bytes());
        }
        if result.unchanged {
            entry.extend_from_slice(br#","unchanged":true"#);
        } else if let Some(data) = result.data {
            entry.extend_from_slice(br#","data":"#);
            entry.extend_from_slice(data.get().as_bytes());
        } else {
            return false;
        }
        if let Some(fresh) = result.fresh {
            entry.extend_from_slice(br#","fresh":"#);
            entry.extend_from_slice(fresh.get().as_bytes());
        }
        entry.push(b'}');
        self.commit_entry(base, &entry)
    }

    /// Append a cursor-chained infinite-query SFM refresh slot with per-page data/unchanged entries.
    pub fn append_infinite(
        &mut self,
        base: &mut Response<Vec<u8>>,
        index: usize,
        pages: &[InfinitePageRefresh],
        fresh: Option<&rspc_procedure::freshness::QueryFreshness>,
    ) -> bool {
        let mut entry = Vec::with_capacity(128);
        entry.extend_from_slice(format!(r#"{{"index":{index},"pages":["#).as_bytes());
        for (i, page) in pages.iter().enumerate() {
            if i > 0 {
                entry.push(b',');
            }
            match page {
                InfinitePageRefresh::Unchanged { etag } => {
                    let Ok(etag_json) = serde_json::to_string(etag) else {
                        return false;
                    };
                    entry.extend_from_slice(br#"{"unchanged":true,"etag":"#);
                    entry.extend_from_slice(etag_json.as_bytes());
                    entry.push(b'}');
                }
                InfinitePageRefresh::Changed { data_json, etag } => {
                    let Ok(etag_json) = serde_json::to_string(etag) else {
                        return false;
                    };
                    entry.extend_from_slice(br#"{"data":"#);
                    entry.extend_from_slice(data_json.as_bytes());
                    entry.extend_from_slice(br#","etag":"#);
                    entry.extend_from_slice(etag_json.as_bytes());
                    entry.push(b'}');
                }
            }
        }
        entry.push(b']');
        if let Some(fresh) = fresh {
            let Ok(fresh_json) = serde_json::to_string(fresh) else {
                return false;
            };
            entry.extend_from_slice(br#","fresh":"#);
            entry.extend_from_slice(fresh_json.as_bytes());
        }
        entry.push(b'}');
        self.commit_entry(base, &entry)
    }
}
