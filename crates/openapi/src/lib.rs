#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use std::fmt;

use rspc::{ProcedureInfo, ProcedureKind, Types};
use rspc_http::{
    JSON_CONTENT_TYPE, MAX_REFRESH_CANDIDATES, RSPC_ETAG_HEADER, SSE_CACHE_CONTROL,
    SSE_CONTENT_TYPE, SSE_PRIVATE_CACHE_CONTROL, SSE_X_ACCEL_BUFFERING, allowed_methods,
    http::Method, normalize_prefix, procedure_path,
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

/// Describe the RPC routes mounted at `prefix` in OpenAPI 3.2.0 using the [`Types`] returned by
/// [`rspc::Router::build`]. This does no I/O and registers no routes.
///
/// Subscriptions use `text/event-stream` with an `itemSchema` for each event and
/// a `contentSchema` for the JSON in its `data` string. Setup errors return JSON.
/// Returns an error for unsupported schemas and non-literal prefixes.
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
        "openapi": "3.2.0", "info": {"title": title, "version": version},
        "paths": {}, "components": {}
    });

    for info in wire.procedures() {
        let input = schemas.schema(&info.input);
        let conditional = info.kind == ProcedureKind::Query && info.freshness_enabled;
        let responses = responses(&info, &mut schemas, conditional);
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
        if conditional {
            headers.push(json!({
                "in": "header", "name": RSPC_ETAG_HEADER, "required": false,
                "description": "Send the cached fresh.etag to allow an unchanged response.",
                "schema": {"type": "string"}
            }));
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
                    "in": "query", "name": "input", "required": !accepts_null(&input),
                    "description": "One URL-encoded JSON value. Missing or empty input defaults to null.",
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

// Unit and Option<T> lower to a null schema and a union with null respectively.
fn accepts_null(input: &Value) -> bool {
    input["type"] == "null"
        || input["anyOf"]
            .as_array()
            .is_some_and(|variants| variants.iter().any(accepts_null))
}

fn unsigned() -> Value {
    json!({"type": "integer", "minimum": 0, "maximum": u64::MAX})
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
            "properties": {
                "path": {"type": "array", "minItems": 1,
                    "items": {"type": "string", "minLength": 1}},
                "input": {},
                "tags": {"type": "array", "items": {"type": "string"}},
                "etag": {"type": ["string", "null"]},
                "pages": {"type": ["integer", "null"], "minimum": 1, "maximum": usize::MAX},
                "etags": {"type": "array", "items": {"type": ["string", "null"]}}
            }
        }});
        for limit in ["maxReads", "timeoutMs"] {
            body["properties"][limit] = unsigned();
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
        "type": "object", "required": ["type", field], "additionalProperties": false,
        "properties": {"type": {"const": tag}, (field): value}
    })
}

fn failure(codes: &[&str]) -> Value {
    json!({
        "type": "object", "required": ["type", "code", "message"], "additionalProperties": false,
        "properties": {
            "type": {"const": "failure"}, "code": {"type": "string", "enum": codes},
            "message": {"type": "string"}
        }
    })
}

fn tags() -> Value {
    json!({"type": "array", "minItems": 1, "items": {"type": "string"}})
}

fn fresh() -> Value {
    json!({
        "type": "object", "required": ["etag"], "additionalProperties": false,
        "properties": {
            "scope": {"type": "string"}, "rev": {"type": "string"},
            "tags": tags(), "etag": {"type": "string"}, "maxAgeMs": unsigned()
        }
    })
}

fn change() -> Value {
    // Frame::attach_change omits empty receipts. Serde omits each empty list independently.
    // Keep the properties in each branch so generators can type both alternatives.
    let receipt = |required: &str| {
        json!({
            "type": "object", "additionalProperties": false, "required": [required],
            "properties": {
                "scope": {"type": "string"}, "from": {"type": "string"}, "rev": {"type": "string"},
                "tags": tags(), "evict": tags()
            }
        })
    };
    json!({"anyOf": [receipt("tags"), receipt("evict")]})
}

fn refreshed() -> Value {
    let page = |field: &str, value: Value| {
        json!({
            "type": "object", "required": ["etag", field], "additionalProperties": false,
            "properties": {"etag": {"type": "string"}, (field): value}
        })
    };
    let pages = json!({
        "type": "array", "minItems": 1,
        "items": {"oneOf": [page("data", json!({})), page("unchanged", json!({"const": true}))]}
    });
    let entry = |field: &str, value: Value| {
        json!({
            "type": "object", "required": ["index", field], "additionalProperties": false,
            "properties": {
                "index": {"type": "integer", "minimum": 0, "maximum": MAX_REFRESH_CANDIDATES - 1},
                "fresh": fresh(), (field): value
            }
        })
    };
    json!({
        "type": "array", "minItems": 1, "maxItems": MAX_REFRESH_CANDIDATES,
        "items": {"oneOf": [
            entry("data", json!({})), entry("unchanged", json!({"const": true})), entry("pages", pages)
        ]}
    })
}

fn subscription_response(ok: Value, typed_errors: &[Value]) -> Value {
    let done = json!({
        "type": "object", "required": ["type"], "additionalProperties": false,
        "properties": {"type": {"const": "done"}}
    });
    // SSE-06: timeouts and request failures can only occur before the stream opens.
    let mut frames = vec![ok, done, failure(&["Internal", "Unavailable"])];
    frames.extend_from_slice(typed_errors);
    // OAS 3.2 §4.14.4 describes parsed events. SSE-02 restricts rspc to data-only events.
    let event = json!({
        "type": "object", "required": ["data"], "additionalProperties": false,
        "properties": {"data": {
            "type": "string", "contentMediaType": JSON_CONTENT_TYPE,
            "contentSchema": {"oneOf": frames}
        }}
    });
    json!({
        "description": "Zero or more ok events followed by done or a terminal error.",
        "headers": {
            "Cache-Control": {
                "required": true,
                "schema": {"type": "string", "enum": [SSE_CACHE_CONTROL, SSE_PRIVATE_CACHE_CONTROL]}
            },
            "X-Accel-Buffering": {"required": true, "schema": {"const": SSE_X_ACCEL_BUFFERING}}
        },
        "content": {(SSE_CONTENT_TYPE): {"itemSchema": event}}
    })
}

fn responses(info: &ProcedureInfo, schemas: &mut SchemaConverter<'_>, conditional: bool) -> Value {
    // A committed write can carry its receipt even when the call subsequently fails.
    let with_change = |mut schema: Value| {
        if info.kind == ProcedureKind::Mutation && info.freshness_enabled {
            schema["properties"]["change"] = change();
        }
        schema
    };
    let mut ok = with_change(envelope("ok", "data", schemas.schema(&info.output)));
    if conditional {
        ok["properties"]["fresh"] = fresh();
        let unchanged = json!({
            "type": "object", "required": ["type", "unchanged", "fresh"], "additionalProperties": false,
            "properties": {"type": {"const": "ok"}, "unchanged": {"const": true}, "fresh": fresh()}
        });
        ok = json!({"oneOf": [ok, unchanged]});
    } else if info.kind == ProcedureKind::Mutation && info.single_flight {
        ok["properties"]["refreshed"] = refreshed();
        ok["dependentRequired"]["refreshed"] = json!(["change"]);
    }
    let domain = schemas.schema(&info.error);
    let mut typed_errors = Vec::new();
    if let Some(errors) = schemas.alternatives(&info.middleware_errors) {
        typed_errors.push(with_change(envelope("middleware_error", "error", errors)));
    }
    let mut client = typed_errors.clone();
    client.push(failure(&[
        "BadInput",
        "NotFound",
        "MethodNotAllowed",
        "PayloadTooLarge",
        "UnsupportedMediaType",
        "ContextHeader",
    ]));
    let has_domain_error = domain != false;
    if has_domain_error {
        typed_errors.push(with_change(envelope("error", "error", domain)));
    }
    let success = if info.kind == ProcedureKind::Subscription {
        subscription_response(ok, &typed_errors)
    } else {
        response("Success", ok)
    };
    let mut result = json!({
        "200": success,
        "4XX": response("Request or middleware error", json!({"oneOf": client})),
        "5XX": response("Server failure", with_change(failure(&["Internal", "Timeout", "Unavailable"])))
    });
    if conditional {
        result["200"]["headers"]["ETag"] = json!({
            "description": "Quoted fresh.etag when freshness is enabled on this query.",
            "schema": {"type": "string"}
        });
    }
    // An explicit 422 overrides 4XX, so repeat all the errors that can land there.
    if has_domain_error {
        if !info.context_headers.is_empty() {
            typed_errors.push(failure(&["ContextHeader"]));
        }
        result["422"] = response(
            "Domain, middleware or context error",
            json!({"oneOf": typed_errors}),
        );
    }
    result
}
