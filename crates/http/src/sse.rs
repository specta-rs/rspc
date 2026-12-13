use http::{header, HeaderMap, HeaderName, HeaderValue};
use rspc_procedure::{DynOutput, ProcedureError};

use crate::response::{
    format_procedure_error, serialize_string_checked, ErrorEnvelope, OkEnvelope,
    INTERNAL_FAILURE_JSON, UNAVAILABLE_FAILURE_JSON,
};

/// `Content-Type` header for SSE subscription responses (`SSE-01`).
pub const SSE_CONTENT_TYPE: &str = "text/event-stream";

/// `Cache-Control` header for SSE subscription responses (`SSE-01`).
pub const SSE_CACHE_CONTROL: &str = "no-cache, no-transform";

/// `X-Accel-Buffering` header for SSE subscription responses (`SSE-01`).
pub const SSE_X_ACCEL_BUFFERING: &str = "no";

/// SSE keepalive comment sent after each idle interval (`SSE-09`).
pub const SSE_KEEPALIVE_COMMENT: &str = ": keepalive\n\n";

/// Apply required anti-buffering headers (`Cache-Control` and `X-Accel-Buffering`) to an SSE
/// response header map (`SSE-01`).
pub fn apply_sse_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SSE_CACHE_CONTROL),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static(SSE_X_ACCEL_BUFFERING),
    );
}

const DONE_JSON: &str = r#"{"type":"done"}"#;

/// One encoded SSE event produced by [`SseFramer`] (`SSE-02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// Single-line JSON envelope payload for the SSE `data:` field (no `data: ` prefix or
    /// trailing `\n\n`).
    pub data: String,
    /// When `true`, this frame is terminal (`SSE-03`–`SSE-07`): the driver MUST drop the
    /// procedure stream and close the response body after sending this frame.
    pub is_terminal: bool,
    /// Populated when this frame is an `Internal` failure so the driver can log the cause
    /// (`ENV-06`).
    pub log_error: Option<String>,
}

impl SseFrame {
    /// Format as a complete wire SSE frame `data: <envelope>\n\n` (`SSE-02`).
    pub fn into_sse_bytes(self) -> Vec<u8> {
        let mut out = String::with_capacity(self.data.len() + 8);
        out.push_str("data: ");
        out.push_str(&self.data);
        out.push_str("\n\n");
        out.into_bytes()
    }
}

/// Sans-I/O state machine enforcing `PROTOCOL.md` Section 6 (`SSE-02`–`SSE-07`), `LIM-02`,
/// `LIM-04`, and `ENV-06`.
#[derive(Debug, Default)]
pub struct SseFramer {
    finished: bool,
    max_frame_bytes: Option<usize>,
}

impl SseFramer {
    pub fn new() -> Self {
        Self {
            finished: false,
            max_frame_bytes: None,
        }
    }

    /// Create an [`SseFramer`] enforcing an optional maximum serialized JSON payload size per
    /// frame in bytes (`PROTOCOL.md` LIM-02).
    pub fn with_frame_limit(max_frame_bytes: Option<usize>) -> Self {
        Self {
            finished: false,
            max_frame_bytes,
        }
    }

    /// Returns `true` after a terminal frame (`done`, `error`, or `failure`) has been emitted.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Emit the terminal `Unavailable` failure frame during graceful server shutdown
    /// (`PROTOCOL.md` SSE-06, LIM-04).
    ///
    /// Returns `None` once a terminal frame has already been emitted (`SSE-07`).
    pub fn on_shutdown(&mut self) -> Option<SseFrame> {
        if self.finished {
            return None;
        }
        self.finished = true;
        Some(SseFrame {
            data: UNAVAILABLE_FAILURE_JSON.to_string(),
            is_terminal: true,
            log_error: None,
        })
    }

    /// Translate the next item from a subscription `ProcedureStream` into an [`SseFrame`].
    ///
    /// Returns `None` once a terminal frame has already been emitted (`SSE-07`).
    pub fn on_next(&mut self, item: Option<Result<DynOutput, ProcedureError>>) -> Option<SseFrame> {
        if self.finished {
            return None;
        }

        match item {
            Some(Ok(out)) => {
                let serialized = match out.as_serialize() {
                    Some(ser) => serialize_string_checked(
                        &OkEnvelope {
                            kind: "ok",
                            data: ser,
                        },
                        self.max_frame_bytes,
                    ),
                    None => Err("procedure yielded non-serializable output".to_string()),
                };

                match serialized {
                    Ok(data) => Some(SseFrame {
                        data,
                        is_terminal: false,
                        log_error: None,
                    }),
                    Err(reason) => {
                        self.finished = true;
                        Some(SseFrame {
                            data: INTERNAL_FAILURE_JSON.to_string(),
                            is_terminal: true,
                            log_error: Some(format!(
                                "failed to serialize subscription item: {reason}"
                            )),
                        })
                    }
                }
            }
            Some(Err(ProcedureError::Resolver(err))) => {
                // SSE-05: first domain error is terminal; no `done` follows.
                self.finished = true;
                match serialize_string_checked(
                    &ErrorEnvelope {
                        kind: "error",
                        error: err.value(),
                    },
                    self.max_frame_bytes,
                ) {
                    Ok(data) => Some(SseFrame {
                        data,
                        is_terminal: true,
                        log_error: None,
                    }),
                    Err(reason) => Some(SseFrame {
                        data: INTERNAL_FAILURE_JSON.to_string(),
                        is_terminal: true,
                        log_error: Some(format!(
                            "failed to serialize subscription error: {reason}"
                        )),
                    }),
                }
            }
            Some(Err(ProcedureError::Middleware(err))) => {
                self.finished = true;
                if err.status() >= 500 {
                    return Some(SseFrame {
                        data: INTERNAL_FAILURE_JSON.to_string(),
                        is_terminal: true,
                        log_error: Some(format!(
                            "subscription middleware returned internal status {}",
                            err.status()
                        )),
                    });
                }
                match serialize_string_checked(
                    &ErrorEnvelope {
                        kind: "middleware_error",
                        error: err.value(),
                    },
                    self.max_frame_bytes,
                ) {
                    Ok(data) => Some(SseFrame {
                        data,
                        is_terminal: true,
                        log_error: None,
                    }),
                    Err(reason) => Some(SseFrame {
                        data: INTERNAL_FAILURE_JSON.to_string(),
                        is_terminal: true,
                        log_error: Some(format!(
                            "failed to serialize subscription middleware error: {reason}"
                        )),
                    }),
                }
            }
            Some(Err(other)) => {
                // SSE-06: panic or non-domain error is terminal.
                self.finished = true;
                Some(SseFrame {
                    data: INTERNAL_FAILURE_JSON.to_string(),
                    is_terminal: true,
                    log_error: Some(format!(
                        "subscription stream failed: {}",
                        format_procedure_error(&other)
                    )),
                })
            }
            None => {
                // SSE-04 / SSE-07: clean end emits `done` and terminates.
                self.finished = true;
                Some(SseFrame {
                    data: DONE_JSON.to_string(),
                    is_terminal: true,
                    log_error: None,
                })
            }
        }
    }
}
