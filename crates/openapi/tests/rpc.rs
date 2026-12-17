#![allow(clippy::unwrap_used)]

use std::{collections::BTreeMap, convert::Infallible, process::Command};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use rspc::{ContextHeader, ContextHeaderError, ProcedureError, ResolverError, Router};
use rspc_axum::Endpoint;
use rspc_openapi::export;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;
use tower::ServiceExt;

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
        .nest("users", Router::new().then(check).query("get", get))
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

async fn call(app: &axum::Router, request: Request<Body>, status: u16) -> Value {
    let res = app.clone().oneshot(request).await.unwrap();
    assert_eq!(res.status(), status);
    assert_eq!(res.headers()["content-type"], "application/json");
    serde_json::from_slice(&to_bytes(res.into_body(), 8192).await.unwrap()).unwrap()
}

#[tokio::test]
async fn post_envelopes_validate_against_the_effective_status_schema() {
    let (app, doc) = fixture();
    assert_eq!(doc["openapi"], "3.1.0");
    let post = &doc["paths"][PATH]["post"];
    assert_eq!(post["parameters"][0]["name"], Tenant::HEADER);
    assert_eq!(post["parameters"][0]["required"], true);
    let request = validator(
        &doc,
        &post["requestBody"]["content"]["application/json"]["schema"],
    );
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
        let value = call(
            &app,
            req.body(Body::from(body.to_string())).unwrap(),
            status,
        )
        .await;
        assert_eq!(value["type"], tag);
        let responses = &post["responses"];
        let key = status.to_string();
        let response = responses
            .get(&key)
            .unwrap_or(&responses[format!("{}XX", status / 100)]);
        let schema = validator(&doc, &response["content"]["application/json"]["schema"]);
        schema.validate(&value).unwrap();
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
    let param = &path["get"]["parameters"][1];
    assert_eq!(param["in"], "query");
    assert_eq!(param["name"], "input");
    assert_eq!(
        param["content"]["application/json"]["schema"],
        path["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]["input"]
    );
    let get = Request::get(format!("{PATH}?input=%7B%22request%22%3A%22a%2Bb+c%22%7D"))
        .header(Tenant::HEADER, "ok")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&app, get, 200).await["data"]["result"], "a+b c");

    let write = "/api/rpc/write%20%3F";
    let mutation = &doc["paths"][write];
    assert!(mutation.get("get").is_none());
    assert!(mutation["post"]["responses"].get("422").is_none());
    let schema = validator(
        &doc,
        &mutation["post"]["requestBody"]["content"]["application/json"]["schema"],
    );
    assert!(schema.is_valid(&json!({"input":null})));
    assert!(!schema.is_valid(&json!({"input":null, "maxReads":1})));
    let post = Request::post(write)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"input":null}"#))
        .unwrap();
    assert_eq!(
        call(&app, post, 200).await,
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
        .build()
        .unwrap();
    let doc = export(&types, "/", "Test", "1").unwrap();
    let post = &doc["paths"]["/100%25"]["post"];
    assert_eq!(post["parameters"], json!([]));
    assert_eq!(post["security"], json!([{"Authorization":[]}, {}]));
    assert_eq!(
        doc["components"]["securitySchemes"]["Authorization"]["name"],
        "Authorization"
    );
    let app = Endpoint::new(procedures, |()| ()).mount("/");
    let req = Request::post("/100%25")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"input":null}"#))
        .unwrap();
    assert_eq!(call(&app, req, 200).await["data"], false);
}

#[test]
fn rejects_unsupported_routes_and_shapes() {
    let (_, types) = Router::new()
        .subscription("events", |_: ()| async {
            Ok::<_, String>(futures_util::stream::empty::<Result<(), String>>())
        })
        .build()
        .unwrap();
    let err = export(&types, "/", "Test", "1").unwrap_err().to_string();
    assert!(err.contains("events") && err.contains("SSE"), "{err}");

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
