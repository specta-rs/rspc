#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use axum::{
    Router as AxumRouter,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use rspc::{
    Deps, Error, Freshness, FreshnessScope, ProcedureError, ResolverError, Router, Tag,
    freshness::{
        ChangeEvent, ChangeLog, ChangeLogError, InMemoryChangeLog, ReplayResult, change_feed,
    },
    mutation, query,
};
use rspc_axum::{Endpoint, SingleFlight};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;
use tower::ServiceExt;

#[derive(Tag)]
enum TodoTag {
    #[tag(all)]
    All,
    Id(u32),
    Bucket(bool),
}

#[derive(Tag)]
enum AppTag {
    Todos(TodoTag),
    Item(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
struct Todo {
    id: u32,
    done: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
struct PageInput {
    cursor: Option<usize>,
    limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
struct TodoPage {
    items: Vec<Todo>,
    next_cursor: Option<usize>,
}

#[derive(Clone)]
struct AppCtx {
    tenant: String,
    todos: Arc<RwLock<Vec<Todo>>>,
}

fn sample_todos(n: u32) -> Arc<RwLock<Vec<Todo>>> {
    Arc::new(RwLock::new(
        (1..=n).map(|id| Todo { id, done: false }).collect(),
    ))
}

async fn get_todo(ctx: AppCtx, id: u32, deps: Deps) -> Result<Todo, String> {
    deps.read(AppTag::Todos(TodoTag::Id(id)));
    ctx.todos
        .read()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .ok_or_else(|| "not found".into())
}

fn page(all: &[Todo], input: PageInput) -> TodoPage {
    let start = input.cursor.unwrap_or(0);
    let end = (start + input.limit).min(all.len());
    TodoPage {
        items: all.get(start..end).unwrap_or_default().to_vec(),
        next_cursor: (end < all.len()).then_some(end),
    }
}

fn next_page(input: &PageInput, page: &TodoPage) -> Option<PageInput> {
    page.next_cursor.map(|cursor| PageInput {
        cursor: Some(cursor),
        ..input.clone()
    })
}

fn todo_router(freshness: Freshness) -> Router<AppCtx> {
    Router::new()
        .freshness(freshness)
        .freshness_scope(|ctx: &AppCtx| FreshnessScope::new(format!("tenant:{}", ctx.tenant)).ok())
}

fn paginated_todos(freshness: Freshness) -> Router<AppCtx> {
    todo_router(freshness)
        .single_flight(true)
        .procedure(
            "todos.count",
            query(count_todos).reads([AppTag::Todos(TodoTag::All)]),
        )
        .procedure(
            "todos.list",
            query(|ctx: AppCtx, input: PageInput| async move {
                Ok::<_, String>(page(&ctx.todos.read().unwrap(), input))
            })
            .reads([AppTag::Todos(TodoTag::All)])
            .next_page(next_page),
        )
}

async fn count_todos(ctx: AppCtx) -> Result<usize, String> {
    Ok(ctx.todos.read().unwrap().len())
}

async fn complete_todo(ctx: AppCtx, id: u32, deps: Deps) -> Result<Todo, String> {
    let mut todos = ctx.todos.write().unwrap();
    let todo = todos
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or_else(|| "not found".to_owned())?;
    todo.done = true;
    deps.write_all([
        AppTag::Todos(TodoTag::Id(id)),
        AppTag::Todos(TodoTag::Bucket(true)),
        AppTag::Todos(TodoTag::Bucket(false)),
    ]);
    Ok(todo.clone())
}

async fn send(
    app: &AxumRouter,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> axum::response::Response {
    let mut builder = Request::builder().method(method).uri(uri);
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    let body = match body {
        Some(json) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(json)
        }
        None => Body::empty(),
    };
    app.clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap()
}

async fn read_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get_json(app: &AxumRouter, uri: &str, headers: &[(&str, &str)]) -> Value {
    read_json(send(app, "GET", uri, headers, None).await).await
}

async fn post_json(app: &AxumRouter, uri: &str, payload: Value, headers: &[(&str, &str)]) -> Value {
    read_json(send(app, "POST", uri, headers, Some(payload.to_string())).await).await
}

async fn next_sse<S, B, E>(stream: &mut S) -> String
where
    S: futures_core::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Debug,
{
    let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    std::str::from_utf8(chunk.as_ref()).unwrap().to_owned()
}

#[tokio::test]
async fn conditional_x_rspc_etag_and_infinite_cursor_chained_sfm() {
    let todos = sample_todos(6);
    let log = Arc::new(InMemoryChangeLog::new());
    let (procedures, _) = paginated_todos(Freshness::with_changelog(Arc::clone(&log)))
        .query("todos.get", get_todo)
        .mutation("todos.complete", complete_todo)
        .build()
        .unwrap();

    let app = Endpoint::new(procedures, move |()| AppCtx {
        tenant: "t1".into(),
        todos: Arc::clone(&todos),
    })
    .single_flight(
        SingleFlight::new()
            .max_reads(8)
            .max_infinite_pages(3)
            .timeout(Duration::from_secs(2)),
    )
    .mount("/rpc");

    // 1. Fetch count + verify ETag header & conditional X-Rspc-Etag unchanged response.
    let count_resp = send(&app, "GET", "/rpc/todos.count", &[], None).await;
    assert_eq!(count_resp.status(), StatusCode::OK);
    let count_etag_hdr = count_resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let count_body = read_json(count_resp).await;
    assert_eq!(count_body["data"], json!(6));
    let count_etag = count_body["fresh"]["etag"].as_str().unwrap().to_owned();
    assert_eq!(count_etag_hdr, format!("\"{count_etag}\""));

    let cond_body = get_json(&app, "/rpc/todos.count", &[("x-rspc-etag", &count_etag)]).await;
    assert_eq!(cond_body["unchanged"], json!(true));
    assert!(cond_body.get("data").is_none());
    assert_eq!(cond_body["fresh"]["etag"], json!(count_etag));

    // Plain `If-None-Match` on GET must NOT return non-RFC `200 { unchanged: true }`.
    let inm_get = get_json(
        &app,
        "/rpc/todos.count",
        &[("if-none-match", &format!("\"{count_etag}\""))],
    )
    .await;
    assert!(inm_get.get("unchanged").is_none() && inm_get["data"] == json!(6));

    // 2. Fetch 3 pages to collect their ETags.
    let mut page_etags = Vec::new();
    let mut cursor: Option<usize> = None;
    for _ in 0..3 {
        let body = post_json(
            &app,
            "/rpc/todos.list",
            json!({ "input": PageInput { cursor, limit: 2 } }),
            &[],
        )
        .await;
        page_etags.push(body["fresh"]["etag"].as_str().unwrap().to_owned());
        cursor = body["data"]["next_cursor"].as_u64().map(|n| n as usize);
    }

    // 3. Complete todo #3 (only page 1 changes; pages 0 & 2 and todos.count stay unchanged!).
    let mut_body = post_json(
        &app,
        "/rpc/todos.complete",
        json!({
            "input": 3,
            "refresh": [
                { "path": ["todos.count"], "input": null, "etag": count_etag, "tags": ["AppTag/Todos"] },
                { "path": ["todos.list"], "input": { "cursor": null, "limit": 2 }, "pages": 3, "etags": page_etags, "tags": ["AppTag/Todos"] }
            ]
        }),
        &[],
    )
    .await;
    assert_eq!(mut_body["data"], json!({"id": 3, "done": true}));
    assert!(mut_body["change"]["rev"].as_str().unwrap().ends_with(":1"));

    let refreshed = mut_body["refreshed"].as_array().unwrap();
    assert_eq!(refreshed.len(), 2);
    let count_slot = refreshed.iter().find(|r| r["index"] == 0).unwrap();
    assert_eq!(count_slot["unchanged"], json!(true));
    assert!(count_slot.get("data").is_none());

    let pages = refreshed.iter().find(|r| r["index"] == 1).unwrap()["pages"]
        .as_array()
        .unwrap();
    assert_eq!(pages.len(), 3);
    assert_eq!(pages[0]["unchanged"], json!(true));
    assert!(pages[0].get("data").is_none());
    assert!(pages[1].get("unchanged").is_none());
    assert_eq!(
        pages[1]["data"]["items"],
        json!([{"id": 3, "done": true}, {"id": 4, "done": false}])
    );
    assert_eq!(pages[2]["unchanged"], json!(true));
    assert!(pages[2].get("data").is_none());
}

#[tokio::test]
async fn in_router_change_feed_replay_resync_and_shutdown() {
    #[derive(Serialize, Type)]
    struct ForbiddenTenant;
    impl Error for ForbiddenTenant {
        fn http_status(&self) -> u16 {
            403
        }
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::from_value(self).into()
        }
    }

    let todos = sample_todos(1);
    let log = Arc::new(InMemoryChangeLog::new().max_events_per_scope(2));
    let (procedures, _) = Router::<AppCtx>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&log)))
        .then(|ctx: AppCtx| async move {
            if ctx.tenant == "guest" {
                return Err(ForbiddenTenant);
            }
            Ok(ctx)
        })
        .freshness_scope(|ctx: &AppCtx| FreshnessScope::new(format!("tenant:{}", ctx.tenant)).ok())
        .procedure("changes", change_feed())
        .query("todos.get", get_todo)
        .mutation("todos.complete", complete_todo)
        .build()
        .unwrap();

    let todos_clone = Arc::clone(&todos);
    let (app, shutdown) = Endpoint::new(procedures, move |headers: HeaderMap| AppCtx {
        tenant: headers
            .get("x-tenant")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("guest")
            .to_owned(),
        todos: Arc::clone(&todos_clone),
    })
    .mount_with_shutdown("/rpc");

    let acme = [("x-tenant", "acme")];
    // 1. Router middleware rejects unauthorized tenant with 403 JSON before opening SSE.
    let denied = send(&app, "GET", "/rpc/changes", &[], None).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        denied.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );

    // 2. Live SSE receives `ready` (with `id:` & `Vary: Last-Event-ID`), then live `change`.
    let sse_resp = send(&app, "GET", "/rpc/changes", &acme, None).await;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        sse_resp.headers().get(header::VARY).unwrap(),
        "Last-Event-ID"
    );
    let mut stream = sse_resp.into_body().into_data_stream();
    let ready_frame = next_sse(&mut stream).await;
    assert!(ready_frame.contains(r#""type":"ready""#) && ready_frame.contains("id: "));
    let head0 = log.head_sync("tenant:acme");

    let _ = post_json(&app, "/rpc/todos.complete", json!({ "input": 1 }), &acme).await;
    let change_text = next_sse(&mut stream).await;
    assert!(
        change_text.contains(r#""type":"change""#) && change_text.contains("AppTag/Todos/Id/1")
    );

    // 3. Reconnect with Last-Event-ID replays missed event + ready.
    let replay = send(
        &app,
        "GET",
        "/rpc/changes",
        &[("x-tenant", "acme"), ("last-event-id", &head0)],
        None,
    )
    .await;
    let mut replay_stream = replay.into_body().into_data_stream();
    let collected = format!(
        "{}{}",
        next_sse(&mut replay_stream).await,
        next_sse(&mut replay_stream).await
    );
    assert!(collected.contains(r#""type":"change""#) && collected.contains(r#""type":"ready""#));

    // 4. Overflow ring buffer (cap 2) -> reconnect from head0 yields `resync`.
    log.publish("tenant:acme", [AppTag::Todos(TodoTag::Id(2))]);
    log.publish("tenant:acme", [AppTag::Todos(TodoTag::Id(3))]);
    let resync = send(
        &app,
        "GET",
        "/rpc/changes",
        &[("x-tenant", "acme"), ("last-event-id", &head0)],
        None,
    )
    .await;
    assert!(
        next_sse(&mut resync.into_body().into_data_stream())
            .await
            .contains(r#""type":"resync""#)
    );

    // 5. Shutdown sends terminal Unavailable frame, ends open SSE cleanly at EOF, and rejects new connections with 503.
    shutdown.begin_shutdown();
    let term = next_sse(&mut stream).await;
    assert!(term.contains(r#""code":"Unavailable""#));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        send(&app, "GET", "/rpc/changes", &acme, None)
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn x_rspc_etag_eviction_dominates_hints_and_infinite_page_and_read_budgets() {
    let todos = sample_todos(6);
    async fn read_item(_: AppCtx) -> Result<String, String> {
        Ok("cached-item".into())
    }
    async fn delete_with_hint(_: AppCtx) -> Result<(), String> {
        Ok(())
    }

    let (procedures, _) = paginated_todos(Freshness::in_memory())
        .procedure(
            "todos.complete",
            mutation(complete_todo).writes([AppTag::Todos(TodoTag::All)]),
        )
        .procedure("item.get", query(read_item).reads([AppTag::Item(1)]))
        .procedure(
            "item.delete",
            mutation(delete_with_hint)
                .writes([AppTag::Item(1)])
                .evicts([AppTag::Item(1)]),
        )
        .build()
        .unwrap();

    let app = Endpoint::new(procedures, move |()| AppCtx {
        tenant: "t1".into(),
        todos: Arc::clone(&todos),
    })
    .single_flight(SingleFlight::new().max_reads(8).max_infinite_pages(2))
    .mount("/rpc");

    // 1. X-Rspc-Etag works on GET & POST; If-None-Match never triggers 200 { unchanged: true }.
    let etag = get_json(&app, "/rpc/todos.count", &[]).await["fresh"]["etag"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        get_json(&app, "/rpc/todos.count", &[("x-rspc-etag", &etag)]).await["unchanged"],
        json!(true)
    );
    assert_eq!(
        post_json(
            &app,
            "/rpc/todos.count",
            json!({ "input": null }),
            &[("x-rspc-etag", &etag)]
        )
        .await["unchanged"],
        json!(true)
    );
    let post_inm = post_json(
        &app,
        "/rpc/todos.count",
        json!({ "input": null }),
        &[("if-none-match", &format!("\"{etag}\""))],
    )
    .await;
    assert!(post_inm.get("unchanged").is_none() && post_inm["data"] == json!(6));

    // 2. Eviction dominates write tag: never inline-refreshed.
    let del_body = post_json(
        &app,
        "/rpc/item.delete",
        json!({ "input": null, "refresh": [{ "path": ["item.get"], "input": null, "tags": ["AppTag/Item/1"] }] }),
        &[],
    )
    .await;
    assert!(del_body.get("refreshed").is_none());

    // 3. Infinite SFM requesting pages > max_infinite_pages is refused, not truncated.
    let trunc_body = post_json(
        &app,
        "/rpc/todos.complete",
        json!({ "input": 1, "refresh": [{ "path": ["todos.list"], "input": { "cursor": null, "limit": 2 }, "pages": 3, "tags": ["AppTag/Todos"] }] }),
        &[],
    )
    .await;
    assert!(trunc_body.get("refreshed").is_none());

    // 4. P1 regression: maxReads=1 must NOT allow a 2-page infinite offer to execute 2 queries.
    let budget_body = post_json(
        &app,
        "/rpc/todos.complete",
        json!({
            "input": 2,
            "maxReads": 1,
            "refresh": [
                { "path": ["todos.list"], "input": { "cursor": null, "limit": 2 }, "pages": 2, "tags": ["AppTag/Todos"] },
                { "path": ["todos.count"], "input": null, "tags": ["AppTag/Todos"] }
            ]
        }),
        &[],
    )
    .await;
    let refreshed = budget_body["refreshed"].as_array().unwrap();
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0]["index"], json!(1));
}

#[tokio::test]
async fn sse_overflow_resync_and_faulty_changelog_handling() {
    let log = Arc::new(InMemoryChangeLog::new().max_events_per_scope(512));
    let (procedures, _) = Router::<()>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&log)))
        .freshness_scope(|_| FreshnessScope::new("tenant:acme").ok())
        .procedure("changes", change_feed())
        .build()
        .unwrap();
    let app = Endpoint::new(procedures, |()| ()).mount("/rpc");

    // 1. Overflow 256-slot feed queue -> next frame is `resync` carrying fresh head :300.
    let mut stream = send(&app, "GET", "/rpc/changes", &[], None)
        .await
        .into_body()
        .into_data_stream();
    assert!(next_sse(&mut stream).await.contains(r#""type":"ready""#));
    for i in 1..=300u32 {
        log.publish("tenant:acme", [AppTag::Todos(TodoTag::Id(i))]);
    }
    let expected_head = log.head_sync("tenant:acme");
    let resync_text = next_sse(&mut stream).await;
    assert!(resync_text.contains(r#""type":"resync""#) && resync_text.contains(&expected_head));

    // 2. Non-contiguous gap & epoch switch on custom ChangeLog emit `resync`.
    use rspc_procedure::freshness::{ChangeListener, SubscriptionGuard};
    struct FaultyChangeLog(Arc<std::sync::Mutex<Vec<ChangeListener>>>);
    impl FaultyChangeLog {
        fn inject(&self, ev: ChangeEvent) {
            for l in self.0.lock().unwrap().iter() {
                let _ = l(ev.clone());
            }
        }
    }
    impl ChangeLog for FaultyChangeLog {
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            Ok("ep1:0".to_owned())
        }
        async fn record(
            &self,
            _: &str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            Ok(None)
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            Ok(ReplayResult::Events(Vec::new()))
        }
        fn subscribe(&self, _: &str, listener: ChangeListener) -> SubscriptionGuard {
            self.0.lock().unwrap().push(listener);
            SubscriptionGuard::new(|| {})
        }
    }

    let faulty = Arc::new(FaultyChangeLog(Arc::new(std::sync::Mutex::new(Vec::new()))));
    let (faulty_procs, _) = Router::<()>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&faulty)))
        .freshness_scope(|_| Some(FreshnessScope::shared()))
        .procedure("changes", change_feed())
        .build()
        .unwrap();
    let faulty_app = Endpoint::new(faulty_procs, |()| ()).mount("/rpc");
    let mut fstream = send(&faulty_app, "GET", "/rpc/changes", &[], None)
        .await
        .into_body()
        .into_data_stream();
    assert!(next_sse(&mut fstream).await.contains(r#""type":"ready""#));

    faulty.inject(ChangeEvent {
        scope: Some("default".into()),
        from: Some("ep1:2".into()),
        rev: Some("ep1:3".into()),
        tags: vec!["Todo".into()],
        evict: vec![],
    });
    let s1 = next_sse(&mut fstream).await;
    assert!(s1.contains(r#""type":"resync""#) && s1.contains("ep1:3"));

    faulty.inject(ChangeEvent {
        scope: Some("default".into()),
        from: Some("ep2:0".into()),
        rev: Some("ep2:1".into()),
        tags: vec!["Todo".into()],
        evict: vec![],
    });
    let s2 = next_sse(&mut fstream).await;
    assert!(s2.contains(r#""type":"resync""#) && s2.contains("ep2:1"));

    // 3. P1 regression: slow ChangeLog::head respects unary AND subscription setup timeout,
    // and panicking scope extractor is caught and converted to 500 Internal.
    struct SlowHeadLog;
    impl ChangeLog for SlowHeadLog {
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            std::future::pending().await
        }
        async fn record(
            &self,
            _: &str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            Ok(None)
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            Ok(ReplayResult::Events(Vec::new()))
        }
        fn subscribe(&self, _: &str, _: ChangeListener) -> SubscriptionGuard {
            SubscriptionGuard::noop()
        }
    }

    async fn ping(_: ()) -> Result<u32, String> {
        Ok(1)
    }
    let (slow_procs, _) = Router::<()>::new()
        .freshness(Freshness::with_changelog(Arc::new(SlowHeadLog)))
        .freshness_scope(|_| Some(FreshnessScope::shared()))
        .procedure("changes", change_feed())
        .query("ping", ping)
        .build()
        .unwrap();
    let slow_app = Endpoint::new(slow_procs, |()| ())
        .timeout(Some(Duration::from_millis(30)))
        .subscription_setup_timeout(Duration::from_millis(30))
        .mount("/rpc");
    let timeout_resp = send(&slow_app, "GET", "/rpc/ping", &[], None).await;
    assert_eq!(timeout_resp.status(), StatusCode::GATEWAY_TIMEOUT);
    let feed_timeout = send(&slow_app, "GET", "/rpc/changes", &[], None).await;
    assert_eq!(feed_timeout.status(), StatusCode::GATEWAY_TIMEOUT);

    let (panic_procs, _) = Router::<()>::new()
        .freshness(Freshness::in_memory())
        .freshness_scope(|_: &()| panic!("scope boom"))
        .procedure("changes", change_feed())
        .query("ping", ping)
        .build()
        .unwrap();
    let panic_app = Endpoint::new(panic_procs, |()| ()).mount("/rpc");
    let panic_resp = send(&panic_app, "GET", "/rpc/ping", &[], None).await;
    assert_eq!(panic_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let feed_panic = send(&panic_app, "GET", "/rpc/changes", &[], None).await;
    assert_eq!(feed_panic.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn rfc9110_and_protocol_conformance_matrix() {
    // Traceability: [HTTP-01] [CTX-01] [FRESH-01] [FRESH-02] [FRESH-03] [FRESH-04] [FRESH-05]
    // [FRESH-06] [FRESH-07] [FRESH-08] [FRESH-09] [FRESH-10]
    struct BadEtagHeader;
    impl rspc::ContextHeader for BadEtagHeader {
        const KEY: &'static str = "bad_etag";
        const HEADER: &'static str = "x-rspc-etag";
        fn parse(_: &str) -> Result<Self, rspc::ContextHeaderError> {
            Ok(Self)
        }
    }
    struct BadLastEventIdHeader;
    impl rspc::ContextHeader for BadLastEventIdHeader {
        const KEY: &'static str = "bad_last_id";
        const HEADER: &'static str = "last-event-id";
        fn parse(_: &str) -> Result<Self, rspc::ContextHeaderError> {
            Ok(Self)
        }
    }
    struct BadTraceIdHeader;
    impl rspc::ContextHeader for BadTraceIdHeader {
        const KEY: &'static str = "bad_trace_id";
        const HEADER: &'static str = "x-rspc-trace-id";
        fn parse(_: &str) -> Result<Self, rspc::ContextHeaderError> {
            Ok(Self)
        }
    }
    async fn ok_mw(_: (), _: BadEtagHeader) -> Result<(), String> {
        Ok(())
    }
    async fn ok_mw2(_: (), _: BadLastEventIdHeader) -> Result<(), String> {
        Ok(())
    }
    async fn ok_mw3(_: (), _: BadTraceIdHeader) -> Result<(), String> {
        Ok(())
    }
    async fn noop(_: ()) -> Result<(), String> {
        Ok(())
    }

    // 1. [CTX-01] Protocol-owned headers x-rspc-etag, last-event-id, x-rspc-trace-id are reserved.
    assert!(
        Router::<()>::new()
            .then(ok_mw)
            .query("a", noop)
            .build()
            .is_err()
    );
    assert!(
        Router::<()>::new()
            .then(ok_mw2)
            .query("b", noop)
            .build()
            .is_err()
    );
    assert!(
        Router::<()>::new()
            .then(ok_mw3)
            .query("c", noop)
            .build()
            .is_err()
    );

    // 2. Scoped freshness query + RFC 9110 header checks + change_feed private headers + Last-Event-ID replay.
    let todos = sample_todos(2);
    let log = Arc::new(InMemoryChangeLog::new());
    let (procedures, _) = todo_router(Freshness::with_changelog(Arc::clone(&log)))
        .procedure("changes", change_feed())
        .procedure(
            "todos.count",
            query(count_todos).reads([AppTag::Todos(TodoTag::All)]),
        )
        .mutation("todos.complete", complete_todo)
        .build()
        .unwrap();
    let app = Endpoint::new(procedures, move |()| AppCtx {
        tenant: "acme".into(),
        todos: Arc::clone(&todos),
    })
    .mount("/rpc");

    // [FRESH-01] Scoped GET carries Cache-Control: private, no-store and ETag matching fresh.etag.
    let resp = send(&app, "GET", "/rpc/todos.count", &[], None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, no-store"
    );
    let etag_hdr = resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let body = read_json(resp).await;
    let etag = body["fresh"]["etag"].as_str().unwrap().to_owned();
    assert_eq!(etag_hdr, format!("\"{etag}\""));

    // [FRESH-02] Neither If-None-Match nor If-Modified-Since on GET/POST returns 200 { unchanged: true }.
    for (method, payload) in [
        ("GET", None),
        ("POST", Some(r#"{"input":null}"#.to_owned())),
    ] {
        for (hdr, val) in [
            ("if-none-match", format!("\"{etag}\"")),
            ("if-modified-since", "Wed, 21 Oct 2026 07:28:00 GMT".into()),
        ] {
            let r = send(
                &app,
                method,
                "/rpc/todos.count",
                &[(hdr, &val)],
                payload.clone(),
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
            let j = read_json(r).await;
            assert!(
                j.get("unchanged").is_none() && j["data"] == json!(2),
                "{method} with {hdr} must not return 200 {{ unchanged: true }}"
            );
        }
    }

    // [FRESH-08] GET /rpc/changes carries private, no-store, no-transform, Vary: Last-Event-ID, and X-Accel-Buffering: no.
    let feed_resp = send(&app, "GET", "/rpc/changes", &[], None).await;
    assert_eq!(feed_resp.status(), StatusCode::OK);
    assert_eq!(
        feed_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, no-store, no-transform"
    );
    assert_eq!(
        feed_resp.headers().get(header::VARY).unwrap(),
        "Last-Event-ID"
    );
    assert_eq!(feed_resp.headers().get("x-accel-buffering").unwrap(), "no");

    // [FRESH-09] Last-Event-ID replays only events strictly after head1 and ends initial catchup with ready.
    let _head0 = log.head_sync("tenant:acme");
    let ev1 = log.publish("tenant:acme", [AppTag::Todos(TodoTag::Id(1))]);
    let head1 = ev1.unwrap().rev.unwrap();
    let _ = log.publish("tenant:acme", [AppTag::Todos(TodoTag::Id(2))]);
    let prec_resp = send(
        &app,
        "GET",
        "/rpc/changes",
        &[("last-event-id", &head1)],
        None,
    )
    .await;
    let mut stream = prec_resp.into_body().into_data_stream();
    let first = next_sse(&mut stream).await;
    let second = next_sse(&mut stream).await;
    assert!(
        first.contains("AppTag/Todos/Id/2") && !first.contains("AppTag/Todos/Id/1"),
        "Last-Event-ID must replay only events after head1: got {first}"
    );
    assert!(second.contains(r#""type":"ready""#));
}

#[tokio::test]
async fn in_router_change_feed_post_commit_error_and_sfm_watermark_guard() {
    use rspc_procedure::freshness::{ChangeListener, SubscriptionGuard};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    struct WatermarkTestLog {
        seq: AtomicU64,
        lag_head: AtomicBool,
        bump_head_after_first_read: AtomicBool,
        reads_since_enable: AtomicU32,
        subs: Arc<std::sync::Mutex<Vec<ChangeListener>>>,
    }
    impl WatermarkTestLog {
        fn new() -> Self {
            Self {
                seq: AtomicU64::new(0),
                lag_head: AtomicBool::new(false),
                bump_head_after_first_read: AtomicBool::new(false),
                reads_since_enable: AtomicU32::new(0),
                subs: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
        fn notify(&self, ev: &ChangeEvent) {
            for l in self.subs.lock().unwrap().iter() {
                let _ = l(ev.clone());
            }
        }
    }
    impl ChangeLog for WatermarkTestLog {
        fn transactional(&self) -> bool {
            true
        }
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            let cur = self.seq.load(Ordering::SeqCst);
            if self.lag_head.load(Ordering::SeqCst) && cur > 0 {
                return Ok(format!("wm1:{}", cur - 1));
            }
            if self.bump_head_after_first_read.load(Ordering::SeqCst) {
                let n = self.reads_since_enable.fetch_add(1, Ordering::SeqCst);
                return Ok(format!("wm1:{}", cur + u64::from(n)));
            }
            Ok(format!("wm1:{cur}"))
        }
        async fn record(
            &self,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            if tags.is_empty() && evict.is_empty() {
                return Ok(None);
            }
            let prev = self.seq.fetch_add(1, Ordering::SeqCst);
            let ev = ChangeEvent {
                scope: Some(scope.to_owned()),
                from: Some(format!("wm1:{prev}")),
                rev: Some(format!("wm1:{}", prev + 1)),
                tags,
                evict,
            };
            self.notify(&ev);
            Ok(Some(ev))
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            Ok(ReplayResult::Events(Vec::new()))
        }
        fn subscribe(&self, _: &str, listener: ChangeListener) -> SubscriptionGuard {
            self.subs.lock().unwrap().push(listener);
            SubscriptionGuard::noop()
        }
        fn on_committed(&self, event: &ChangeEvent) {
            self.notify(event);
        }
    }

    #[derive(Clone)]
    struct WmCtx {
        scope: Option<FreshnessScope>,
        log: Arc<WatermarkTestLog>,
        todos: Arc<RwLock<Vec<Todo>>>,
        sfm_hits: Arc<AtomicU32>,
    }

    let log = Arc::new(WatermarkTestLog::new());
    let todos = sample_todos(4);
    let sfm_hits = Arc::new(AtomicU32::new(0));

    fn tenant_scope(headers: &HeaderMap) -> Option<FreshnessScope> {
        FreshnessScope::new(format!(
            "tenant:{}",
            headers.get("x-tenant")?.to_str().ok()?
        ))
        .ok()
    }

    #[derive(Serialize, Type)]
    struct ForbiddenTenant;
    impl Error for ForbiddenTenant {
        fn http_status(&self) -> u16 {
            403
        }
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::from_value(self).into()
        }
    }

    let (procedures, _) = Router::<WmCtx>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&log)))
        .freshness_scope(|ctx| ctx.scope.clone())
        .merge(
            Router::new()
                .then(|ctx: WmCtx| async move {
                    if ctx.scope.is_none() {
                        return Err(ForbiddenTenant);
                    }
                    Ok(ctx)
                })
                .procedure("changes", change_feed()),
        )
        .single_flight(true)
        .procedure(
            "todos.count",
            query(|ctx: WmCtx| async move {
                ctx.sfm_hits.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(ctx.todos.read().unwrap().len())
            })
            .reads([AppTag::Todos(TodoTag::All)]),
        )
        .procedure(
            "todos.unversionedCount",
            query(|ctx: WmCtx| async move { Ok::<_, String>(ctx.todos.read().unwrap().len()) })
                .reads([AppTag::Todos(TodoTag::All)])
                .unversioned(),
        )
        .procedure(
            "todos.list",
            query(|ctx: WmCtx, input: PageInput| async move {
                Ok::<_, String>(page(&ctx.todos.read().unwrap(), input))
            })
            .reads([AppTag::Todos(TodoTag::All)])
            .next_page(next_page),
        )
        .mutation("todos.touch", |_: WmCtx, id: u32, deps: Deps| async move {
            deps.write(AppTag::Todos(TodoTag::Id(id)));
            Ok::<_, String>(id)
        })
        .mutation(
            "todos.commitThenFail",
            |ctx: WmCtx, id: u32, deps: Deps| async move {
                deps.write(AppTag::Todos(TodoTag::Id(id)));
                let pending = deps.pending_change().unwrap();
                let next = ctx.log.seq.fetch_add(1, Ordering::SeqCst) + 1;
                deps.mark_committed(pending.into_event("wm1", next));
                Err::<(), String>("post-commit failure".into())
            },
        )
        .build()
        .unwrap();

    let context = WmCtx {
        scope: None,
        log: log.clone(),
        todos,
        sfm_hits: sfm_hits.clone(),
    };
    let app = Endpoint::new(procedures, move |headers: HeaderMap| WmCtx {
        scope: tenant_scope(&headers),
        ..context.clone()
    })
    .single_flight(SingleFlight::new().max_reads(8).max_infinite_pages(4))
    .mount("/rpc");

    let acme = [("x-tenant", "acme")];

    // 1. Router middleware rejects missing tenants and opens the authorized feed.
    assert_eq!(
        send(&app, "GET", "/rpc/changes", &[], None).await.status(),
        StatusCode::FORBIDDEN
    );
    let sse_resp = send(&app, "GET", "/rpc/changes", &acme, None).await;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_stream = sse_resp.into_body().into_data_stream();
    let ready = next_sse(&mut sse_stream).await;
    assert!(ready.contains(r#""type":"ready""#) && ready.contains("tenant:acme"));

    // 2. Post-commit error returns 422 with committed `change` attached and NEVER runs SFM reads.
    let err_resp = send(
        &app,
        "POST",
        "/rpc/todos.commitThenFail",
        &acme,
        Some(
            json!({
                "input": 1,
                "refresh": [{ "path": ["todos.count"], "input": null, "tags": ["AppTag/Todos"] }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(err_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let err_body = read_json(err_resp).await;
    assert_eq!(err_body["type"], "error");
    assert_eq!(err_body["error"], "post-commit failure");
    assert_eq!(err_body["change"]["rev"], "wm1:1");
    assert!(err_body.get("refreshed").is_none());
    assert_eq!(
        sfm_hits.load(Ordering::SeqCst),
        0,
        "SFM must not run for error responses"
    );
    let live_ev = next_sse(&mut sse_stream).await;
    assert!(live_ev.contains(r#""type":"change""#) && live_ev.contains("wm1:1"));

    // 3. Versioned mutation skips `.unversioned()` SFM slot while including fresh versioned slot.
    let ok_body = post_json(
        &app,
        "/rpc/todos.touch",
        json!({
            "input": 2,
            "refresh": [
                { "path": ["todos.unversionedCount"], "input": null, "tags": ["AppTag/Todos"] },
                { "path": ["todos.count"], "input": null, "tags": ["AppTag/Todos"] }
            ]
        }),
        &acme,
    )
    .await;
    let refreshed = ok_body["refreshed"].as_array().unwrap();
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0]["index"], json!(1));
    assert_eq!(refreshed[0]["fresh"]["rev"], json!("wm1:2"));

    // 4. Lagging SFM read (head < mutation rev) is skipped so stale data is never embedded.
    log.lag_head.store(true, Ordering::SeqCst);
    let lag_body = post_json(
        &app,
        "/rpc/todos.touch",
        json!({
            "input": 3,
            "refresh": [{ "path": ["todos.count"], "input": null, "tags": ["AppTag/Todos"] }]
        }),
        &acme,
    )
    .await;
    log.lag_head.store(false, Ordering::SeqCst);
    assert_eq!(lag_body["change"]["rev"], json!("wm1:3"));
    assert!(
        lag_body.get("refreshed").is_none(),
        "stale SFM slot must be skipped: {lag_body}"
    );

    // 5. Infinite SFM computes minimum certified page revision across pages (page0=wm1:4, page1=wm1:5 -> composite=wm1:4).
    log.reads_since_enable.store(0, Ordering::SeqCst);
    log.bump_head_after_first_read.store(true, Ordering::SeqCst);
    let inf_body = post_json(
        &app,
        "/rpc/todos.touch",
        json!({
            "input": 4,
            "refresh": [{
                "path": ["todos.list"],
                "input": { "cursor": null, "limit": 2 },
                "pages": 2,
                "tags": ["AppTag/Todos"]
            }]
        }),
        &acme,
    )
    .await;
    log.bump_head_after_first_read
        .store(false, Ordering::SeqCst);
    assert_eq!(inf_body["change"]["rev"], json!("wm1:4"));
    let inf_slot = &inf_body["refreshed"].as_array().unwrap()[0];
    assert_eq!(inf_slot["fresh"]["rev"], json!("wm1:4"));
}

#[tokio::test]
async fn degraded_or_declined_delta_returns_uncertified_wildcard_and_skips_inline_reads() {
    use rspc::freshness::{ChangeListener, SubscriptionGuard};
    use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

    #[derive(Tag)]
    enum DTag {
        A,
        B,
        Gone,
    }

    const DECLINE: u8 = 0;
    const FAIL: u8 = 1;

    struct DegradedLog {
        mode: AtomicU8,
        seq: AtomicU32,
    }

    impl ChangeLog for DegradedLog {
        fn transactional(&self) -> bool {
            true
        }
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            Ok(format!("dg1:{}", self.seq.load(Ordering::SeqCst)))
        }
        async fn record(
            &self,
            _: &str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            match self.mode.load(Ordering::SeqCst) {
                DECLINE => Ok(None),
                _ => Err(ChangeLogError::new("log unavailable")),
            }
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            Ok(ReplayResult::Events(Vec::new()))
        }
        fn subscribe(&self, _: &str, _: ChangeListener) -> SubscriptionGuard {
            SubscriptionGuard::noop()
        }
    }

    #[derive(Clone)]
    struct Ctx {
        log: Arc<DegradedLog>,
        reads: Arc<AtomicU32>,
    }

    let log = Arc::new(DegradedLog {
        mode: AtomicU8::new(DECLINE),
        seq: AtomicU32::new(0),
    });
    let reads = Arc::new(AtomicU32::new(0));
    let (procedures, _) = Router::<Ctx>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&log)))
        .freshness_scope(|_: &Ctx| FreshnessScope::new("s").ok())
        .single_flight(true)
        .procedure(
            "count",
            query(|ctx: Ctx| async move {
                ctx.reads.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(1u32)
            })
            .reads([DTag::A, DTag::B]),
        )
        .mutation("commitThenLate", |ctx: Ctx, _: (), deps: Deps| async move {
            deps.write(DTag::A);
            let pending = deps.pending_change().unwrap();
            let seq = ctx.log.seq.fetch_add(1, Ordering::SeqCst) + 1;
            deps.mark_committed(pending.into_event("dg1", u64::from(seq)));
            deps.write(DTag::B);
            deps.evict(DTag::Gone);
            Ok::<_, String>(())
        })
        .mutation("forgotMark", |_: Ctx, _: (), deps: Deps| async move {
            deps.write(DTag::A);
            Ok::<_, String>(())
        })
        .build()
        .unwrap();
    let ctx = Ctx {
        log: Arc::clone(&log),
        reads: Arc::clone(&reads),
    };
    let app = Endpoint::new(procedures, move |_: HeaderMap| ctx.clone())
        .single_flight(SingleFlight::new().max_reads(8))
        .mount("/rpc");
    let offer = json!({
        "input": null,
        "refresh": [{ "path": ["count"], "input": null, "tags": ["DTag/A"] }]
    });

    // 1. Declined late delta degrades to uncertified scope wildcard, preserves evictions, skips SFM.
    let body = post_json(&app, "/rpc/commitThenLate", offer.clone(), &[]).await;
    assert_eq!(body["change"]["scope"], "s");
    assert_eq!(body["change"]["tags"], json!(["*"]));
    assert!(body["change"].get("rev").is_none() && body["change"].get("from").is_none());
    assert_eq!(body["change"]["evict"], json!(["DTag/Gone"]));
    assert!(body.get("refreshed").is_none());

    // 2. Declined only receipt (no base) also emits uncertified scope wildcard and skips SFM.
    let body = post_json(&app, "/rpc/forgotMark", offer.clone(), &[]).await;
    assert_eq!(body["change"]["scope"], "s");
    assert_eq!(body["change"]["tags"], json!(["*"]));
    assert!(body["change"].get("rev").is_none());
    assert!(body.get("refreshed").is_none());

    // 3. Failed late delta after transactional commit also skips SFM.
    log.mode.store(FAIL, Ordering::SeqCst);
    let body = post_json(&app, "/rpc/commitThenLate", offer, &[]).await;
    assert_eq!(body["change"]["tags"], json!(["*"]));
    assert!(body["change"].get("rev").is_none());
    assert!(body.get("refreshed").is_none());
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn result_derived_single_flight_offers_echo_input_dedup_warm_and_honor_evict() {
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(Tag)]
    enum RTag {
        #[tag(all)]
        All,
        Id(u32),
        Secret,
    }

    #[derive(Clone, Serialize, Deserialize, specta::Type)]
    struct Created {
        id: u32,
    }

    #[derive(Clone, Serialize, Deserialize, specta::Type)]
    struct NestedCreated {
        todo: Created,
    }

    #[derive(Clone, Serialize, Deserialize, specta::Type)]
    struct Detail {
        id: u32,
        title: String,
    }

    #[derive(Clone)]
    struct Ctx {
        by_id_reads: Arc<AtomicU32>,
        list_reads: Arc<AtomicU32>,
    }

    let log = Arc::new(InMemoryChangeLog::new());
    let by_id_reads = Arc::new(AtomicU32::new(0));
    let list_reads = Arc::new(AtomicU32::new(0));
    let (procedures, _) = Router::<Ctx>::new()
        .freshness(Freshness::with_changelog(log))
        .freshness_scope(|_: &Ctx| Some(FreshnessScope::new("s").unwrap()))
        .single_flight(true)
        .query("byId", |ctx: Ctx, id: u32, deps: Deps| async move {
            ctx.by_id_reads.fetch_add(1, Ordering::SeqCst);
            deps.read(RTag::Id(id));
            Ok::<_, String>(Detail {
                id,
                title: format!("todo-{id}"),
            })
        })
        .procedure(
            "byIdNoSfm",
            query(|ctx: Ctx, id: u32| async move {
                ctx.by_id_reads.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(Detail {
                    id,
                    title: format!("no-sfm-{id}"),
                })
            })
            .single_flight(false),
        )
        .procedure(
            "list",
            query(|ctx: Ctx, _: ()| async move {
                ctx.list_reads.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(vec![42u32])
            })
            .reads([RTag::All]),
        )
        .mutation("create", |_: Ctx, _: (), deps: Deps| async move {
            deps.write(RTag::All);
            Ok::<_, String>(Created { id: 42 })
        })
        .mutation("createScalar", |_: Ctx, _: (), deps: Deps| async move {
            deps.write(RTag::All);
            Ok::<_, String>(7u32)
        })
        .mutation("createNested", |_: Ctx, _: (), deps: Deps| async move {
            deps.write(RTag::All);
            Ok::<_, String>(NestedCreated {
                todo: Created { id: 9 },
            })
        })
        .mutation("createNoChange", |_: Ctx, _: ()| async move {
            Ok::<_, String>(Created { id: 55 })
        })
        .mutation("createAndEvict", |_: Ctx, _: (), deps: Deps| async move {
            deps.write(RTag::All);
            deps.evict(RTag::Secret);
            Ok::<_, String>(Created { id: 99 })
        })
        .build()
        .unwrap();

    let ctx = Ctx {
        by_id_reads: Arc::clone(&by_id_reads),
        list_reads: Arc::clone(&list_reads),
    };
    let app = Endpoint::new(procedures, move |_: HeaderMap| ctx.clone())
        .single_flight(SingleFlight::new().max_reads(8))
        .mount("/rpc");

    // 1. Happy path: result offer + warm offer in one POST, echoed input + certified fresh.
    let body = post_json(
        &app,
        "/rpc/create",
        json!({
            "input": null,
            "refresh": [
                { "path": ["byId"], "from": ["id"] },
                { "path": ["list"], "input": null, "tags": ["RTag"] }
            ]
        }),
        &[],
    )
    .await;
    assert_eq!(body["data"], json!({ "id": 42 }));
    let mut slots = body["refreshed"].as_array().unwrap().clone();
    slots.sort_by_key(|s| s["index"].as_u64().unwrap());
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0]["index"], json!(0));
    assert_eq!(slots[0]["input"], json!(42));
    assert_eq!(slots[0]["data"], json!({ "id": 42, "title": "todo-42" }));
    assert!(slots[0]["fresh"]["rev"].is_string());
    assert_eq!(slots[1]["index"], json!(1));
    assert!(slots[1].get("input").is_none());
    assert_eq!(slots[1]["data"], json!([42]));
    assert_eq!(by_id_reads.load(Ordering::SeqCst), 1);
    assert_eq!(list_reads.load(Ordering::SeqCst), 1);

    // 2. Warm deduplication: result offer + warm offer for the same (path, input) run once.
    by_id_reads.store(0, Ordering::SeqCst);
    let body = post_json(
        &app,
        "/rpc/create",
        json!({
            "input": null,
            "refresh": [
                { "path": ["byId"], "from": ["id"] },
                { "path": ["byId"], "input": 42, "tags": ["RTag/Id/42"] }
            ]
        }),
        &[],
    )
    .await;
    assert_eq!(by_id_reads.load(Ordering::SeqCst), 1);
    let slots = body["refreshed"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["index"], json!(0));
    assert_eq!(slots[0]["input"], json!(42));

    // 2b. An earlier unmatched ordinary offer must NOT shadow a later explicit result offer.
    by_id_reads.store(0, Ordering::SeqCst);
    let body = post_json(
        &app,
        "/rpc/createNoChange",
        json!({
            "input": null,
            "refresh": [
                { "path": ["byId"], "input": 55 },
                { "path": ["byId"], "from": ["id"] }
            ]
        }),
        &[],
    )
    .await;
    assert_eq!(by_id_reads.load(Ordering::SeqCst), 1);
    let slots = body["refreshed"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["index"], json!(1));
    assert_eq!(slots[0]["input"], json!(55));

    // 3. Bare scalar (`from: []`), nested (`from: ["todo", "id"]`), and no-change mutation.
    let scalar = post_json(
        &app,
        "/rpc/createScalar",
        json!({ "input": null, "refresh": [{ "path": ["byId"], "from": [] }] }),
        &[],
    )
    .await;
    assert_eq!(scalar["refreshed"][0]["input"], json!(7));
    assert_eq!(scalar["refreshed"][0]["data"]["title"], json!("todo-7"));

    let nested = post_json(
        &app,
        "/rpc/createNested",
        json!({ "input": null, "refresh": [{ "path": ["byId"], "from": ["todo", "id"] }] }),
        &[],
    )
    .await;
    assert_eq!(nested["refreshed"][0]["input"], json!(9));
    assert_eq!(nested["refreshed"][0]["data"]["title"], json!("todo-9"));

    let no_change = post_json(
        &app,
        "/rpc/createNoChange",
        json!({ "input": null, "refresh": [{ "path": ["byId"], "from": ["id"] }] }),
        &[],
    )
    .await;
    assert_eq!(no_change["refreshed"][0]["input"], json!(55));
    assert_eq!(no_change["refreshed"][0]["data"]["title"], json!("todo-55"));

    // 4. Evicting write drops all result offers; non-SFM query is skipped.
    by_id_reads.store(0, Ordering::SeqCst);
    let evicted = post_json(
        &app,
        "/rpc/createAndEvict",
        json!({ "input": null, "refresh": [{ "path": ["byId"], "from": ["id"] }] }),
        &[],
    )
    .await;
    assert!(evicted.get("refreshed").is_none());
    assert_eq!(by_id_reads.load(Ordering::SeqCst), 0);

    let disabled = post_json(
        &app,
        "/rpc/create",
        json!({ "input": null, "refresh": [{ "path": ["byIdNoSfm"], "from": ["id"] }] }),
        &[],
    )
    .await;
    assert!(disabled.get("refreshed").is_none());
    assert_eq!(by_id_reads.load(Ordering::SeqCst), 0);
}
