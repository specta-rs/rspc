use http::{header, HeaderMap, HeaderName, HeaderValue};
use rspc_procedure::{DynOutput, ProcedureError};

use rspc_protocol::{Encoder, Frame};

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

/// Apply private non-cacheable anti-buffering headers to authorized SSE streams (`FRESH-08`).
pub fn apply_private_sse_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SSE_PRIVATE_CACHE_CONTROL),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static(SSE_X_ACCEL_BUFFERING),
    );
}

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
            is_terminal: self.is_finished(),
            log_error: frame.log_error,
        }
    }
}
