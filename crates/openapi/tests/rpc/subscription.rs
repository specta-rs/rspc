use futures_util::{Stream, stream};
use rspc::ContextHeader;
use serde_json::{Value, json};

use super::{Api, Domain, Node, Tenant, fixture, node_body, node_get, parameter};

const PATH: &str = "/api/rpc/users.events";

pub(super) async fn events(
    _: (),
    node: Node,
) -> Result<impl Stream<Item = Result<Node, Domain>>, Domain> {
    let second = match node.value.as_str() {
        "setup" => return Err(Domain::Missing),
        "stream" => Err(Domain::Missing),
        "oversize" => Ok("x".repeat(1024)),
        _ => Ok("second".into()),
    }
    .map(|value| Node {
        value,
        children: vec![],
    });
    Ok(stream::iter([Ok(node), second]))
}

fn missing() -> Value {
    json!({"type":"error","error":{"code":"Missing"}})
}

impl Api {
    pub(super) fn validate_stream(&self, response: &Value, bytes: &[u8]) -> Value {
        assert!(response["content"].get("application/json").is_none());
        let item = &response["content"]["text/event-stream"]["itemSchema"];
        let data = &item["properties"]["data"];
        assert_eq!(data["contentMediaType"], "application/json");
        let event_schema = self.validator(item);
        let frame_schema = self.validator(&data["contentSchema"]);
        let wire = std::str::from_utf8(bytes).unwrap();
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
}

#[tokio::test]
async fn get_and_post_stream_typed_items_then_one_terminal_frame() {
    let api = fixture();
    let path = &api.doc["paths"][PATH];
    let get = &path["get"];
    assert_eq!(get["responses"], path["post"]["responses"]);
    assert_eq!(parameter(get, "input")["required"], true);
    for method in ["get", "post"] {
        let params = &path[method];
        assert_eq!(parameter(params, Tenant::HEADER)["required"], true);
        let parameters = params["parameters"].as_array().unwrap();
        assert!(!parameters.iter().any(|p| p["name"] == "x-rspc-etag"));
    }
    let expected = json!([
        {"type":"ok", "data":{"result":"first", "children":[]}},
        {"type":"ok", "data":{"result":"second", "children":[]}},
        {"type":"done"}
    ]);
    assert_eq!(api.get(node_get(PATH, "first"), 200).await, expected);
    let first = api.post(PATH, "ok", &node_body("first"), 200).await;
    assert_eq!(first, expected);
    for mode in ["stream", "oversize"] {
        let frames = api.post(PATH, "ok", &node_body(mode), 200).await;
        assert_eq!(frames.as_array().unwrap().len(), 2);
        assert_eq!(frames[0]["data"]["result"], mode);
        if mode == "stream" {
            assert_eq!(frames[1], missing());
        } else {
            assert_eq!(frames[1]["type"], "failure");
            assert_eq!(frames[1]["code"], "Internal");
        }
    }
}

#[tokio::test]
async fn setup_errors_are_json_before_the_stream_opens() {
    let api = fixture();
    let reply = api.get(node_get(PATH, "setup"), 422).await;
    assert_eq!(reply, missing());
    api.check_errors(PATH, &node_body("first"), &json!({"input":null}), "setup")
        .await;
}

#[test]
fn event_and_frame_schemas_distinguish_stream_and_setup_payloads() {
    let api = fixture();
    let operation = &api.doc["paths"][PATH]["post"];
    let request = api.request(PATH);
    for (name, value) in [
        ("refresh", json!([])),
        ("maxReads", json!(1)),
        ("timeoutMs", json!(1)),
    ] {
        let mut body = node_body("first");
        body[name] = value;
        assert!(!request.is_valid(&body), "{body}");
    }
    let item = &operation["responses"]["200"]["content"]["text/event-stream"]["itemSchema"];
    let event = api.validator(item);
    for invalid in [
        json!({}),
        json!({"data": {"type":"done"}}),
        json!({"data": "{}", "id": "1"}),
        json!({"data": "{}", "event": "message"}),
        json!({"data": "{}", "retry": 1}),
    ] {
        assert!(!event.is_valid(&invalid), "{invalid}");
    }
    let frame = api.validator(&item["properties"]["data"]["contentSchema"]);
    for valid in [
        json!({"type":"middleware_error","error":{"code":"Denied"}}),
        json!({"type":"failure","code":"Unavailable","message":"shutting down"}),
    ] {
        frame.validate(&valid).unwrap();
    }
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
