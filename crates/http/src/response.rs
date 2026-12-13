use std::{
    io::Write,
    panic::{catch_unwind, AssertUnwindSafe},
};

use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use rspc_procedure::{
    ContextHeaderFailure, DynOutput, ProcedureError, ProcedureKind, RegisteredContextHeader,
};
use serde::Serialize;

/// `Content-Type` header for unary JSON responses (`RES-01`).
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// `Cache-Control` header for unary JSON responses (`RES-01`).
pub const JSON_CACHE_CONTROL: &str = "no-store";

/// `Cache-Control` header for non-SSE responses of procedures declaring context header (`CTX-05`).
pub const JSON_PRIVATE_CACHE_CONTROL: &str = "private, no-store";

pub(crate) const INTERNAL_FAILURE_JSON: &str =
    r#"{"type":"failure","code":"Internal","message":"internal server error"}"#;
const TIMEOUT_FAILURE_JSON: &str =
    r#"{"type":"failure","code":"Timeout","message":"procedure timed out"}"#;
pub(crate) const UNAVAILABLE_FAILURE_JSON: &str =
    r#"{"type":"failure","code":"Unavailable","message":"service unavailable"}"#;
const NOT_FOUND_JSON: &str =
    r#"{"type":"failure","code":"NotFound","message":"procedure not found"}"#;
const METHOD_NOT_ALLOWED_JSON: &str =
    r#"{"type":"failure","code":"MethodNotAllowed","message":"method not allowed"}"#;
const UNSUPPORTED_MEDIA_TYPE_JSON: &str = r#"{"type":"failure","code":"UnsupportedMediaType","message":"content-type must be application/json"}"#;
const PAYLOAD_TOO_LARGE_JSON: &str =
    r#"{"type":"failure","code":"PayloadTooLarge","message":"request body too large"}"#;

#[derive(Serialize)]
pub(crate) struct OkEnvelope<T: Serialize> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) data: T,
}

#[derive(Serialize)]
pub(crate) struct ErrorEnvelope<E: Serialize> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) error: E,
}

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
    bytes: Vec<u8>,
) -> Response<Vec<u8>> {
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
    json_response(
        is_head,
        StatusCode::NOT_FOUND,
        None,
        NOT_FOUND_JSON.as_bytes().to_vec(),
    )
}

/// Build a `405 MethodNotAllowed` JSON response with `Allow` header (`HTTP-03`, `HTTP-04`, `HTTP-05`).
pub fn method_not_allowed_response(is_head: bool, kind: ProcedureKind) -> Response<Vec<u8>> {
    let allow = match kind {
        ProcedureKind::Query | ProcedureKind::Subscription => "GET, POST",
        ProcedureKind::Mutation => "POST",
    };
    json_response(
        is_head,
        StatusCode::METHOD_NOT_ALLOWED,
        Some(allow),
        METHOD_NOT_ALLOWED_JSON.as_bytes().to_vec(),
    )
}

/// Build a `415 UnsupportedMediaType` JSON response (`IN-03`).
pub fn unsupported_media_type_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        None,
        UNSUPPORTED_MEDIA_TYPE_JSON.as_bytes().to_vec(),
    )
}

/// Build a `413 PayloadTooLarge` JSON response (`IN-05`).
pub fn payload_too_large_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::PAYLOAD_TOO_LARGE,
        None,
        PAYLOAD_TOO_LARGE_JSON.as_bytes().to_vec(),
    )
}

/// Build a `400 BadInput` JSON response (`IN-02`, `IN-06`, `IN-07`).
pub fn bad_input_response(message: &str) -> Response<Vec<u8>> {
    let bytes = serde_json::to_vec(&FailureEnvelope {
        kind: "failure",
        code: "BadInput",
        message,
    })
    .unwrap_or_else(|_| {
        r#"{"type":"failure","code":"BadInput","message":"invalid input"}"#
            .as_bytes()
            .to_vec()
    });
    json_response(false, StatusCode::BAD_REQUEST, None, bytes)
}

/// Build a constant `500 Internal` JSON response that leaks no internal details (`ENV-06`).
pub fn internal_error_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
        INTERNAL_FAILURE_JSON.as_bytes().to_vec(),
    )
}

/// Build a constant `504 Timeout` JSON response (`ENV-04`, `LIM-01`).
pub fn timeout_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::GATEWAY_TIMEOUT,
        None,
        TIMEOUT_FAILURE_JSON.as_bytes().to_vec(),
    )
}

/// Build a constant `503 Unavailable` JSON response (`ENV-04`, `LIM-03`, `LIM-04`).
pub fn unavailable_response() -> Response<Vec<u8>> {
    json_response(
        false,
        StatusCode::SERVICE_UNAVAILABLE,
        None,
        UNAVAILABLE_FAILURE_JSON.as_bytes().to_vec(),
    )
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

/// Serialize a middleware error into a `middleware_error` envelope (`PROTOCOL.md` ENV-01).
///
/// Status codes `400..=499` are sent directly (default `422`); `< 400` clamps to `422`; `>= 500`
/// falls back to `500 Internal` with no detail leaked (`ENV-06`).
pub(crate) fn middleware_error_response<E: Serialize>(
    error: &E,
    raw_status: u16,
    max_response_bytes: Option<usize>,
) -> (Response<Vec<u8>>, Option<String>) {
    if raw_status >= 500 {
        return (
            internal_error_response(),
            Some(format!(
                "middleware returned internal error status {raw_status}"
            )),
        );
    }
    let status = if (400..=499).contains(&raw_status) {
        StatusCode::from_u16(raw_status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY)
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    match serialize_vec_checked(
        &ErrorEnvelope {
            kind: "middleware_error",
            error,
        },
        max_response_bytes,
    ) {
        Ok(bytes) => (json_response(false, status, None, bytes), None),
        Err(reason) => (
            internal_error_response(),
            Some(format!("failed to serialize middleware error: {reason}")),
        ),
    }
}

/// Serialize a domain error into a `422 Unprocessable Entity` `error` envelope (`RES-01`,
/// `RES-02`, `RES-03`). Falls back to `500 Internal` plus log detail when serialization fails
/// or exceeds `max_response_bytes` (`ENV-06`, `LIM-02`).
pub(crate) fn domain_error_response<E: Serialize>(
    error: &E,
    max_response_bytes: Option<usize>,
) -> (Response<Vec<u8>>, Option<String>) {
    match serialize_vec_checked(
        &ErrorEnvelope {
            kind: "error",
            error,
        },
        max_response_bytes,
    ) {
        Ok(bytes) => (
            json_response(false, StatusCode::UNPROCESSABLE_ENTITY, None, bytes),
            None,
        ),
        Err(reason) => (
            internal_error_response(),
            Some(format!("failed to serialize domain error: {reason}")),
        ),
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
        /// Populated for `500 Internal` responses so the driver can log the cause (`ENV-06`).
        log_error: Option<String>,
    },
}

/// Sans-I/O state machine enforcing `RES-01`, `RES-02` (exactly one item for queries and
/// mutations), `LIM-02` (optional serialized response byte limit), and `ENV-06` (`catch_unwind`
/// serialization containment).
#[derive(Debug, Default)]
pub struct UnaryCollector {
    first_ok: Option<Vec<u8>>,
    max_response_bytes: Option<usize>,
}

impl UnaryCollector {
    pub fn new() -> Self {
        Self {
            first_ok: None,
            max_response_bytes: None,
        }
    }

    /// Create a [`UnaryCollector`] enforcing an optional maximum serialized response envelope size
    /// in bytes (`PROTOCOL.md` LIM-02).
    pub fn with_response_limit(max_response_bytes: Option<usize>) -> Self {
        Self {
            first_ok: None,
            max_response_bytes,
        }
    }

    /// Advance the `RES-02` state machine with the next output from `ProcedureStream::next()`.
    pub fn on_next(&mut self, item: Option<Result<DynOutput, ProcedureError>>) -> UnaryStep {
        if let Some(first_bytes) = self.first_ok.take() {
            return match item {
                None => UnaryStep::Respond {
                    response: json_response(false, StatusCode::OK, None, first_bytes),
                    log_error: None,
                },
                Some(_) => UnaryStep::Respond {
                    response: internal_error_response(),
                    log_error: Some("query or mutation yielded more than one item".to_string()),
                },
            };
        }

        match item {
            None => UnaryStep::Respond {
                response: internal_error_response(),
                log_error: Some("query or mutation yielded zero items".to_string()),
            },
            Some(Err(ProcedureError::Resolver(err))) => {
                let (response, log_error) =
                    domain_error_response(&err.value(), self.max_response_bytes);
                UnaryStep::Respond {
                    response,
                    log_error,
                }
            }
            Some(Err(ProcedureError::Middleware(err))) => {
                let (response, log_error) =
                    middleware_error_response(&err.value(), err.status(), self.max_response_bytes);
                UnaryStep::Respond {
                    response,
                    log_error,
                }
            }
            Some(Err(ProcedureError::Deserialize(de_err))) => UnaryStep::Respond {
                response: bad_input_response(&de_err.to_string()),
                log_error: None,
            },
            Some(Err(other)) => UnaryStep::Respond {
                response: internal_error_response(),
                log_error: Some(format!(
                    "procedure failed: {}",
                    format_procedure_error(&other)
                )),
            },
            Some(Ok(out)) => {
                let Some(ser) = out.as_serialize() else {
                    return UnaryStep::Respond {
                        response: internal_error_response(),
                        log_error: Some("procedure yielded non-serializable output".to_string()),
                    };
                };
                match serialize_vec_checked(
                    &OkEnvelope {
                        kind: "ok",
                        data: ser,
                    },
                    self.max_response_bytes,
                ) {
                    Ok(bytes) => {
                        self.first_ok = Some(bytes);
                        UnaryStep::PollEnd
                    }
                    Err(reason) => UnaryStep::Respond {
                        response: internal_error_response(),
                        log_error: Some(format!("failed to serialize procedure output: {reason}")),
                    },
                }
            }
        }
    }
}

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit.min(128)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let Some(next_len) = self.buf.len().checked_add(data.len()) else {
            self.exceeded = true;
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
        };
        if next_len > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn serialize_vec_checked<T: Serialize>(
    value: &T,
    max_bytes: Option<usize>,
) -> Result<Vec<u8>, String> {
    if let Some(limit) = max_bytes {
        let mut writer = BoundedWriter::new(limit);
        return match catch_unwind(AssertUnwindSafe(|| {
            serde_json::to_writer(&mut writer, value)
        })) {
            Ok(Ok(())) => Ok(writer.buf),
            Ok(Err(_)) if writer.exceeded => Err(format!(
                "serialized payload exceeded limit of {limit} bytes"
            )),
            Ok(Err(err)) => Err(err.to_string()),
            Err(payload) => Err(format!(
                "Serialize impl panicked: {}",
                format_panic(payload.as_ref())
            )),
        };
    }

    match catch_unwind(AssertUnwindSafe(|| serde_json::to_vec(value))) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(err.to_string()),
        Err(payload) => Err(format!(
            "Serialize impl panicked: {}",
            format_panic(payload.as_ref())
        )),
    }
}

pub(crate) fn serialize_string_checked<T: Serialize>(
    value: &T,
    max_bytes: Option<usize>,
) -> Result<String, String> {
    let bytes = serialize_vec_checked(value, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| format!("serialized JSON was not UTF-8: {err}"))
}

/// Extract a human-readable message from a caught panic payload for server-side logging only
/// (`ENV-06`: MUST NOT be sent in any response).
pub fn format_panic(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

/// Format a [`ProcedureError`] for server-side logging (`ENV-06`: MUST NOT be sent in responses).
pub fn format_procedure_error(err: &ProcedureError) -> String {
    match err {
        ProcedureError::Unwind(payload) => {
            format!("panic: {}", format_panic(payload.as_ref()))
        }
        other => format!("{other:?}"),
    }
}
