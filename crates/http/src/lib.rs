//! `rspc-http`: sans-I/O implementation of the rspc HTTP + SSE protocol (`PROTOCOL.md` v1).
//!
//! This crate performs no networking, no async I/O, and depends on no web framework or async
//! runtime. It uses the standard [`http`] vocabulary types so server integrations (such as
//! `rspc-axum`) feed request parts, body chunks, and procedure items into the pure state machines
//! here and perform the resulting I/O.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod request;
mod response;
mod sse;

use std::time::Duration;

use response::domain_error_response;
use rspc_procedure::ProcedureError;

pub use http;
pub use request::{evaluate_head, lookup_procedure, normalize_prefix, BodyReader, HeadDecision};
pub use response::{
    bad_input_response, format_panic, format_procedure_error, internal_error_response,
    method_not_allowed_response, not_found_response, payload_too_large_response,
    unsupported_media_type_response, UnaryCollector, UnaryStep, JSON_CACHE_CONTROL,
    JSON_CONTENT_TYPE,
};
pub use sse::{
    apply_sse_headers, SseFrame, SseFramer, SSE_CACHE_CONTROL, SSE_CONTENT_TYPE,
    SSE_KEEPALIVE_COMMENT, SSE_X_ACCEL_BUFFERING,
};

/// Default maximum POST request body size: 2 MiB (`PROTOCOL.md` IN-05).
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// Default SSE keepalive interval: 15 seconds (`PROTOCOL.md` SSE-09).
pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// Map an immediate error from `ProcedureStream::take_immediate_error()` (`ORD-01` step 7 / `IN-07`
/// / `ORD-03`) to its pre-execution [`http::Response`] and optional internal log detail (`ENV-06`).
pub fn handle_immediate_error(err: ProcedureError) -> (http::Response<Vec<u8>>, Option<String>) {
    match err {
        ProcedureError::Deserialize(de_err) => (bad_input_response(&de_err.to_string()), None),
        ProcedureError::Resolver(err) => domain_error_response(&err.value()),
        other => (
            internal_error_response(),
            Some(format!(
                "procedure failed immediately: {}",
                format_procedure_error(&other)
            )),
        ),
    }
}
