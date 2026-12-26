#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use std::{borrow::Cow, fmt};

use rspc::{MAX_EVENT_ID_BYTES, ProcedureInfo, ProcedureKind, Types};
use rspc_http::{
    HttpContext, HttpContract, HttpMapping, HttpPlan, HttpScheme, JSON_CONTENT_TYPE,
    MAX_REFRESH_CANDIDATES, RSPC_ETAG_HEADER, SSE_CACHE_CONTROL, SSE_CONTENT_TYPE,
    SSE_PRIVATE_CACHE_CONTROL, SSE_X_ACCEL_BUFFERING, allowed_methods, http::Method,
    normalize_prefix, procedure_path,
};
use rspc_json_schema::SchemaConverter;
use serde_json::{Map, Value, json};

/// A route or wire shape that cannot be represented by this exporter.
#[derive(Debug)]
pub struct ExportError(String);

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ExportError {}

/// Contract input accepted by [`export`].
///
/// Pass `&types` directly for routers with no sensitive `CallContext`, or pass
/// `http_plan.contract()` / `&http_plan` to include explicit HTTP header and auth scheme
/// bindings compiled by [`HttpContext`].
pub enum OpenApiTarget<'a> {
    Types(&'a Types),
    Http(HttpContract<'a>),
}

impl<'a> From<&'a Types> for OpenApiTarget<'a> {
    fn from(types: &'a Types) -> Self {
        Self::Types(types)
    }
}

impl<'a> From<HttpContract<'a>> for OpenApiTarget<'a> {
    fn from(contract: HttpContract<'a>) -> Self {
        Self::Http(contract)
    }
}

impl<'a, TCtx> From<&'a HttpPlan<TCtx>> for OpenApiTarget<'a> {
    fn from(plan: &'a HttpPlan<TCtx>) -> Self {
        Self::Http(plan.contract())
    }
}

/// Describe the RPC routes mounted at `prefix` in OpenAPI 3.2.0 using either [`Types`] or an
/// [`HttpContract`] / [`HttpPlan`]. This does no I/O and registers no routes.
///
/// Subscriptions use `text/event-stream` with an `itemSchema` for each event and
/// a `contentSchema` for the JSON in its `data` string. Setup errors return JSON.
/// Returns an error for unsupported schemas, unmapped sensitive context, and non-literal prefixes.
/// Inputs follow Serde deserialization. All results and errors follow serialization.
pub fn export<'a>(
    target: impl Into<OpenApiTarget<'a>>,
    prefix: &str,
    title: &str,
    version: &str,
) -> Result<Value, ExportError> {
    let (types, mapping): (&Types, Cow<'_, HttpMapping>) = match target.into() {
        OpenApiTarget::Types(types) => {
            let mapping = HttpContext::new()
                .validate_contract(types)
                .map_err(|err| ExportError(format!("HTTP context mapping: {err}")))?;
            (types, Cow::Owned(mapping))
        }
        OpenApiTarget::Http(contract) => (contract.types(), Cow::Borrowed(contract.mapping())),
    };
    let prefix = normalize_prefix(prefix);
    for part in prefix.split('/').skip(1) {
        if matches!(part, "." | "..") || !valid_name(part, b"-._~") {
            return Err(ExportError(format!(
                "unsupported HTTP mount prefix {prefix:?}"
            )));
        }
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
        let mut required_schemes = Vec::new();
        let mut optional_schemes = Vec::new();
        for spec in &info.context {
            let binding = mapping.binding(spec.key).ok_or_else(|| {
                ExportError(format!(
                    "{}: call context '{}' is missing from HttpMapping",
                    info.key, spec.key
                ))
            })?;
            match binding.scheme {
                HttpScheme::Bearer => {
                    doc["components"]["securitySchemes"][binding.key] = json!({
                        "type": "http", "scheme": "bearer"
                    });
                    if spec.required {
                        required_schemes.push(binding.key);
                    } else {
                        optional_schemes.push(binding.key);
                    }
                }
                HttpScheme::ApiKey => {
                    doc["components"]["securitySchemes"][binding.key] = json!({
                        "type": "apiKey", "in": "header", "name": binding.header
                    });
                    if spec.required {
                        required_schemes.push(binding.key);
                    } else {
                        optional_schemes.push(binding.key);
                    }
                }
                // OpenAPI ignores Authorization in ordinary header parameters.
                HttpScheme::Header if binding.header == "authorization" => {
                    doc["components"]["securitySchemes"][binding.key] = json!({
                        "type": "apiKey", "in": "header", "name": "Authorization"
                    });
                    if spec.required {
                        required_schemes.push(binding.key);
                    } else {
                        optional_schemes.push(binding.key);
                    }
                }
                HttpScheme::Header => {
                    headers.push(json!({
                        "in": "header", "name": binding.header,
                        "required": spec.required, "schema": {"type": "string"}
                    }));
                }
            }
        }
        let security = build_security(&required_schemes, &optional_schemes);
        if conditional {
            headers.push(json!({
                "in": "header", "name": RSPC_ETAG_HEADER, "required": false,
                "description": "Send the cached fresh.etag to allow an unchanged response.",
                "schema": {"type": "string"}
            }));
        }
        if info.resumable {
            headers.push(json!({
                "in": "header", "name": "Last-Event-ID", "required": false,
                "description": "Resume after the last applied event ID.",
                "schema": event_id_schema()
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
                    operation["requestBody"] = json!({"required": true, "content": content(&body)});
                }
                Method::GET => params.push(json!({
                    "in": "query", "name": "input", "required": !accepts_null(&input),
                    "description": "One URL-encoded JSON value. Missing or empty input defaults to null.",
                    "content": content(&input)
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
    if let Some(name) = defs.keys().find(|name| !valid_name(name, b"-._")) {
        return Err(ExportError(format!(
            "invalid OpenAPI component name {name:?}"
        )));
    }
    doc["components"]["schemas"] = json!(defs);
    Ok(doc)
}

fn build_security(required: &[&str], optional: &[&str]) -> Vec<Value> {
    if required.is_empty() && optional.is_empty() {
        return Vec::new();
    }
    let mut sets: Vec<Map<String, Value>> = vec![Map::new()];
    for &key in required {
        sets[0].insert(key.to_owned(), json!([]));
    }
    for &key in optional {
        let mut next = Vec::with_capacity(sets.len() * 2);
        for base in sets {
            let mut with_key = base.clone();
            with_key.insert(key.to_owned(), json!([]));
            next.push(with_key);
            next.push(base);
        }
        sets = next;
    }
    sets.into_iter().map(Value::Object).collect()
}

fn bad_context_failure() -> Value {
    let properties = json!({
        "type": {"const": "failure"},
        "code": {"const": "BadContext"},
        "reason": {"type": "string", "enum": ["missing", "invalid", "duplicate", "unknown", "too_large"]},
        "key": {"type": "string"},
        "message": {"type": "string"}
    });
    object(&["type", "code", "reason", "message"], properties)
}

fn valid_name(name: &str, punctuation: &[u8]) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
}

fn content(schema: &Value) -> Value {
    json!({ (JSON_CONTENT_TYPE): {"schema": schema} })
}

// Unit and Option<T> lower to a null schema and a union with null respectively.
fn accepts_null(input: &Value) -> bool {
    input["type"] == "null"
        || input["anyOf"]
            .as_array()
            .is_some_and(|variants| variants.iter().any(accepts_null))
}

fn object(required: &[&str], properties: Value) -> Value {
    let mut schema = json!({"type": "object", "additionalProperties": false, "required": required});
    schema["properties"] = properties;
    schema
}

fn unsigned() -> Value {
    json!({"type": "integer", "minimum": 0, "maximum": u64::MAX})
}

fn post_body(input: &Value, kind: ProcedureKind) -> Value {
    let mut body = object(&["input"], json!({"input": input}));
    if kind == ProcedureKind::Mutation {
        // The parser accepts offers even when no follow-up reads are enabled.
        let offer = json!({
            "path": {"type": "array", "minItems": 1, "items": {"type": "string", "minLength": 1}},
            "input": {},
            "tags": {"type": "array", "items": {"type": "string"}},
            "etag": {"type": ["string", "null"]},
            "pages": {"type": ["integer", "null"], "minimum": 1, "maximum": usize::MAX},
            "etags": {"type": "array", "items": {"type": ["string", "null"]}}
        });
        body["properties"]["refresh"] =
            json!({"type": "array", "items": object(&["path", "input"], offer)});
        for limit in ["maxReads", "timeoutMs"] {
            body["properties"][limit] = unsigned();
            body["dependentRequired"][limit] = json!(["refresh"]);
        }
    }
    body
}

fn response(description: &str, schema: Value) -> Value {
    json!({"description": description, "content": content(&schema)})
}

fn failure(codes: &[&str]) -> Value {
    let properties = json!({
        "type": {"const": "failure"}, "code": {"type": "string", "enum": codes},
        "message": {"type": "string"}
    });
    object(&["type", "code", "message"], properties)
}

fn tags() -> Value {
    json!({"type": "array", "minItems": 1, "items": {"type": "string"}})
}

fn fresh() -> Value {
    let properties = json!({
        "scope": {"type": "string"}, "rev": {"type": "string"},
        "tags": tags(), "etag": {"type": "string"}, "maxAgeMs": unsigned()
    });
    object(&["etag"], properties)
}

fn change() -> Value {
    // At least one list is nonempty. Include both properties in each branch for generators.
    let fields = json!({
        "scope": {"type": "string"}, "from": {"type": "string"}, "rev": {"type": "string"},
        "tags": tags(), "evict": tags()
    });
    json!({"anyOf": [object(&["tags"], fields.clone()), object(&["evict"], fields)]})
}

fn refreshed() -> Value {
    let page = |field: &str, value: Value| {
        let fields = json!({"etag": {"type": "string"}, (field): value});
        object(&["etag", field], fields)
    };
    let unchanged = json!({"const": true});
    let pages = json!({
        "type": "array", "minItems": 1,
        "items": {"oneOf": [page("data", json!({})), page("unchanged", unchanged.clone())]}
    });
    let index = json!({"type": "integer", "minimum": 0, "maximum": MAX_REFRESH_CANDIDATES - 1});
    let entry = |field: &str, value: Value| {
        let fields = json!({"index": index, "fresh": fresh(), (field): value});
        object(&["index", field], fields)
    };
    json!({
        "type": "array", "minItems": 1, "maxItems": MAX_REFRESH_CANDIDATES,
        "items": {"oneOf": [
            entry("data", json!({})), entry("unchanged", unchanged), entry("pages", pages)
        ]}
    })
}

fn event_id_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_EVENT_ID_BYTES,
        "pattern": "^[A-Za-z0-9._~:+/=-]{1,1024}$"
    })
}

fn subscription_response(ok: Value, typed_errors: &[Value], resumable: bool) -> Value {
    let done = object(&["type"], json!({"type": {"const": "done"}}));
    // SSE-06: timeouts and request failures can only occur before the stream opens.
    let mut frames = vec![ok.clone(), done, failure(&["Internal", "Unavailable"])];
    frames.extend_from_slice(typed_errors);
    let data_field = |content_schema: Value| {
        json!({
            "type": "string", "contentMediaType": JSON_CONTENT_TYPE, "contentSchema": content_schema
        })
    };
    // OAS 3.2 §4.14.4 describes parsed events. Ordinary streams are data-only; resumable streams
    // also allow a validated `id` field on tracked `ok` events (`RESUME-04`).
    let untracked = object(
        &["data"],
        json!({"data": data_field(json!({"oneOf": frames}))}),
    );
    let item_schema = if resumable {
        let tracked = object(
            &["data", "id"],
            json!({"id": event_id_schema(), "data": data_field(ok)}),
        );
        json!({"oneOf": [tracked, untracked]})
    } else {
        untracked
    };
    json!({
        "description": "Zero or more ok events followed by done or a terminal error.",
        "headers": {
            "Cache-Control": {
                "required": true,
                "schema": {"type": "string", "enum": [SSE_CACHE_CONTROL, SSE_PRIVATE_CACHE_CONTROL]}
            },
            "X-Accel-Buffering": {"required": true, "schema": {"const": SSE_X_ACCEL_BUFFERING}}
        },
        "content": {(SSE_CONTENT_TYPE): {"itemSchema": item_schema}}
    })
}

fn responses(info: &ProcedureInfo, schemas: &mut SchemaConverter<'_>, conditional: bool) -> Value {
    // A committed write can carry its receipt even when the call subsequently fails.
    let receipt = (info.kind == ProcedureKind::Mutation && info.freshness_enabled).then(change);
    let with_change = |mut schema: Value| {
        if let Some(receipt) = &receipt {
            schema["properties"]["change"] = receipt.clone();
        }
        schema
    };
    let envelope = |tag: &str, field: &str, value: Value| {
        let properties = json!({"type": {"const": tag}, (field): value});
        with_change(object(&["type", field], properties))
    };
    let mut ok = envelope("ok", "data", schemas.schema(&info.output));
    if conditional {
        ok["properties"]["fresh"] = fresh();
        let unchanged = json!({
            "type": {"const": "ok"}, "unchanged": {"const": true}, "fresh": fresh()
        });
        ok = json!({"oneOf": [ok, object(&["type", "unchanged", "fresh"], unchanged)]});
    } else if info.kind == ProcedureKind::Mutation && info.single_flight {
        ok["properties"]["refreshed"] = refreshed();
        ok["dependentRequired"]["refreshed"] = json!(["change"]);
    }

    let domain = schemas.schema(&info.error);
    let mut typed_errors = Vec::new();
    if let Some(errors) = schemas.alternatives(&info.middleware_errors) {
        typed_errors.push(envelope("middleware_error", "error", errors));
    }
    let mut client = typed_errors.clone();
    client.push(failure(&[
        "BadInput",
        "NotFound",
        "MethodNotAllowed",
        "PayloadTooLarge",
        "UnsupportedMediaType",
    ]));
    client.push(bad_context_failure());
    let has_domain_error = domain != false;
    if has_domain_error {
        typed_errors.push(envelope("error", "error", domain));
    }
    let success = if info.kind == ProcedureKind::Subscription {
        subscription_response(ok, &typed_errors, info.resumable)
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
        result["422"] = response("Domain or middleware error", json!({"oneOf": typed_errors}));
    }
    result
}
