use std::{sync::Arc, time::Duration};

use axum::{body::Body, http::Request};
use rspc::{
    Deps, Freshness, Router, Tag, freshness::InMemoryChangeLog, middleware::Layer, mutation, query,
};
use rspc_axum::{Endpoint, SingleFlight};
use rspc_openapi::export;
use serde_json::{Value, json};

use super::{Access, Domain, call, parameter, request_validator, response_validator, validator};

#[derive(Tag)]
enum Items {
    All,
}

type Context = Arc<InMemoryChangeLog>;

async fn commit(log: Context, fail: bool, deps: Deps) -> Result<(), Domain> {
    let event = log
        .record_sync(
            deps.scope().unwrap(),
            vec![Items::All.canonical_key()],
            vec![],
        )
        .unwrap();
    deps.mark_committed(event);
    if fail { Err(Domain::Missing) } else { Ok(()) }
}

struct Api {
    app: axum::Router,
    doc: Value,
}

impl Api {
    fn new() -> Self {
        let log = Arc::new(InMemoryChangeLog::new());
        let (procedures, types) = Router::new()
            .freshness(Freshness::with_changelog(log.clone()))
            .single_flight(true)
            .query("count", |_: Context, deps: Deps| async move {
                deps.read(Items::All);
                deps.max_age(Duration::from_secs(30));
                Ok::<_, String>(2u32)
            })
            .procedure(
                "page",
                query(|_: Context, cursor: u32| async move { Ok::<_, String>(cursor) })
                    .reads([Items::All])
                    .next_page(|cursor, _| cursor.checked_add(1)),
            )
            .mutation("write", |_: Context, deps: Deps| async move {
                deps.write(Items::All);
                Ok::<_, String>(())
            })
            .mutation("evict", |_: Context, deps: Deps| async move {
                deps.evict(Items::All);
                Ok::<_, String>(())
            })
            .procedure(
                "commit",
                mutation(commit).with(Layer::<Context, Context, (), Access>::around(
                    |ctx, _, _, next| async move {
                        next.exec(ctx).await?;
                        Err(Access::Suspended.into())
                    },
                )),
            )
            .procedure(
                "oversize",
                mutation(|log: Context, fail: bool, deps: Deps| async move {
                    commit(log, fail, deps).await?;
                    Ok::<_, Domain>("x".repeat(256))
                })
                .response_limit(Some(128)),
            )
            .subscription("events", |_: Context| async {
                Ok::<_, String>(futures_util::stream::empty::<Result<(), String>>())
            })
            .build()
            .unwrap();
        let doc = export(&types, "/rpc", "Items", "1").unwrap();
        let app = Endpoint::new(procedures, move |()| log.clone())
            .single_flight(
                SingleFlight::new()
                    .max_reads(8)
                    .timeout(Duration::from_secs(5)),
            )
            .mount("/rpc");
        Self { app, doc }
    }

    async fn post(&self, path: &str, body: Value, status: u16) -> Value {
        let post = &self.doc["paths"][path]["post"];
        request_validator(&self.doc, post).validate(&body).unwrap();
        let request = Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        call(&self.app, &self.doc, request, status).await
    }
}

#[tokio::test]
async fn unit_get_and_conditional_query_on_a_mixed_router() {
    let api = Api::new();
    let paths = &api.doc["paths"];
    let events = &paths["/rpc/events"]["get"]["responses"]["200"]["content"];
    assert!(events["text/event-stream"]["itemSchema"].is_object());
    let get = &paths["/rpc/count"]["get"];
    assert_eq!(
        parameter(&paths["/rpc/page"]["get"], "input")["required"],
        true
    );
    let header = parameter(get, "x-rspc-etag");
    assert_eq!(header["in"], "header");
    assert_eq!(header["required"], false);

    let schema = response_validator(&api.doc, get, 200);
    let req = Request::get("/rpc/count").body(Body::empty()).unwrap();
    let first = call(&api.app, &api.doc, req, 200).await;
    assert_eq!(first["data"], 2);
    assert_eq!(first["fresh"]["maxAgeMs"], 30_000);
    let etag = &first["fresh"]["etag"];
    validator(&api.doc, &header["schema"])
        .validate(etag)
        .unwrap();
    let conditional = Request::get("/rpc/count")
        .header("x-rspc-etag", etag.as_str().unwrap())
        .body(Body::empty())
        .unwrap();
    let cached = call(&api.app, &api.doc, conditional, 200).await;
    assert_eq!(
        cached,
        json!({"type": "ok", "unchanged": true, "fresh": first["fresh"]})
    );
    for invalid in [
        json!({"type": "ok", "unchanged": true}),
        json!({"type": "ok", "unchanged": true, "fresh": {}}),
        json!({"type": "ok", "unchanged": false, "fresh": first["fresh"]}),
        json!({"type": "ok", "unchanged": true, "fresh": first["fresh"], "data": 2}),
    ] {
        assert!(!schema.is_valid(&invalid), "{invalid}");
    }
}

#[tokio::test]
async fn write_and_eviction_receipts_and_single_flight_pages() {
    let api = Api::new();
    let count = api.post("/rpc/count", json!({"input": null}), 200).await;
    let page = api.post("/rpc/page", json!({"input": 1}), 200).await;
    let body = json!({
        "input": null, "maxReads": 4, "timeoutMs": 5000,
        "refresh": [
            {"path": ["count"], "input": null, "tags": count["fresh"]["tags"], "etag": count["fresh"]["etag"]},
            {"path": ["page"], "input": 1, "tags": page["fresh"]["tags"], "pages": 2, "etags": [page["fresh"]["etag"], null]},
            {"path": ["page"], "input": 3, "etag": null, "pages": null}
        ]
    });
    let written = api.post("/rpc/write", body, 200).await;
    assert_eq!(written["change"]["tags"], count["fresh"]["tags"]);
    assert!(written["change"].get("evict").is_none());
    let entries = written["refreshed"].as_array().unwrap();
    let entry = |index: u32| entries.iter().find(|item| item["index"] == index).unwrap();
    assert_eq!(entry(0)["unchanged"], true);
    assert_eq!(entry(1)["pages"][0]["unchanged"], true);
    assert_eq!(entry(1)["pages"][1]["data"], 2);
    assert_eq!(entry(2)["data"], 3);

    let evicted = api.post("/rpc/evict", json!({"input": null}), 200).await;
    assert_eq!(evicted["change"]["evict"], written["change"]["tags"]);
    assert!(evicted["change"].get("tags").is_none());
}

#[tokio::test]
async fn committed_receipts_survive_domain_middleware_and_response_limit_errors() {
    let api = Api::new();
    for (path, fail, status, kind) in [
        ("/rpc/commit", true, 422, "error"),
        ("/rpc/commit", false, 422, "middleware_error"),
        ("/rpc/oversize", false, 500, "failure"),
    ] {
        let mut reply = api.post(path, json!({"input": fail}), status).await;
        assert_eq!(reply["type"], kind);
        assert_eq!(reply["change"]["tags"], json!([Items::All.canonical_key()]));
        assert!(reply["change"]["rev"].is_string());
        assert!(reply.get("refreshed").is_none());
        // An open envelope that merely ignores the receipt would also validate the happy case.
        let schema = response_validator(&api.doc, &api.doc["paths"][path]["post"], status);
        reply["change"]["tags"] = json!([42]);
        assert!(!schema.is_valid(&reply));
    }
}

#[test]
fn malformed_offers_receipts_and_inline_results_are_rejected() {
    let api = Api::new();
    let post = &api.doc["paths"]["/rpc/write"]["post"];
    let request = request_validator(&api.doc, post);
    for offer in [
        json!({"path": ["count"]}),
        json!({"path": [""], "input": null}),
        json!({"path": ["count"], "input": null, "unknown": true}),
        json!({"path": ["count"], "input": null, "tags": [null]}),
        json!({"path": ["count"], "input": null, "etag": 0}),
        json!({"path": ["page"], "input": 1, "pages": 0}),
        json!({"path": ["page"], "input": 1, "pages": 2, "etags": [1]}),
    ] {
        assert!(
            !request.is_valid(&json!({"input": null, "refresh": [offer]})),
            "{offer}"
        );
    }
    let response = response_validator(&api.doc, post, 200);
    let change = json!({"tags": ["items"], "evict": ["detail"]});
    assert!(response.is_valid(&json!({"type": "ok", "data": null, "change": change})));
    for change in [json!({}), json!({"tags": []}), json!({"evict": "x"})] {
        assert!(!response.is_valid(&json!({"type": "ok", "data": null, "change": change})));
    }
    for slot in [
        json!({"index": 0}),
        json!({"index": 0, "data": null, "unchanged": true}),
        json!({"index": 0, "pages": [{"data": 1}]}),
        json!({"index": 0, "pages": [{"etag": "x", "unchanged": false}]}),
    ] {
        assert!(
            !response.is_valid(
                &json!({"type": "ok", "data": null, "change": change, "refreshed": [slot]})
            )
        );
    }
}
