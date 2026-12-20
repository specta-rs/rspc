#![allow(clippy::unwrap_used)]

use std::{collections::BTreeMap, convert::Infallible, process::Command};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use rspc::{ContextHeader, ContextHeaderError, Freshness, ProcedureError, ResolverError, Router};
use rspc_axum::Endpoint;
use rspc_openapi::export;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;
use tower::ServiceExt;

#[path = "rpc/freshness.rs"]
mod freshness;
#[path = "rpc/subscription.rs"]
mod subscription;

#[derive(Type, Serialize, Deserialize)]
struct Node {
    #[serde(rename(deserialize = "request", serialize = "result"))]
    value: String,
    #[serde(default)]
    children: Vec<Node>,
}

struct Tenant(String);
impl ContextHeader for Tenant {
    const KEY: &'static str = "tenant";
    const HEADER: &'static str = "x-tenant-id";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        match raw {
            "invalid" => Err(ContextHeaderError::new(422, "invalid tenant")),
            _ => Ok(Self(raw.to_owned())),
        }
    }
}

#[derive(Type, Serialize)]
#[serde(tag = "code")]
enum Access {
    Denied,
    Suspended,
    Internal,
}

impl rspc::Error for Access {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
    fn http_status(&self) -> u16 {
        match self {
            Self::Denied => 403,
            Self::Suspended => 422,
            Self::Internal => 500,
        }
    }
}

#[derive(Type, Serialize)]
#[serde(tag = "code")]
enum Domain {
    Missing,
}

impl rspc::Error for Domain {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

async fn check(_: (), tenant: Tenant) -> Result<(), Access> {
    match tenant.0.as_str() {
        "denied" => Err(Access::Denied),
        "suspended" => Err(Access::Suspended),
        "internal" => Err(Access::Internal),
        _ => Ok(()),
    }
}

async fn get(_: (), node: Node) -> Result<Node, Domain> {
    if node.value == "missing" {
        return Err(Domain::Missing);
    }
    Ok(node)
}

const PREFIX: &str = "api/rpc/";
const PATH: &str = "/api/rpc/users.get";

fn fixture() -> (axum::Router, Value) {
    let (procedures, types) = Router::new()
        .freshness(Freshness::stateless())
        .nest(
            "users",
            Router::new().then(check).query("get", get).procedure(
                "events",
                rspc::subscription(subscription::events).response_limit(Some(512)),
            ),
        )
        .mutation("write ?", |_: ()| async { Ok::<_, Infallible>(()) })
        .build()
        .unwrap();
    let doc = export(&types, PREFIX, "Users", "1").unwrap();
    (Endpoint::new(procedures, |()| ()).mount(PREFIX), doc)
}

fn validator(doc: &Value, schema: &Value) -> jsonschema::Validator {
    assert!(!schema.is_null());
    jsonschema::draft202012::new(&json!({
        "components": doc["components"], "allOf": [schema]
    }))
    .unwrap()
}

fn parameter<'a>(operation: &'a Value, name: &str) -> &'a Value {
    operation["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .unwrap()
}

fn request_validator(doc: &Value, post: &Value) -> jsonschema::Validator {
    validator(
        doc,
        &post["requestBody"]["content"]["application/json"]["schema"],
    )
}

fn response_validator(doc: &Value, operation: &Value, status: u16) -> jsonschema::Validator {
    let responses = &operation["responses"];
    let response = responses
        .get(status.to_string())
        .unwrap_or(&responses[format!("{}XX", status / 100)]);
    validator(doc, &response["content"]["application/json"]["schema"])
}

async fn call(app: &axum::Router, doc: &Value, request: Request<Body>, status: u16) -> Value {
    let path = &doc["paths"][request.uri().path()];
    let operation = &path[request.method().as_str().to_ascii_lowercase()];
    if request.method() == "GET" {
        let param = parameter(operation, "input");
        let raw = rspc_http::parse_query_param(request.uri().query(), "input");
        if raw.is_none() {
            assert_eq!(param["required"], false);
        }
        let input = serde_json::from_str(raw.as_deref().unwrap_or("null")).unwrap();
        validator(doc, &param["content"]["application/json"]["schema"])
            .validate(&input)
            .unwrap();
    }
    let res = app.clone().oneshot(request).await.unwrap();
    assert_eq!(res.status(), status);
    if res.headers()["content-type"] == "text/event-stream" {
        assert_eq!(status, 200);
        return subscription::validate_stream(doc, &operation["responses"]["200"], res).await;
    }
    assert_eq!(res.headers()["content-type"], "application/json");
    let (parts, body) = res.into_parts();
    let reply: Value = serde_json::from_slice(&to_bytes(body, 8192).await.unwrap()).unwrap();
    response_validator(doc, operation, status)
        .validate(&reply)
        .unwrap();
    if let Some(etag) = reply["fresh"]["etag"].as_str() {
        let header = parts.headers["etag"].to_str().unwrap();
        assert_eq!(header, format!("\"{etag}\""));
        validator(
            doc,
            &operation["responses"]["200"]["headers"]["ETag"]["schema"],
        )
        .validate(&json!(header))
        .unwrap();
    }
    reply
}

#[tokio::test]
async fn post_envelopes_validate_against_the_effective_status_schema() {
    let (app, doc) = fixture();
    assert_eq!(doc["openapi"], "3.2.0");
    let post = &doc["paths"][PATH]["post"];
    assert_eq!(post["parameters"][0]["name"], Tenant::HEADER);
    assert_eq!(post["parameters"][0]["required"], true);
    let request = request_validator(&doc, post);
    let valid = json!({"input": {"request":"root","children":[{"request":"child"}]}});
    let bare = valid["input"].clone();
    assert!(request.is_valid(&valid));
    assert!(!request.is_valid(&bare));
    assert!(!request.is_valid(&json!({"input":{"request":"a","children":[{"result":"b"}]}})));
    assert!(!request.is_valid(&json!({"input":bare, "extra":true})));

    for (tenant, body, status, tag, code) in [
        ("ok", &valid, 200, "ok", ""),
        (
            "ok",
            &json!({"input":{"request":"missing"}}),
            422,
            "error",
            "Missing",
        ),
        ("denied", &valid, 403, "middleware_error", "Denied"),
        ("suspended", &valid, 422, "middleware_error", "Suspended"),
        ("invalid", &valid, 422, "failure", "ContextHeader"),
        ("", &valid, 401, "failure", "ContextHeader"),
        ("ok", &bare, 400, "failure", "BadInput"),
        ("internal", &valid, 500, "failure", "Internal"),
    ] {
        let mut req = Request::post(PATH).header("content-type", "application/json");
        if !tenant.is_empty() {
            req = req.header(Tenant::HEADER, tenant);
        }
        assert_eq!(request.is_valid(body), code != "BadInput");
        let value = call(
            &app,
            &doc,
            req.body(Body::from(body.to_string())).unwrap(),
            status,
        )
        .await;
        assert_eq!(value["type"], tag);
        let schema = response_validator(&doc, post, status);
        assert!(!schema.is_valid(&json!({"type":tag})));
        if tag == "ok" {
            assert_eq!(value["data"]["children"][0]["result"], "child");
            assert!(!schema.is_valid(&json!({"type":"ok","data":bare})));
        } else if tag == "failure" {
            assert_eq!(value["code"], code);
        } else {
            assert_eq!(value["error"]["code"], code);
            assert!(!schema.is_valid(&json!({"type":tag,"error":{"code":"Wrong"}})));
        }
    }
}

#[tokio::test]
async fn query_json_and_encoded_mutation_path_match_the_mount() {
    let (app, doc) = fixture();
    let path = &doc["paths"][PATH];
    assert_ne!(path["get"]["operationId"], path["post"]["operationId"]);
    let param = parameter(&path["get"], "input");
    assert_eq!(param["in"], "query");
    assert_eq!(param["required"], true);
    assert_eq!(
        param["content"]["application/json"]["schema"],
        path["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]["input"]
    );
    let get = Request::get(format!("{PATH}?input=%7B%22request%22%3A%22a%2Bb+c%22%7D"))
        .header(Tenant::HEADER, "ok")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&app, &doc, get, 200).await["data"]["result"], "a+b c");

    let write = "/api/rpc/write%20%3F";
    let mutation = &doc["paths"][write];
    assert!(mutation.get("get").is_none());
    assert!(mutation["post"]["responses"].get("422").is_none());
    let schema = request_validator(&doc, &mutation["post"]);
    assert!(schema.is_valid(&json!({"input":null})));
    assert!(!schema.is_valid(&json!({"input":null, "maxReads":1})));
    let post = Request::post(write)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"input":null}"#))
        .unwrap();
    assert_eq!(
        call(&app, &doc, post, 200).await,
        json!({"type":"ok","data":null})
    );
}

#[tokio::test]
async fn optional_authorization_and_literal_percent_keys() {
    struct Auth;
    impl ContextHeader for Auth {
        const KEY: &'static str = "auth";
        const HEADER: &'static str = "authorization";
        fn parse(_: &str) -> Result<Self, ContextHeaderError> {
            Ok(Self)
        }
    }
    let (procedures, types) = Router::new()
        .then(|_: (), auth: Option<Auth>| async move { Ok::<_, Infallible>(auth.is_some()) })
        .query(
            "100%",
            |auth: bool| async move { Ok::<_, Infallible>(auth) },
        )
        .subscription("events", |_: bool| async {
            Ok::<_, Infallible>(futures_util::stream::empty::<Result<(), Infallible>>())
        })
        .build()
        .unwrap();
    let doc = export(&types, "/", "Test", "1").unwrap();
    let post = &doc["paths"]["/100%25"]["post"];
    assert_eq!(post["parameters"], json!([]));
    assert_eq!(post["security"], json!([{"Authorization":[]}, {}]));
    for method in ["get", "post"] {
        assert_eq!(
            doc["paths"]["/events"][method]["security"],
            post["security"]
        );
    }
    assert_eq!(
        doc["components"]["securitySchemes"]["Authorization"]["name"],
        "Authorization"
    );
    let app = Endpoint::new(procedures, |()| ()).mount("/");
    request_validator(&doc, post)
        .validate(&json!({"input": null}))
        .unwrap();
    let req = Request::post("/100%25")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"input":null}"#))
        .unwrap();
    assert_eq!(call(&app, &doc, req, 200).await["data"], false);
    let req = Request::get("/events").body(Body::empty()).unwrap();
    assert_eq!(call(&app, &doc, req, 200).await, json!([{"type":"done"}]));
}

#[test]
fn rejects_unsupported_subscription_items() {
    let (_, types) = Router::new()
        .subscription("events", |_: ()| async {
            Ok::<_, String>(futures_util::stream::empty::<
                Result<BTreeMap<u32, String>, String>,
            >())
        })
        .build()
        .unwrap();
    let err = export(&types, "/", "Test", "1").unwrap_err().to_string();
    assert!(
        err.contains("events") && err.contains("non-string"),
        "{err}"
    );
}

#[tokio::test]
async fn conditional_results_only_apply_to_queries_with_freshness() {
    let (procedures, types) = Router::new()
        .query("plain", |_: (), n: Option<u32>| async move {
            Ok::<_, String>(n)
        })
        .query("tracked", |_: (), _: rspc::Deps| async {
            Ok::<_, String>(())
        })
        .build()
        .unwrap();
    let doc = export(&types, "/", "Test", "1").unwrap();
    let app = Endpoint::new(procedures, |()| ()).mount("/");
    let plain = &doc["paths"]["/plain"]["get"];
    assert_eq!(parameter(plain, "input")["required"], false);
    let req = Request::get("/plain").body(Body::empty()).unwrap();
    let reply = call(&app, &doc, req, 200).await;
    assert_eq!(reply, json!({"type": "ok", "data": null}));
    let schema = response_validator(&doc, plain, 200);
    let cached = json!({"type": "ok", "unchanged": true, "fresh": {"etag": "cached"}});
    assert!(!schema.is_valid(&cached));
    response_validator(&doc, &doc["paths"]["/tracked"]["get"], 200)
        .validate(&cached)
        .unwrap();
}

#[test]
fn rejects_unsupported_routes_and_shapes() {
    let (_, types) = Router::new()
        .query("map", |_: (), _: BTreeMap<u32, String>| async {
            Ok::<_, String>(())
        })
        .build()
        .unwrap();
    assert!(export(&types, "/{tenant}", "Test", "1").is_err());
    let err = export(&types, "/", "Test", "1").unwrap_err().to_string();
    assert!(err.contains("map") && err.contains("non-string"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node and the test dependencies in tests/consumer"]
async fn generated_consumer() {
    let (app, doc) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app.route(
        "/openapi.json",
        axum::routing::get(move || async move {
            ([("content-type", "application/json")], doc.to_string())
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(
        Command::new("node")
            .current_dir("tests/consumer")
            .arg("generate.mjs")
            .arg(format!("http://{addr}"))
            .status()
            .unwrap()
            .success()
    );
}
