use std::collections::{BTreeMap, BTreeSet};

use rspc::{ProcedureInfo, Types};
use rspc_json_schema::SchemaConverter;
use rspc_procedure::{ConcurrencyLimit, ProcedurePolicy, Procedures};
use serde_json::{json, Value};

use crate::types::{
    kind_str, ContextHeaderMetadata, DevtoolsSchema, PolicyMetadata, ProcedureSchema,
    SourceLocation,
};

/// Build a machine-readable Draft 2020-12 JSON Schema catalog for every procedure in `types`.
///
/// Uses `specta_serde::PhasesFormat` so procedure inputs reflect the `Deserialize` wire shape
/// (for example, `#[serde(default)]` fields are optional) and outputs/errors reflect the
/// `Serialize` wire shape, matching `rspc::Typescript`.
pub fn build_schema<TCtx>(procedures: &Procedures<TCtx>, types: &Types) -> DevtoolsSchema {
    let resolved = types.serde_wire_types().ok();
    let types = resolved.as_ref().unwrap_or(types);
    let mut converter = SchemaConverter::new(types.specta_types(), resolved.is_some(), "#/$defs/");
    let mut proc_schemas = Vec::new();

    for info in types.procedures() {
        let policy = procedures
            .get(info.key.as_ref())
            .map(|p| policy_to_metadata(p.policy()))
            .unwrap_or_default();
        proc_schemas.push(convert_procedure(&mut converter, &info, policy));
    }

    DevtoolsSchema {
        protocol: format!("rspc-v{}", rspc_protocol::VERSION),
        procedure_count: proc_schemas.len(),
        procedures: proc_schemas,
        defs: converter.into_defs(),
    }
}

/// Extract a compact schema object for a single procedure along with only the transitive `$defs`
/// it references, minimizing agent token usage.
pub fn procedure_schema_bundle(schema: &DevtoolsSchema, key: &str) -> Option<Value> {
    let proc = schema.procedures.iter().find(|p| p.key == key)?;
    let mut needed = BTreeSet::new();
    collect_refs(&proc.input_schema, &mut needed);
    collect_refs(&proc.output_schema, &mut needed);
    collect_refs(&proc.error_schema, &mut needed);
    if let Some(mw_err) = &proc.middleware_error_schema {
        collect_refs(mw_err, &mut needed);
    }

    // Fixed-point expansion for transitive `$ref` dependencies in `$defs`.
    let mut defs = BTreeMap::new();
    while let Some(name) = needed.pop_first() {
        if let Some(def) = schema.defs.get(name) {
            if defs.insert(name, def).is_none() {
                collect_refs(def, &mut needed);
            }
        }
    }

    Some(json!({
        "protocol": schema.protocol,
        "procedure": proc,
        "$defs": defs,
    }))
}

fn collect_refs<'a>(value: &'a Value, out: &mut BTreeSet<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref") {
                if let Some(name) = r.strip_prefix("#/$defs/") {
                    out.insert(name);
                }
            }
            for v in map.values() {
                collect_refs(v, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

fn convert_procedure(
    converter: &mut SchemaConverter<'_>,
    info: &ProcedureInfo,
    policy: PolicyMetadata,
) -> ProcedureSchema {
    let middleware_error_schema = converter.alternatives(&info.middleware_errors);

    let context_header = info
        .context_headers
        .iter()
        .map(|spec| ContextHeaderMetadata {
            key: spec.key.to_string(),
            header: spec.header.to_string(),
            required: spec.required,
        })
        .collect();

    ProcedureSchema {
        key: info.key.to_string(),
        kind: kind_str(info.kind).to_string(),
        source: SourceLocation {
            file: info.location.file().to_string(),
            line: info.location.line(),
            column: info.location.column(),
        },
        policy,
        input_schema: converter.schema(&info.input),
        output_schema: converter.schema(&info.output),
        error_schema: converter.schema(&info.error),
        context_header,
        middleware_error_schema,
    }
}

fn policy_to_metadata(policy: &ProcedurePolicy) -> PolicyMetadata {
    let (max_concurrent_mutations, max_concurrent_mutations_unlimited) =
        match &policy.max_concurrent_mutations {
            ConcurrencyLimit::Inherit => (None, false),
            ConcurrencyLimit::Unlimited => (None, true),
            ConcurrencyLimit::Limited(lim) => (Some(lim.limit()), false),
        };

    PolicyMetadata {
        timeout_ms: policy
            .timeout
            .flatten()
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        timeout_disabled: policy.timeout == Some(None),
        response_limit_bytes: policy.response_limit.flatten(),
        response_limit_disabled: policy.response_limit == Some(None),
        supervise_mutations: policy.supervise_mutations,
        max_concurrent_mutations,
        max_concurrent_mutations_unlimited,
    }
}
