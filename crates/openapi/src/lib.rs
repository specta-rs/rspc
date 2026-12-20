#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use std::fmt;

use rspc::{ProcedureInfo, ProcedureKind, Types};
use rspc_http::{
    JSON_CONTENT_TYPE, allowed_methods, http::Method, normalize_prefix, procedure_path,
};
use rspc_json_schema::SchemaConverter;
use serde_json::{Value, json};

/// A route or wire shape that cannot be represented by this exporter.
#[derive(Debug)]
pub struct ExportError(String);

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ExportError {}

/// Describe the RPC routes mounted at `prefix` using the [`Types`] returned by
/// [`rspc::Router::build`]. This does no I/O and registers no routes.
///
/// Returns an error for subscriptions, unsupported schemas and non-literal prefixes.
/// Inputs follow Serde deserialization. All results and errors follow serialization.
pub fn export(
    types: &Types,
    prefix: &str,
    title: &str,
    version: &str,
) -> Result<Value, ExportError> {
    let prefix = normalize_prefix(prefix);
    if !prefix.is_empty()
        && prefix[1..].split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        })
    {
        return Err(ExportError(format!(
            "unsupported HTTP mount prefix {prefix:?}"
        )));
    }
    let wire = types
        .serde_wire_types()
        .map_err(|e| ExportError(format!("Serde wire types: {e}")))?;
    let mut schemas = SchemaConverter::new(wire.specta_types(), true, "#/components/schemas/");
    let mut doc = json!({
        "openapi": "3.1.0", "info": {"title": title, "version": version},
        "paths": {}, "components": {}
    });

    for info in wire.procedures() {
        if info.kind == ProcedureKind::Subscription {
            return Err(ExportError(format!(
                "{}: SSE subscriptions are unsupported",
                info.key
            )));
        }
        let input = schemas.schema(&info.input);
        let responses = responses(&info, &mut schemas);
        if let Some(reason) = schemas.unsupported() {
            return Err(ExportError(format!(
                "{}: unsupported schema: {reason}",
                info.key
            )));
        }
        let mut headers = Vec::new();
        let mut security = Vec::new();
        for header in &info.context_headers {
            // OpenAPI ignores Authorization in ordinary header parameters.
            if header.header == "authorization" {
                doc["components"]["securitySchemes"]["Authorization"] = json!({
                    "type": "apiKey", "in": "header", "name": "Authorization"
                });
                security.push(json!({"Authorization": []}));
                if !header.required {
                    security.push(json!({}));
                }
            } else {
                headers.push(json!({
                    "in": "header", "name": header.header,
                    "required": header.required, "schema": {"type": "string"}
                }));
            }
        }

        let path = procedure_path(&prefix, &info.key);
        // Some generators parse operation IDs as URI fragments. Escape the encoded
        // segment injectively, including the escape marker itself.
        let id = path[prefix.len() + 1..]
            .replace('_', "__")
            .replace('%', "_")
            .replace('~', "_7E");
        for method in allowed_methods(info.kind) {
            let name = method.as_str().to_ascii_lowercase();
            let mut params = headers.clone();
            let mut operation = json!({
                "operationId": format!("{name}.{id}"),
                "responses": responses, "security": security
            });
            match *method {
                Method::POST => {
                    let body = post_body(&input, info.kind);
                    operation["requestBody"] = json!({"required": true, "content": content(body)});
                }
                Method::GET => params.push(json!({
                    "in": "query", "name": "input", "required": true,
                    "description": "One URL-encoded JSON value. Use null for unit.",
                    "content": content(input.clone())
                })),
                _ => {
                    return Err(ExportError(format!(
                        "{}: unsupported method {method}",
                        info.key
                    )));
                }
            }
            operation["parameters"] = Value::Array(params);
            doc["paths"][&path][name] = operation;
        }
    }

    let defs = schemas.into_defs();
    for name in defs.keys() {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return Err(ExportError(format!(
                "invalid OpenAPI component name {name:?}"
            )));
        }
    }
    doc["components"]["schemas"] = json!(defs);
    Ok(doc)
}

fn content(schema: Value) -> Value {
    json!({ (JSON_CONTENT_TYPE): {"schema": schema} })
}

fn post_body(input: &Value, kind: ProcedureKind) -> Value {
    let mut body = json!({
        "type": "object", "required": ["input"], "properties": {"input": input},
        "additionalProperties": false
    });
    if kind == ProcedureKind::Mutation {
        // The parser accepts offers even when no follow-up reads are enabled.
        body["properties"]["refresh"] = json!({"type": "array", "items": {
            "type": "object", "required": ["path", "input"], "additionalProperties": false,
            "properties": {"path": {"type": "array", "minItems": 1,
                "items": {"type": "string", "minLength": 1}}, "input": {}}
        }});
        for limit in ["maxReads", "timeoutMs"] {
            body["properties"][limit] = json!({"type": "integer", "minimum": 0});
            body["dependentRequired"][limit] = json!(["refresh"]);
        }
    }
    body
}

fn response(description: &str, schema: Value) -> Value {
    json!({"description": description, "content": content(schema)})
}

fn envelope(tag: &str, field: &str, value: Value) -> Value {
    json!({
        "type": "object", "required": ["type", field],
        "properties": {"type": {"const": tag}, (field): value}
    })
}

fn failure(codes: &[&str]) -> Value {
    json!({
        "type": "object", "required": ["type", "code", "message"],
        "properties": {
            "type": {"const": "failure"}, "code": {"type": "string", "enum": codes},
            "message": {"type": "string"}
        }
    })
}

fn responses(info: &ProcedureInfo, schemas: &mut SchemaConverter<'_>) -> Value {
    let mut ok = envelope("ok", "data", schemas.schema(&info.output));
    if info.kind == ProcedureKind::Mutation {
        ok["properties"]["change"] = json!({
            "type": "object",
            "required": ["tags", "evict"],
            "properties": {
                "scope": {"type": "string"},
                "from": {"type": "string"},
                "rev": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "evict": {"type": "array", "items": {"type": "string"}}
            }
        });
        ok["properties"]["refreshed"] = json!({"type": "array", "items": {
            "type": "object", "required": ["index"],
            "properties": {
                "index": {"type": "integer", "minimum": 0},
                "data": {},
                "unchanged": {"type": "boolean"},
                "fresh": {"type": "object"},
                "pages": {"type": "array"}
            }
        }});
    }
    let domain = schemas.schema(&info.error);
    // Status comes from the middleware value. An explicit response overrides 4XX,
    // so 422 must repeat every dynamic alternative that can land there.
    let mut dynamic = Vec::new();
    if let Some(errors) = schemas.alternatives(&info.middleware_errors) {
        dynamic.push(envelope("middleware_error", "error", errors));
    }
    let mut client = dynamic.clone();
    client.push(failure(&[
        "BadInput",
        "NotFound",
        "MethodNotAllowed",
        "PayloadTooLarge",
        "UnsupportedMediaType",
        "ContextHeader",
    ]));
    let mut result = json!({
        "200": response("Success", ok),
        "4XX": response("Request or middleware error", json!({"oneOf": client})),
        "5XX": response("Server failure", failure(&["Internal", "Timeout", "Unavailable"]))
    });
    if domain != false {
        dynamic.push(envelope("error", "error", domain));
        if !info.context_headers.is_empty() {
            dynamic.push(failure(&["ContextHeader"]));
        }
        result["422"] = response(
            "Domain, middleware or context error",
            json!({"oneOf": dynamic}),
        );
    }
    result
}
