use serde_json::{Value, json};
use specta::{FormatError, Types as SpectaTypes};

use crate::{ProcedureInfo, ProcedureKind, Types, types::visit_procedures};

/// Directional operation signatures and the single registry that resolves their references.
/// Construct with [Types::operation_manifest]. Explicit Specta overrides need separate
/// tests against the actual Serde implementation.
#[derive(Debug)]
pub struct OperationManifest(pub(crate) Types);

impl Types {
    /// Resolve the public Serde contract once, before any language-specific rewrites.
    pub fn operation_manifest(&self) -> Result<OperationManifest, FormatError> {
        self.serde_wire_types().map(OperationManifest)
    }
}

impl OperationManifest {
    /// Artifact schema version, independent of the transport protocol.
    pub const SCHEMA_VERSION: u32 = 1;

    /// Inputs use Deserialize. Outputs, domain errors and middleware errors use Serialize.
    /// Operations are ordered lexicographically by path segments.
    pub fn operations(&self) -> Vec<ProcedureInfo> {
        self.0.procedures()
    }

    /// Resolve named references in [Self::operations] without expanding recursive types.
    pub fn specta_types(&self) -> &SpectaTypes {
        self.0.specta_types()
    }

    /// Small, deterministic client projection. The type graph and source locations stay in tooling.
    pub fn runtime(&self) -> Value {
        let mut operations = Vec::new();
        visit_procedures(&self.0.procedures, &mut Vec::new(), &mut |path, op| {
            let kind = match op.kind {
                ProcedureKind::Query => "query",
                ProcedureKind::Mutation => "mutation",
                ProcedureKind::Subscription => "subscription",
            };
            let mut descriptor = json!({ "path": path, "kind": kind });
            if !op.context_headers.is_empty() {
                descriptor["context"] = op
                    .context_headers
                    .iter()
                    .map(|spec| {
                        json!({
                            "key": spec.key,
                            "header": spec.header,
                            "required": spec.required,
                        })
                    })
                    .collect();
            }
            if op.single_flight {
                descriptor["singleFlight"] = true.into();
            }
            if op.kind == ProcedureKind::Mutation {
                descriptor["invalidates"] = op.invalidates.into();
                if !op.invalidates_all.is_empty() {
                    descriptor["invalidatesAll"] = json!(op.invalidates_all);
                }
            }
            if op.kind == ProcedureKind::Query {
                if !op.freshness_reads.is_empty() {
                    descriptor["reads"] = json!(op.freshness_reads);
                }
                if op.paginated {
                    descriptor["paginated"] = true.into();
                }
                if let Some(ms) = op.max_age_ms {
                    descriptor["maxAgeMs"] = json!(ms);
                }
            }
            operations.push(descriptor);
        });
        let mut runtime = json!({ "schemaVersion": Self::SCHEMA_VERSION });
        runtime["operations"] = Value::Array(operations);
        // serde_json's preserve_order feature can be enabled by other workspace crates.
        runtime.sort_all_objects();
        runtime
    }
}
