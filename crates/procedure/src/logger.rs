use std::{borrow::Cow, time::Duration};

use crate::ProcedureKind;

/// Outcome of a completed procedure call for observability and devtools (`PROTOCOL.md` ENV-06).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallOutcome {
    /// Unary call succeeded (`200 OK`) or SSE subscription ended normally (`done`).
    Ok,
    /// Procedure returned a typed domain error (`422` or terminal SSE `error` frame).
    DomainError,
    /// A procedure middleware returned a typed middleware error (`middleware_error` envelope).
    MiddlewareError,
    /// A declared context header was missing, duplicate, or rejected (`401`/`400 ContextHeader`).
    ContextHeader,
    /// Input failed validation or deserialization (`400 BadInput`).
    BadInput,
    /// Procedure exceeded its unary execution or subscription setup timeout (`504 Timeout`).
    Timeout,
    /// Call was rejected due to concurrency cap or graceful shutdown (`503 Unavailable`).
    Unavailable,
    /// Client disconnected before the procedure reached a terminal outcome (`CANCEL-01`).
    Cancelled,
    /// Optional work stopped at the parent mutation's byte or time budget.
    RefreshSkipped,
    /// Framework or internal error (context failure, panic, serialization failure, oversized
    /// response, or `RES-02` violation — `500 Internal` or terminal SSE `Internal` frame).
    Internal,
}

impl CallOutcome {
    /// Stable lowercase identifier for structured logs, metrics, and devtools APIs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::DomainError => "domain_error",
            Self::MiddlewareError => "middleware_error",
            Self::ContextHeader => "context_header",
            Self::BadInput => "bad_input",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
            Self::Cancelled => "cancelled",
            Self::RefreshSkipped => "refresh_skipped",
            Self::Internal => "internal",
        }
    }

    /// Returns `true` for failed calls (domain errors, client errors, cancellations, and
    /// internal failures).
    pub fn is_error(self) -> bool {
        !matches!(self, Self::Ok | Self::RefreshSkipped)
    }
}

/// Structured telemetry for one completed procedure call.
///
/// `internal_error` may contain panic payloads, serializer errors, or internal diagnostics
/// (`PROTOCOL.md` ENV-06) and MUST ONLY be exposed to server-side logs or trusted dev tools,
/// never to untrusted HTTP responses.
#[derive(Clone, Debug)]
pub struct CallEvent {
    /// Monotonic identifier assigned by the transport for correlating responses and traces.
    pub trace_id: u64,
    /// Originating mutation when this query was executed in its response.
    pub parent_trace_id: Option<u64>,
    /// Full dot-joined procedure key (e.g. `"users.create"`).
    pub key: Cow<'static, str>,
    /// Procedure kind (`Query`, `Mutation`, or `Subscription`).
    pub kind: ProcedureKind,
    /// HTTP status code if served over HTTP (`None` for in-process / IPC transports).
    pub http_status: Option<u16>,
    /// Total execution wall-clock duration.
    pub duration: Duration,
    /// Number of `ok` items emitted (0 or 1 for unary calls; 0..N for subscriptions).
    pub items_emitted: u64,
    /// Terminal outcome of the call.
    pub outcome: CallOutcome,
    /// Optional raw JSON input text captured before deserialization.
    pub input_json: Option<String>,
    /// Optional serialized JSON output or domain error preview (for dev inspection).
    pub output_json: Option<String>,
    /// Internal failure diagnostic (`ENV-06`: never send to untrusted clients).
    pub internal_error: Option<String>,
}

/// Hook invoked whenever a transport finishes executing (or rejecting) a matched procedure call.
///
/// Implementations must be fast and non-blocking (for example, emitting a `tracing` event or
/// pushing into an in-memory ring buffer).
pub trait CallObserver: Send + Sync + 'static {
    fn on_call(&self, event: CallEvent);
}
