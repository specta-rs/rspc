use std::collections::BTreeMap;

use rspc_procedure::ProcedureKind;
use serde::{Deserialize, Serialize};
use specta::Type;

pub(crate) fn kind_str(kind: ProcedureKind) -> &'static str {
    match kind {
        ProcedureKind::Query => "query",
        ProcedureKind::Mutation => "mutation",
        ProcedureKind::Subscription => "subscription",
    }
}

/// Rust source location where a procedure builder was constructed (`#[track_caller]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SourceLocation {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

/// Resolved router/procedure policy metadata exposed to devtools and agents.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct PolicyMetadata {
    /// Configured unary timeout in milliseconds, if set explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// `true` when the procedure explicitly opted out of outer timeouts via `.timeout(None)`.
    #[serde(skip_serializing_if = "is_false", default)]
    pub timeout_disabled: bool,
    /// Configured response/SSE frame byte limit, if set explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_limit_bytes: Option<usize>,
    /// `true` when the procedure explicitly opted out of outer response limits.
    #[serde(skip_serializing_if = "is_false", default)]
    pub response_limit_disabled: bool,
    /// Configured supervised mutation flag (`true` / `false`), if set explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervise_mutations: Option<bool>,
    /// Configured concurrent mutation cap for this procedure's scope, if set explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_mutations: Option<usize>,
    /// `true` when the procedure explicitly opted out of outer concurrency caps.
    #[serde(skip_serializing_if = "is_false", default)]
    pub max_concurrent_mutations_unlimited: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Transport-neutral call context requirement metadata exposed to devtools and agents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct CallContextMetadata {
    pub key: String,
    pub required: bool,
    pub sensitive: bool,
}

/// Introspection record for one procedure including JSON Schemas and source coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcedureSchema {
    pub key: String,
    pub kind: String,
    pub source: SourceLocation,
    pub policy: PolicyMetadata,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
    pub error_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub context: Vec<CallContextMetadata>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub middleware_error_schema: Option<serde_json::Value>,
}

/// Machine-readable schema catalog of all procedures and shared JSON Schema `$defs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DevtoolsSchema {
    pub protocol: String,
    pub procedure_count: usize,
    pub procedures: Vec<ProcedureSchema>,
    #[serde(rename = "$defs")]
    pub defs: BTreeMap<String, serde_json::Value>,
}

/// One captured procedure invocation in the bounded devtools trace ring buffer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceEntry {
    pub trace_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_trace_id: Option<u64>,
    pub key: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub duration_ms: f64,
    pub items_emitted: u64,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub internal_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceLocation>,
}

/// Filter parameters accepted by `~rspc.devtools.traces`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, Type)]
pub struct TraceFilter {
    #[serde(default)]
    pub trace_id: Option<u64>,
    #[serde(default)]
    pub key_prefix: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub errors_only: Option<bool>,
    #[serde(default)]
    pub min_duration_ms: Option<f64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Rolling call count and latency percentile summary for one procedure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Type)]
pub struct ProcedureStats {
    pub key: String,
    pub kind: String,
    pub count: u64,
    pub ok_count: u64,
    pub domain_error_count: u64,
    pub failure_count: u64,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}
