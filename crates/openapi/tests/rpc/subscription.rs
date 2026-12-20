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
        let event_schema = self.validator(item);
        let (tracked_frame, untracked_frame) = if let Some(variants) = item["oneOf"].as_array() {
            assert_eq!(
                variants[0]["properties"]["data"]["contentMediaType"],
                "application/json"
            );
            assert_eq!(
                variants[1]["properties"]["data"]["contentMediaType"],
                "application/json"
            );
            (
                Some(self.validator(&variants[0]["properties"]["data"]["contentSchema"])),
                self.validator(&variants[1]["properties"]["data"]["contentSchema"]),
            )
        } else {
            let data = &item["properties"]["data"];
            assert_eq!(data["contentMediaType"], "application/json");
            (None, self.validator(&data["contentSchema"]))
        };
        let wire = std::str::from_utf8(bytes).unwrap();
        assert!(wire.ends_with("\n\n"));
        let mut frames = Vec::new();
        for block in wire.split_terminator("\n\n") {
            let mut id = None;
            let mut payload = None;
            for line in block.lines().filter(|line| !line.starts_with(':')) {
                if let Some(v) = line.strip_prefix("id: ") {
                    assert!(id.replace(v).is_none());
                } else {
                    assert!(
                        payload
                            .replace(line.strip_prefix("data: ").unwrap())
                            .is_none()
                    );
                }
            }
            let Some(payload) = payload else { continue };
            let event = match id {
                Some(v) => json!({"id": v, "data": payload}),
                None => json!({"data": payload}),
            };
            event_schema.validate(&event).unwrap();
            // Draft 2020-12 treats contentSchema as an annotation. Check decoded JSON explicitly.
            let frame = serde_json::from_str(payload).unwrap();
            if id.is_some() {
                tracked_frame.as_ref().unwrap().validate(&frame).unwrap();
            } else {
                untracked_frame.validate(&frame).unwrap();
            }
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

#[tokio::test]
async fn resumable_subscription_exports_last_event_id_and_tracked_item_schema() {
    use axum::http::Request;
    use rspc::{LastEventId, Router, Tracked};

    async fn feed(
        _: (),
        last: LastEventId,
    ) -> Result<impl Stream<Item = Result<Tracked<String>, Domain>>, Domain> {
        let items = match last.get() {
            None => vec![
                Ok(Tracked::new("1", "one".into())),
                Ok(Tracked::untracked("ephemeral".into())),
            ],
            Some("1") => vec![Ok(Tracked::new("2", "two".into()))],
            Some(_) => return Err(Domain::Missing),
        };
        Ok(stream::iter(items))
    }

    let api = Api::mount(
        Router::new().subscription("chat.feed", feed),
        "/rspc",
        "Chat",
    );
    let op = &api.doc["paths"]["/rspc/chat.feed"];
    for method in ["get", "post"] {
        let header = parameter(&op[method], "Last-Event-ID");
        assert_eq!(header["in"], "header");
        assert_eq!(header["required"], false);
        assert_eq!(header["schema"]["maxLength"], rspc::MAX_EVENT_ID_BYTES);
    }

    // Live GET (fresh + resumed with Last-Event-ID) validates headers, itemSchema & contentSchema.
    assert_eq!(
        api.get(Request::get("/rspc/chat.feed"), 200).await,
        json!([{"type":"ok","data":"one"}, {"type":"ok","data":"ephemeral"}, {"type":"done"}])
    );
    assert_eq!(
        api.get(
            Request::get("/rspc/chat.feed").header("Last-Event-ID", "1"),
            200
        )
        .await,
        json!([{"type":"ok","data":"two"}, {"type":"done"}])
    );

    let item = &op["get"]["responses"]["200"]["content"]["text/event-stream"]["itemSchema"];
    let event_validator = api.validator(item);
    let tracked_frame = api.validator(&item["oneOf"][0]["properties"]["data"]["contentSchema"]);
    assert!(!event_validator.is_valid(&json!({"id": "bad id", "data": "{}"})));
    assert!(!event_validator.is_valid(&json!({"id": "", "data": "{}"})));
    assert!(!tracked_frame.is_valid(&json!({"type": "done"})));
}
