use http::{HeaderMap, HeaderName, HeaderValue, Method, header};
use rspc_procedure::{ContextEntry, DynOutput, ProcedureError};

use rspc_protocol::{Encoder, Frame};

use crate::{HttpMapping, response::append_vary};

/// `Content-Type` header for SSE subscription responses (`SSE-01`).
pub const SSE_CONTENT_TYPE: &str = "text/event-stream";

/// `Cache-Control` header for SSE subscription responses (`SSE-01`).
pub const SSE_CACHE_CONTROL: &str = "no-cache, no-transform";

/// `Cache-Control` header for private SSE streams such as scoped change feeds (`FRESH-08`).
pub const SSE_PRIVATE_CACHE_CONTROL: &str = "private, no-store, no-transform";

/// `X-Accel-Buffering` header for SSE subscription responses (`SSE-01`).
pub const SSE_X_ACCEL_BUFFERING: &str = "no";

/// SSE keepalive comment sent after each idle interval (`SSE-09`).
pub const SSE_KEEPALIVE_COMMENT: &str = ": keepalive\n\n";

fn insert_sse_headers(headers: &mut HeaderMap, cache_control: &'static str) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static(SSE_X_ACCEL_BUFFERING),
    );
}

/// Apply required anti-buffering headers (`Cache-Control` and `X-Accel-Buffering`) to an SSE
/// response header map (`SSE-01`).
pub fn apply_sse_headers(headers: &mut HeaderMap) {
    insert_sse_headers(headers, SSE_CACHE_CONTROL);
}

/// Apply private non-cacheable anti-buffering headers to authorized SSE streams (`FRESH-08`).
pub fn apply_private_sse_headers(headers: &mut HeaderMap) {
    insert_sse_headers(headers, SSE_PRIVATE_CACHE_CONTROL);
}

/// Apply private anti-buffering headers (and `Vary: Last-Event-ID` on `GET`) to resumable
/// procedure SSE streams (`PROTOCOL.md` SSE-01, RESUME-03).
pub fn apply_resumable_sse_headers(headers: &mut HeaderMap, method: &Method) {
    apply_private_sse_headers(headers);
    if method == Method::GET {
        append_vary(headers, ["Last-Event-ID"]);
    }
}

/// Apply private anti-buffering headers (`Cache-Control: private, no-store, no-transform`) and
/// `Vary` on `GET` to SSE streams of procedures declaring [`rspc_procedure::CallContext`]
/// (`PROTOCOL.md` CTX-05, SSE-01).
pub fn apply_context_sse_headers(
    headers: &mut HeaderMap,
    method: &Method,
    mapping: &HttpMapping,
    contexts: &[ContextEntry],
) {
    if contexts.is_empty() {
        return;
    }
    apply_private_sse_headers(headers);
    if method == Method::GET {
        append_vary(headers, mapping.header_names_for(contexts));
    }
}

/// One encoded SSE event produced by [`SseFramer`] (`SSE-02`, `RESUME-04`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// Single-line JSON envelope payload for the SSE `data:` field (no `data: ` prefix or
    /// trailing `\n\n`).
    pub data: String,
    /// Outcome before projecting the frame to SSE.
    pub outcome: rspc_protocol::Outcome,
    /// Optional validated event ID for a tracked `ok` frame (`id: <cursor>`).
    /// Always `None` on untracked items and terminal frames.
    pub event_id: Option<String>,
    /// When `true`, this frame is terminal (`SSE-03`–`SSE-07`): the driver MUST drop the
    /// procedure stream and close the response body after sending this frame.
    pub is_terminal: bool,
    /// Populated when this frame is an `Internal` failure so the driver can log the cause
    /// (`ENV-06`).
    pub log_error: Option<String>,
}

impl SseFrame {
    /// Format as a complete wire SSE frame (`data: <envelope>\n\n`, or
    /// `id: <cursor>\ndata: <envelope>\n\n` for tracked items) (`SSE-02`, `RESUME-04`).
    pub fn into_sse_bytes(self) -> Vec<u8> {
        let extra = self.event_id.as_ref().map_or(0, |id| id.len() + 5);
        let mut out = String::with_capacity(extra + self.data.len() + 8);
        if let Some(id) = self.event_id {
            out.push_str("id: ");
            out.push_str(&id);
            out.push('\n');
        }
        out.push_str("data: ");
        out.push_str(&self.data);
        out.push_str("\n\n");
        out.into_bytes()
    }
}

/// SSE projection of the shared subscription state machine.
#[derive(Debug)]
pub struct SseFramer(Encoder);

impl Default for SseFramer {
    fn default() -> Self {
        Self::with_frame_limit(None)
    }
}

impl SseFramer {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_frame_limit(limit: Option<usize>) -> Self {
        Self(Encoder::subscription(limit))
    }
    /// Let tracked items carry an `id:` line (`PROTOCOL.md` RESUME-04).
    pub fn resumable(self, resumable: bool) -> Self {
        Self(self.0.resumable(resumable))
    }
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
    pub fn on_shutdown(&mut self) -> Option<SseFrame> {
        let frame = self.0.shutdown()?;
        Some(self.event(frame))
    }
    pub fn on_next(&mut self, item: Option<Result<DynOutput, ProcedureError>>) -> Option<SseFrame> {
        let frame = self.0.on_next(item)?;
        Some(self.event(frame))
    }
    fn event(&self, frame: Frame) -> SseFrame {
        SseFrame {
            data: frame.json,
            outcome: frame.outcome,
            event_id: frame.event_id,
            is_terminal: self.is_finished(),
            log_error: frame.log_error,
        }
    }
}
