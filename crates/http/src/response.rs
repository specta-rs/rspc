use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use rspc_procedure::{
    ContextHeaderFailure, DynOutput, ProcedureError, ProcedureKind, RegisteredContextHeader,
};
pub use rspc_protocol::{format_panic, format_procedure_error};
use rspc_protocol::{Encoder, Frame, Outcome};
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
    json_response(false, status, None, frame.json)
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
        let existing = headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let mut vary_names: Vec<&str> = Vec::new();
        for name in existing.chain(contexts.iter().map(|ctx| ctx.spec.header)) {
            if !vary_names.iter().any(|v| v.eq_ignore_ascii_case(name)) {
                vary_names.push(name);
            }
        }
        if let Ok(val) = HeaderValue::from_str(&vary_names.join(", ")) {
            headers.insert(header::VARY, val);
        }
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
        /// The exact hints serialized into a confirmed success, empty on all failures.
        invalidations: Vec<rspc_procedure::Invalidation>,
        /// Populated for `500 Internal` responses so the driver can log the cause (`ENV-06`).
        log_error: Option<String>,
    },
}

/// HTTP projection of the shared unary state machine.
#[derive(Debug)]
pub struct UnaryCollector {
    encoder: Encoder,
    limit: Option<usize>,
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
            encoder: Encoder::unary(limit, None),
            limit,
        }
    }
    pub fn with_invalidations(mut self, hints: Option<rspc_procedure::Invalidations>) -> Self {
        self.encoder = Encoder::unary(self.limit, hints);
        self
    }
    pub fn on_next(&mut self, item: Option<Result<DynOutput, ProcedureError>>) -> UnaryStep {
        match self.encoder.on_next(item) {
            None => UnaryStep::PollEnd,
            Some(mut frame) => UnaryStep::Respond {
                invalidations: std::mem::take(&mut frame.invalidations),
                log_error: frame.log_error.take(),
                response: frame_response(frame),
            },
        }
    }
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

    /// Append a complete successful query to a confirmed mutation. Never reserialize
    /// the base or partially extend it when a result cannot fit.
    pub fn append(
        &mut self,
        base: &mut Response<Vec<u8>>,
        read: &Response<Vec<u8>>,
        index: usize,
    ) -> bool {
        self.append_slot(base, read, index, None)
    }

    /// A derived slot also carries its actual query input, charged to the same budget.
    pub fn append_candidate(
        &mut self,
        base: &mut Response<Vec<u8>>,
        read: &Response<Vec<u8>>,
        candidate: &crate::Candidate,
    ) -> bool {
        self.append_slot(
            base,
            read,
            candidate.index,
            candidate.derived.then_some(&candidate.input),
        )
    }

    fn append_slot(
        &mut self,
        base: &mut Response<Vec<u8>>,
        read: &Response<Vec<u8>>,
        index: usize,
        input: Option<&str>,
    ) -> bool {
        if base.status() != StatusCode::OK {
            return false;
        }
        let Some(data) = success_data(read) else {
            return false;
        };
        let first = self.first;
        if !base.body().ends_with(if first { b"}" } else { b"]}" }) {
            return false;
        }
        let prefix = if first { r#","refreshed":["# } else { "," };
        let input = input
            .map(|v| format!(r#","input":{v}"#))
            .unwrap_or_default();
        let entry = format!(r#"{prefix}{{"index":{index}{input},"data":"#);
        let extra = entry.len() + data.len() + 1 + usize::from(first);
        if extra > self.remaining {
            return false;
        }
        self.first = false;
        self.remaining -= extra;
        let bytes = base.body_mut();
        bytes.truncate(bytes.len() - if first { 1 } else { 2 });
        bytes.extend_from_slice(entry.as_bytes());
        bytes.extend_from_slice(data.as_bytes());
        bytes.extend_from_slice(b"}]}");
        let len = bytes.len();
        base.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        base.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(JSON_PRIVATE_CACHE_CONTROL),
        );
        true
    }
}

pub(crate) fn success_data(read: &Response<Vec<u8>>) -> Option<&str> {
    #[derive(serde::Deserialize)]
    struct Success<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        data: &'a serde_json::value::RawValue,
    }
    if read.status() != StatusCode::OK {
        return None;
    }
    let Ok(result) = serde_json::from_slice::<Success>(read.body()) else {
        return None;
    };
    if result.kind != "ok" {
        return None;
    }
    Some(result.data.get())
}
