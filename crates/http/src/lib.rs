//! `rspc-http`: sans-I/O implementation of the rspc HTTP + SSE protocol (`PROTOCOL.md` v3).
//!
//! This crate performs no networking, no async I/O, and depends on no web framework or async
//! runtime. It uses the standard [`http`] vocabulary types so server integrations (such as
//! `rspc-axum`) feed request parts, body chunks, and procedure items into the pure state machines
//! here and perform the resulting I/O.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod context;
mod host;
mod plan;
mod request;
mod response;
mod sse;

use std::time::Duration;

use rspc_procedure::ProcedureError;

pub use context::{
    HeaderLookup, HeaderLookupResult, HeaderMapLookup, HttpContextBinding, HttpScheme,
    default_header_name, is_reserved_header_name, is_valid_header_name,
};
pub use host::{HostBody, HostDecision, HttpHost, ReadyCall, Rejection};
pub use http;
pub use plan::{
    HttpContext, HttpContextError, HttpMapping, HttpRoutes, PrepareRejection, RSPC_UPLOAD_HEADER,
    clamp_prepare_rejection,
};
#[cfg(feature = "router")]
pub use plan::{HttpContract, HttpPlan};
pub use request::{
    BodyReader, HeadDecision, Post, RSPC_ETAG_HEADER, allowed_methods, evaluate_head,
    evaluate_matched_head, extract_if_none_match, extract_last_event_id, extract_validator_etag,
    lookup_procedure, lookup_procedure_with_key, normalize_prefix, parse_query_param,
    procedure_path,
};
pub use response::{
    JSON_CACHE_CONTROL, JSON_CONTENT_TYPE, JSON_PRIVATE_CACHE_CONTROL, UnaryCollector, UnaryStep,
    append_vary, apply_context_headers, apply_context_vary, apply_http_cache_validator,
    apply_refreshed, apply_resumable_headers, apply_resumable_vary, bad_input_response,
    forbidden_response, format_panic, format_procedure_error, frame_response,
    if_none_match_matches, internal_error_response, is_cache_directive_header,
    method_not_allowed_response, not_found_response, payload_too_large_response,
    response_is_http_cacheable, strip_cache_directive_headers, timeout_response,
    unavailable_response, unsupported_media_type_response,
};
pub use sse::{
    SSE_CACHE_CONTROL, SSE_CONTENT_TYPE, SSE_KEEPALIVE_COMMENT, SSE_PRIVATE_CACHE_CONTROL,
    SSE_X_ACCEL_BUFFERING, SseFrame, SseFramer, apply_context_sse_headers,
    apply_private_sse_headers, apply_resumable_sse_headers, apply_sse_headers,
};

/// Default maximum POST request body size: 2 MiB (`PROTOCOL.md` IN-05).
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

pub use rspc_protocol::{
    DEFAULT_MAX_CONCURRENT_MUTATIONS, DEFAULT_RESPONSE_LIMIT,
    refresh::{
        Candidate, CandidateAction, DEFAULT_REFRESH_OUTPUT_LIMIT, MAX_REFRESH_CANDIDATES,
        RefreshBudget, classify_candidate, matching_candidates,
    },
};

/// Default subscription setup deadline (`PROTOCOL.md` LIM-01).
pub const DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Default SSE keepalive interval: 15 seconds (`PROTOCOL.md` SSE-09).
pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// Map an immediate error from `ProcedureStream::take_immediate_error()` (`ORD-01` step 9 / `IN-07`
/// / `ORD-03`) to its pre-execution [`http::Response`] and optional internal log detail (`ENV-06`).
pub fn handle_immediate_error(err: ProcedureError) -> (http::Response<Vec<u8>>, Option<String>) {
    handle_immediate_error_with_limit(err, None)
}

/// Like [`handle_immediate_error`], enforcing an optional maximum serialized response byte limit on
/// immediate domain errors (`PROTOCOL.md` LIM-02).
pub fn handle_immediate_error_with_limit(
    err: ProcedureError,
    max_response_bytes: Option<usize>,
) -> (http::Response<Vec<u8>>, Option<String>) {
    let mut frame = rspc_protocol::Frame::error(err, max_response_bytes);
    let log = frame.log_error.take();
    (frame_response(frame), log)
}
