#![allow(clippy::unwrap_used)]

use std::{collections::BTreeMap, convert::Infallible, process::Command};

use axum::{
    body::{Body, to_bytes},
    http::{Request, request::Builder},
};
use rspc::{CallContext, Freshness, ProcedureError, ResolverError, Router};
use rspc_axum::Endpoint;
use rspc_http::HttpContext;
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

const TENANT_HEADER: &str = "x-tenant-id";

struct Tenant(String);
impl CallContext for Tenant {
    const KEY: &'static str = "tenant";
    const SENSITIVE: bool = false;

    fn parse(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "invalid" => Err("invalid tenant"),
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

struct Api {
    app: axum::Router,
    doc: Value,
}

fn fixture() -> Api {
    let router = Router::new()
        .freshness(Freshness::stateless())
        .nest(
            "users",
            Router::new().then(check).query("get", get).procedure(
                "events",
                rspc::subscription(subscription::events).response_limit(Some(512)),
            ),
        )
        .mutation("write ?", |_: ()| async { Ok::<_, Infallible>(()) });
    Api::mount_with_http(
        router,
        HttpContext::new().header::<Tenant>(TENANT_HEADER),
        PREFIX,
        "Users",
    )
}

fn node_get(path: &str, encoded: &str) -> Builder {
    let uri = format!("{path}?input=%7B%22request%22%3A%22{encoded}%22%7D");
    Request::get(uri).header(TENANT_HEADER, "ok")
}

fn node_body(request: &str) -> Value {
    json!({"input": {"request": request}})
}

fn parameter<'a>(operation: &'a Value, name: &str) -> &'a Value {
    let params = operation["parameters"].as_array().unwrap();
    params.iter().find(|p| p["name"] == name).unwrap()
}

fn json_schema(message: &Value) -> &Value {
    &message["content"]["application/json"]["schema"]
}

fn response(operation: &Value, status: u16) -> &Value {
    let responses = &operation["responses"];
    responses
        .get(status.to_string())
        .unwrap_or(&responses[format!("{}XX", status / 100)])
}

impl Api {
    fn mount<I>(router: Router<(), I>, prefix: &str, title: &str) -> Self {
        let (procedures, types) = router.build().unwrap();
        let doc = export(&types, prefix, title, "1").unwrap();
        let app = Endpoint::new(procedures, |()| ()).mount(prefix);
        Self { app, doc }
    }

    fn mount_with_http<I>(
        router: Router<(), I>,
        http: HttpContext,
        prefix: &str,
        title: &str,
    ) -> Self {
        let plan = http.compile(router.compile().unwrap()).unwrap();
        let doc = export(&plan, prefix, title, "1").unwrap();
        let (routes, _types) = plan.bind();
        let app = Endpoint::new(routes, |()| ()).mount(prefix);
        Self { app, doc }
    }

    fn validator(&self, schema: &Value) -> jsonschema::Validator {
        assert!(!schema.is_null());
        let root = json!({"components": self.doc["components"], "allOf": [schema]});
        jsonschema::draft202012::new(&root).unwrap()
    }

    fn request(&self, path: &str) -> jsonschema::Validator {
        self.validator(json_schema(&self.doc["paths"][path]["post"]["requestBody"]))
    }

    fn reply(&self, operation: &Value, status: u16) -> jsonschema::Validator {
        self.validator(json_schema(response(operation, status)))
    }

    async fn post(&self, path: &str, tenant: &str, body: &Value, status: u16) -> Value {
        assert_eq!(
            self.request(path).is_valid(body),
            status != 400 || tenant != "ok",
            "{body}"
        );
        let mut req = Request::post(path).header("content-type", "application/json");
        if !tenant.is_empty() {
            req = req.header(TENANT_HEADER, tenant);
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        self.call(req, status).await
    }

    async fn get(&self, req: Builder, status: u16) -> Value {
        let uri = req.uri_ref().unwrap();
        let param = parameter(&self.doc["paths"][uri.path()]["get"], "input");
        let raw = rspc_http::parse_query_param(uri.query(), "input");
        if raw.is_none() {
            assert_eq!(param["required"], false);
        }
        let input = serde_json::from_str(raw.as_deref().unwrap_or("null")).unwrap();
        self.validator(json_schema(param)).validate(&input).unwrap();
        self.call(req.body(Body::empty()).unwrap(), status).await
    }

    async fn call(&self, req: Request<Body>, status: u16) -> Value {
        let path = &self.doc["paths"][req.uri().path()];
        let operation = &path[req.method().as_str().to_ascii_lowercase()];
        let res = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), status);
        let schema = response(operation, status);
        let (parts, body) = res.into_parts();
        let bytes = to_bytes(body, 8192).await.unwrap();
        let header = |name: &str| {
            let value = parts.headers[name].to_str().unwrap();
            let header = self.validator(&schema["headers"][name]["schema"]);
            header.validate(&json!(value)).unwrap();
            value
        };
        if parts.headers["content-type"] == "text/event-stream" {
            assert_eq!(status, 200);
            header("Cache-Control");
            header("X-Accel-Buffering");
            return self.validate_stream(schema, &bytes);
        }
        assert_eq!(parts.headers["content-type"], "application/json");
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        let validator = self.validator(json_schema(schema));
        validator.validate(&reply).unwrap();
        if let Some(etag) = reply["fresh"]["etag"].as_str() {
            assert_eq!(header("ETag"), format!("\"{etag}\""));
        }
        reply
    }

    async fn check_errors(&self, path: &str, valid: &Value, bad: &Value, missing: &str) {
        let missing = node_body(missing);
        for (tenant, body, status, tag, code) in [
            ("ok", bad, 400, "failure", "BadInput"),
            ("", valid, 400, "failure", "BadContext"),
            ("denied", valid, 403, "middleware_error", "Denied"),
            ("suspended", valid, 422, "middleware_error", "Suspended"),
            ("invalid", valid, 400, "failure", "BadContext"),
            ("ok", &missing, 422, "error", "Missing"),
            ("internal", valid, 500, "failure", "Internal"),
        ] {
            let value = self.post(path, tenant, body, status).await;
            assert_eq!(value["type"], tag);
            let schema = self.reply(&self.doc["paths"][path]["post"], status);
            assert!(!schema.is_valid(&json!({"type":tag})));
            if tag == "failure" {
                assert_eq!(value["code"], code);
            } else {
                assert_eq!(value["error"]["code"], code);
                assert!(!schema.is_valid(&json!({"type":tag,"error":{"code":"Wrong"}})));
            }
        }
    }
}

#[tokio::test]
async fn post_envelopes_validate_against_the_effective_status_schema() {
    let api = fixture();
    let doc = &api.doc;
    assert_eq!(doc["openapi"], "3.2.0");
    let post = &doc["paths"][PATH]["post"];
    assert_eq!(post["parameters"][0]["name"], TENANT_HEADER);
    assert_eq!(post["parameters"][0]["required"], true);
    let request = api.request(PATH);
    let valid = json!({"input": {"request":"root","children":[{"request":"child"}]}});
    let bare = &valid["input"];
    assert!(!request.is_valid(&json!({"input":{"request":"a","children":[{"result":"b"}]}})));
    assert!(!request.is_valid(&json!({"input":bare, "extra":true})));

    let ok = api.post(PATH, "ok", &valid, 200).await;
    assert_eq!(ok["type"], "ok");
    assert_eq!(ok["data"]["children"][0]["result"], "child");
    let schema = api.reply(post, 200);
    assert!(!schema.is_valid(&json!({"type":"ok"})));
    assert!(!schema.is_valid(&json!({"type":"ok","data":bare})));
    api.check_errors(PATH, &valid, bare, "missing").await;
}

#[tokio::test]
async fn query_json_and_encoded_mutation_path_match_the_mount() {
    let api = fixture();
    let doc = &api.doc;
    let path = &doc["paths"][PATH];
    assert_ne!(path["get"]["operationId"], path["post"]["operationId"]);
    let param = parameter(&path["get"], "input");
    assert_eq!(param["in"], "query");
    assert_eq!(param["required"], true);
    let body = json_schema(&path["post"]["requestBody"]);
    assert_eq!(json_schema(param), &body["properties"]["input"]);
    let reply = api.get(node_get(PATH, "a%2Bb+c"), 200).await;
    assert_eq!(reply["data"]["result"], "a+b c");

    let write = "/api/rpc/write%20%3F";
    let mutation = &doc["paths"][write];
    assert!(mutation.get("get").is_none());
    assert!(mutation["post"]["responses"].get("422").is_none());
    let schema = api.request(write);
    assert!(!schema.is_valid(&json!({"input":null, "maxReads":1})));
    let reply = api.post(write, "", &json!({"input":null}), 200).await;
    assert_eq!(reply, json!({"type":"ok","data":null}));
}

#[tokio::test]
async fn optional_authorization_and_literal_percent_keys() {
    struct Auth;
    impl CallContext for Auth {
        const KEY: &'static str = "auth";
        fn parse(_: &str) -> Result<Self, &'static str> {
            Ok(Self)
        }
    }
    let router = Router::new()
        .then(|_: (), auth: Option<Auth>| async move { Ok::<_, Infallible>(auth.is_some()) })
        .query(
            "100%",
            |auth: bool| async move { Ok::<_, Infallible>(auth) },
        )
        .subscription("events", |_: bool| async {
            Ok::<_, Infallible>(futures_util::stream::empty::<Result<(), Infallible>>())
        });
    // Exporting raw Types without HttpContext must fail for sensitive CallContext.
    let plan = router.compile().unwrap();
    assert!(export(plan.contract(), "/", "Test", "1").is_err());

    let http_plan = HttpContext::new().bearer::<Auth>().compile(plan).unwrap();
    let doc = export(&http_plan, "/", "Test", "1").unwrap();
    let (routes, _types) = http_plan.bind();
    let app = Endpoint::new(routes, |()| ()).mount("/");
    let api = Api { app, doc };
    let doc = &api.doc;
    let post = &doc["paths"]["/100%25"]["post"];
    assert_eq!(post["parameters"], json!([]));
    assert_eq!(post["security"], json!([{"auth":[]}, {}]));
    let events = &doc["paths"]["/events"];
    for method in ["get", "post"] {
        assert_eq!(events[method]["security"], post["security"]);
    }
    let schemes = &doc["components"]["securitySchemes"];
    assert_eq!(schemes["auth"], json!({"type": "http", "scheme": "bearer"}));
    let reply = api.post("/100%25", "", &json!({"input":null}), 200).await;
    assert_eq!(reply["data"], false);
    let events = api.get(Request::get("/events"), 200).await;
    assert_eq!(events, json!([{"type":"done"}]));
}

#[tokio::test]
async fn conditional_results_only_apply_to_queries_with_freshness() {
    let router = Router::new()
        .query("plain", |_: (), n: Option<u32>| async move {
            Ok::<_, String>(n)
        })
        .query("tracked", |_: (), _: rspc::Deps| async {
            Ok::<_, String>(())
        });
    let api = Api::mount(router, "/", "Test");
    let paths = &api.doc["paths"];
    let plain = &paths["/plain"]["get"];
    assert_eq!(parameter(plain, "input")["required"], false);
    let reply = api.get(Request::get("/plain"), 200).await;
    assert_eq!(reply, json!({"type": "ok", "data": null}));
    let cached = json!({"type": "ok", "unchanged": true, "fresh": {"etag": "cached"}});
    assert!(!api.reply(plain, 200).is_valid(&cached));
    let tracked = api.reply(&paths["/tracked"]["get"], 200);
    tracked.validate(&cached).unwrap();
}

#[test]
fn rejects_unsupported_routes_and_shapes() {
    type BadMap = BTreeMap<u32, String>;
    let query = Router::new().query("map", |_: (), _: BadMap| async { Ok::<_, String>(()) });
    let subscription = Router::new().subscription("events", |_: ()| async {
        Ok::<_, String>(futures_util::stream::empty::<Result<BadMap, String>>())
    });
    for (name, router) in [("map", query), ("events", subscription)] {
        let (_, types) = router.build().unwrap();
        assert!(export(&types, "/{tenant}", "Test", "1").is_err());
        let err = export(&types, "/", "Test", "1").unwrap_err().to_string();
        assert!(err.contains(name) && err.contains("non-string"), "{err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node and the test dependencies in tests/consumer"]
async fn generated_consumer() {
    let Api { app, doc } = fixture();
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
