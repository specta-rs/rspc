use axum::{
    body::{Body, to_bytes},
    http::Request,
    response::Response,
};
use futures_util::{Stream, stream};
use rspc::ContextHeader;
use serde_json::{Value, json};

use super::{Domain, Node, Tenant, call, fixture, parameter, request_validator, validator};

const PATH: &str = "/api/rpc/users.events";

pub(super) async fn events(
    _: (),
    node: Node,
) -> Result<impl Stream<Item = Result<Node, Domain>>, Domain> {
    let second = match node.value.as_str() {
        "setup" => return Err(Domain::Missing),
        "stream" => Err(Domain::Missing),
        mode => Ok(Node {
            value: if mode == "oversize" {
                "x".repeat(1024)
            } else {
                "second".into()
            },
            children: vec![],
        }),
    };
    Ok(stream::iter([Ok(node), second]))
}

pub(super) async fn validate_stream(doc: &Value, response: &Value, res: Response) -> Value {
    assert!(response["content"].get("application/json").is_none());
    for name in ["Cache-Control", "X-Accel-Buffering"] {
        validator(doc, &response["headers"][name]["schema"])
            .validate(&json!(res.headers()[name].to_str().unwrap()))
            .unwrap();
    }
    let item = &response["content"]["text/event-stream"]["itemSchema"];
    let data = &item["properties"]["data"];
    assert_eq!(data["contentMediaType"], "application/json");
    let event_schema = validator(doc, item);
    let frame_schema = validator(doc, &data["contentSchema"]);
    let bytes = to_bytes(res.into_body(), 8192).await.unwrap();
    let wire = std::str::from_utf8(&bytes).unwrap();
    assert!(wire.ends_with("\n\n"));
    let mut frames = Vec::new();
    for block in wire.split_terminator("\n\n") {
        // SSE-02 emits exactly one data line per event. Keepalive comments aren't events.
        let mut lines = block.lines().filter(|line| !line.starts_with(':'));
        let Some(line) = lines.next() else { continue };
        let payload = line.strip_prefix("data: ").unwrap();
        assert!(lines.next().is_none());
        event_schema.validate(&json!({"data": payload})).unwrap();
        // Draft 2020-12 treats contentSchema as an annotation. Check decoded JSON explicitly.
        let frame = serde_json::from_str(payload).unwrap();
        frame_schema.validate(&frame).unwrap();
        frames.push(frame);
    }
    Value::Array(frames)
}

fn post(tenant: &str, body: &Value) -> Request<Body> {
    let mut req = Request::post(PATH).header("content-type", "application/json");
    if !tenant.is_empty() {
        req = req.header(Tenant::HEADER, tenant);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn get_and_post_stream_typed_items_then_one_terminal_frame() {
    let (app, doc) = fixture();
    let path = &doc["paths"][PATH];
    let get = &path["get"];
    assert_eq!(get["responses"], path["post"]["responses"]);
    assert_eq!(parameter(get, "input")["required"], true);
    for method in ["get", "post"] {
        let params = &path[method];
        assert_eq!(parameter(params, Tenant::HEADER)["required"], true);
        assert!(
            !params["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "x-rspc-etag")
        );
    }
    let req = Request::get(format!("{PATH}?input=%7B%22request%22%3A%22first%22%7D"))
        .header(Tenant::HEADER, "ok")
        .body(Body::empty())
        .unwrap();
    let expected = json!([
        {"type":"ok", "data":{"result":"first", "children":[]}},
        {"type":"ok", "data":{"result":"second", "children":[]}},
        {"type":"done"}
    ]);
    assert_eq!(call(&app, &doc, req, 200).await, expected);

    let schema = request_validator(&doc, &path["post"]);
    for mode in ["first", "stream", "oversize"] {
        let body = json!({"input": {"request": mode}});
        schema.validate(&body).unwrap();
        let frames = call(&app, &doc, post("ok", &body), 200).await;
        if mode == "first" {
            assert_eq!(frames, expected);
        } else {
            assert_eq!(frames.as_array().unwrap().len(), 2);
            assert_eq!(frames[0]["data"]["result"], mode);
            if mode == "stream" {
                assert_eq!(
                    frames[1],
                    json!({"type":"error","error":{"code":"Missing"}})
                );
            } else {
                assert_eq!(frames[1]["type"], "failure");
                assert_eq!(frames[1]["code"], "Internal");
            }
        }
    }
}

#[tokio::test]
async fn setup_errors_are_json_before_the_stream_opens() {
    let (app, doc) = fixture();
    let request = request_validator(&doc, &doc["paths"][PATH]["post"]);
    let valid = json!({"input":{"request":"first"}});
    let get = Request::get(format!("{PATH}?input=%7B%22request%22%3A%22setup%22%7D"))
        .header(Tenant::HEADER, "ok")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        call(&app, &doc, get, 422).await,
        json!({"type":"error","error":{"code":"Missing"}})
    );
    for (tenant, body, status, kind, code) in [
        ("ok", json!({"input":null}), 400, "failure", "BadInput"),
        ("", valid.clone(), 401, "failure", "ContextHeader"),
        ("denied", valid.clone(), 403, "middleware_error", "Denied"),
        ("invalid", valid.clone(), 422, "failure", "ContextHeader"),
        (
            "suspended",
            valid.clone(),
            422,
            "middleware_error",
            "Suspended",
        ),
        (
            "ok",
            json!({"input":{"request":"setup"}}),
            422,
            "error",
            "Missing",
        ),
        ("internal", valid, 500, "failure", "Internal"),
    ] {
        assert_eq!(request.is_valid(&body), status != 400);
        let reply = call(&app, &doc, post(tenant, &body), status).await;
        assert_eq!(reply["type"], kind);
        let error = if kind == "failure" {
            &reply
        } else {
            &reply["error"]
        };
        assert_eq!(error["code"], code);
    }
}

#[test]
fn event_and_frame_schemas_distinguish_stream_and_setup_payloads() {
    let (_, doc) = fixture();
    let operation = &doc["paths"][PATH]["post"];
    let request = request_validator(&doc, operation);
    for (name, value) in [
        ("refresh", json!([])),
        ("maxReads", json!(1)),
        ("timeoutMs", json!(1)),
    ] {
        assert!(!request.is_valid(&json!({"input": {"request": "first"}, (name): value})));
    }
    let item = &operation["responses"]["200"]["content"]["text/event-stream"]["itemSchema"];
    let event = validator(&doc, item);
    assert!(!event.is_valid(&json!({})));
    assert!(!event.is_valid(&json!({"data": {"type":"done"}})));
    for (field, value) in [
        ("id", json!("1")),
        ("event", json!("message")),
        ("retry", json!(1)),
    ] {
        assert!(!event.is_valid(&json!({"data": "{}", (field): value})));
    }
    let frame = validator(&doc, &item["properties"]["data"]["contentSchema"]);
    frame
        .validate(&json!({"type":"middleware_error","error":{"code":"Denied"}}))
        .unwrap();
    frame
        .validate(&json!({"type":"failure","code":"Unavailable","message":"shutting down"}))
        .unwrap();
    for invalid in [
        json!({"type":"ok","data":{"request":"wrong","children":[]}}),
        json!({"type":"done","data":null}),
        json!({"type":"middleware_error","error":{"code":"Missing"}}),
        json!({"type":"error","error":{"code":"Denied"}}),
        json!({"type":"failure","code":"Timeout","message":"timeout"}),
        json!({"type":"failure","code":"BadInput","message":"bad input"}),
    ] {
        assert!(!frame.is_valid(&invalid), "{invalid}");
    }
}
