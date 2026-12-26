#![allow(clippy::unwrap_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request as HttpRequest,
};
use rspc::{
    Fault, Procedure, Router, Tag, TestCaller, TestError, middleware::Layer, mutation, query,
};
use serde_json::{Value, json};
use std::sync::mpsc;
use tauri::test::mock_app;
use tower::ServiceExt;

// An explicit private status must survive the default middleware status of 422.
#[derive(specta::Type)]
struct Private;
impl rspc::Error for Private {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::new(
            "hidden payload",
            Some(std::io::Error::other("private cause")),
        )
        .with_status(500)
        .into()
    }
}

fn private_failure<T>() -> Result<T, Fault<String>> {
    Err(rspc::internal(std::io::Error::other("private cause")).into())
}

async fn private(_: ()) -> Result<(), Fault<String>> {
    private_failure()
}

async fn private_stream(
    _: (),
) -> Result<impl futures_util::Stream<Item = Result<u32, Fault<String>>>, Fault<String>> {
    Ok(futures_util::stream::iter([private_failure(), Ok(8)]))
}

#[derive(Tag)]
enum TauriTag {
    Item,
}

async fn get(_: ()) -> Result<u32, String> {
    Ok(7)
}
async fn write(_: ()) -> Result<(), String> {
    Ok(())
}

#[test]
fn same_router_over_axum_tauri_and_test_caller() {
    let public = Router::<()>::new()
        .freshness_scope(|_| None)
        .procedure("get", query(get).reads([TauriTag::Item]))
        .query("private", private)
        .procedure(
            "privateMiddleware",
            rspc::query(|_: ()| async { Ok::<_, String>(7) })
                .with(Layer::map(|_, ()| async { private_failure() })),
        )
        .procedure(
            "explicit500",
            rspc::query(|_: ()| async { Ok::<_, String>(7) })
                .with(Layer::map(|_, ()| async { Err(Private) })),
        )
        .subscription("privateStream", private_stream)
        .procedure("write", mutation(write).writes([TauriTag::Item]))
        .procedure(
            "badInput",
            Procedure::builder::<String>().subscription(|_, _: u32| async {
                Ok(futures_util::stream::empty::<Result<u32, String>>())
            }),
        )
        .procedure(
            "deny",
            Procedure::builder::<String>()
                .with(Layer::<(), (), (), String>::map(|_, _| async {
                    Err("denied".into())
                }))
                .query(|_, _: u32| async { Ok(()) }),
        )
        .procedure(
            "boom",
            Procedure::<(), (), ()>::builder::<String>()
                .query(|_, _| async { panic!("private panic") }),
        )
        .procedure(
            "events",
            Procedure::builder::<String>().subscription(|_, _: ()| async {
                Ok(futures_util::stream::iter([
                    Ok(7),
                    Err("end".to_owned()),
                    Ok(8),
                ]))
            }),
        );
    let (procedures, _) = Router::new()
        .freshness(rspc::Freshness::in_memory())
        .merge(public)
        .nest(
            "protected",
            Router::new()
                .then(|| {
                    Layer::<()>::around(|ctx, _, _, next| async move { Ok(next.exec(ctx).await?) })
                })
                .then(|()| async { Ok::<_, String>(7u32) })
                .freshness_scope(|id| rspc::FreshnessScope::new(format!("user:{id}")).ok())
                .query("read", |id: u32| async move { Ok::<_, String>(id) })
                .query("bad", |_: u32, _: u32| async { Ok::<_, String>(()) })
                .subscription("badStream", |_: u32, _: u32| async {
                    Ok::<_, String>(futures_util::stream::empty::<Result<u32, String>>())
                }),
        )
        .build()
        .unwrap();
    let http: axum::Router = rspc_axum::Endpoint::new(&procedures, |()| ()).mount("/rspc");
    let caller = TestCaller::from_procedures(procedures.clone());
    let app = mock_app();
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let window = webview.as_ref().window();
    let handler = Arc::new(RpcHandler::new(procedures, |_| (), 1));
    let ipc = |path: &str, kind: &str| {
        let (tx, rx) = mpsc::channel();
        let channel = Channel::new(move |body| {
            tx.send(body.deserialize::<Value>().unwrap()).unwrap();
            Ok(())
        });
        let req = serde_json::from_value(
            json!({"method":"requestV3","params":{"kind":kind,"path":path,"input":null}}),
        )
        .unwrap();
        match handler.clone().handle_rpc(window.clone(), channel, req) {
            CommandResult::Started => {
                let mut frames = Vec::new();
                loop {
                    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                        Ok(frame) => frames.push(frame),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(err) => panic!("missing terminal frame: {err}"),
                    }
                }
                frames
            }
            CommandResult::Failed { frame } => vec![serde_json::to_value(frame).unwrap()],
            CommandResult::Aborted => panic!("unexpected abort"),
        }
    };
    let request = |path: &str| {
        tauri::async_runtime::block_on(async {
            let req = HttpRequest::post(format!("/rspc/{path}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"input":null}"#))
                .unwrap();
            let res = http.clone().oneshot(req).await.unwrap();
            (
                res.status().as_u16(),
                String::from_utf8(to_bytes(res.into_body(), 8192).await.unwrap().to_vec()).unwrap(),
            )
        })
    };
    for (key, kind) in [
        ("get", "query"),
        ("write", "mutation"),
        ("deny", "query"),
        ("protected.read", "query"),
        ("protected.bad", "query"),
        ("protected.badStream", "subscription"),
        ("boom", "query"),
    ] {
        let (status, body) = request(key);
        assert!(!body.contains("private panic"));
        assert_eq!(
            ipc(key, kind),
            [json!({"status":status,"envelope":serde_json::from_str::<Value>(&body).unwrap()})]
        );
    }
    let read = ipc("protected.read", "query");
    let fresh = &read[0]["envelope"]["fresh"];
    assert_eq!(fresh["scope"], "user:7");
    assert!(fresh["rev"].as_str().unwrap().ends_with(":0"));
    for (key, kind) in [
        ("protected.bad", "query"),
        ("protected.badStream", "subscription"),
    ] {
        let frames = ipc(key, kind);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["status"], 400);
        assert_eq!(frames[0]["envelope"]["code"], "BadInput");
    }
    assert_eq!(
        ipc("badInput", "subscription")[0]["envelope"]["code"],
        "BadInput"
    );
    assert_eq!(ipc("write", "query")[0]["envelope"]["code"], "BadInput");
    assert_eq!(
        ipc("write", "mutation")[0]["envelope"]["change"],
        json!({"tags":["TauriTag/Item"]})
    );
    let internal = ipc("boom", "query");
    assert_eq!(
        internal,
        [json!({"status":500,"envelope":{
            "type":"failure","code":"Internal","message":"internal server error"
        }})]
    );
    for key in ["private", "privateMiddleware", "explicit500"] {
        assert_eq!(ipc(key, "query"), internal);
        assert_eq!(request(key), request("boom"));
        assert!(matches!(
            tauri::async_runtime::block_on(caller.query_by_key::<_,(),String>((),key,&())),
            Err(TestError::Internal(diagnostic)) if diagnostic.contains("private cause")
        ));
    }
    assert!(matches!(
        tauri::async_runtime::block_on(caller.subscription((), private_stream, ())),
        Err(TestError::Internal(diagnostic)) if diagnostic.contains("private cause")
    ));
    assert_eq!(ipc("privateStream", "subscription"), internal);
    let (_, body) = request("privateStream");
    let frames: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert_eq!(frames, [internal[0]["envelope"].clone()]);
    let events = ipc("events", "subscription");
    let (_, sse) = request("events");
    let envelopes: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert_eq!(
        envelopes,
        [
            json!({"type":"ok","data":7}),
            json!({"type":"error","error":"end"})
        ]
    );
    assert_eq!(
        events.iter().map(|e| &e["envelope"]).collect::<Vec<_>>(),
        envelopes.iter().collect::<Vec<_>>()
    );
    assert!(handler.subscriptions().is_empty());
    tauri::async_runtime::block_on(async {
        assert_eq!(caller.query((), get, ()).await.unwrap(), 7);
        assert!(matches!(
            caller
                .subscription_by_key::<_, u32, String>((), "badInput", &())
                .await,
            Err(TestError::BadInput(_))
        ));
        let res = caller.mutation_fresh((), write, ()).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["TauriTag/Item"]);
        assert!(
            matches!(caller.query_by_key::<_,(),String>((),"deny",&()).await,Err(TestError::Middleware{status:422,error}) if error=="denied")
        );
        assert!(matches!(
            caller.query_by_key::<_, (), String>((), "boom", &()).await,
            Err(TestError::Internal(_))
        ));
        assert!(
            matches!(caller.subscription_by_key::<_,u32,String>((),"events",&()).await,Err(TestError::Domain(e)) if e=="end")
        );
    });
}

#[test]
fn legacy_request_cannot_execute_a_write() {
    assert!(
        serde_json::from_value::<Request>(
            json!({"method":"request","params":{"path":"write","input":null}})
        )
        .is_err()
    );
}

#[test]
fn closing_one_window_drops_its_idle_stream() {
    use std::time::Duration;
    let (ready, started) = mpsc::channel();
    let (dropped, done) = mpsc::channel();
    struct Guard(mpsc::Sender<()>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let (procedures, _) = Router::<()>::new()
        .procedure(
            "idle",
            Procedure::builder::<String>()
                .with(Layer::<()>::around(move |ctx, _, _, next| {
                    let ready = ready.clone();
                    let guard = Guard(dropped.clone());
                    async move {
                        let reply = next.exec(ctx).await?.hold(guard);
                        ready.send(()).unwrap();
                        Ok(reply)
                    }
                }))
                .subscription(|_, _: ()| async {
                    Ok(futures_util::stream::pending::<Result<u32, String>>())
                }),
        )
        .build()
        .unwrap();
    let app = mock_app();
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let handler = Arc::new(RpcHandler::new(procedures, |_| (), 1));
    let result = handler.clone().handle_rpc(
        webview.as_ref().window(),
        Channel::new(|_| panic!("idle stream emitted a frame")),
        Request::Start {
            path: "idle".into(),
            kind: "subscription".into(),
            input: None,
            last_event_id: None,
        },
    );
    assert!(matches!(result, CommandResult::Started));
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    handler.disconnect("other");
    assert_eq!(handler.subscriptions().len(), 1);
    handler.disconnect("main");
    done.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(handler.subscriptions().is_empty());
}

#[test]
fn resumable_subscription_parity_and_last_event_id_validation() {
    let (procedures, _) = Router::<()>::new()
        .query("get", get)
        .procedure(
            "plain",
            Procedure::builder::<String>()
                .subscription(|_, _: ()| async { Ok(futures_util::stream::iter([Ok(1u32)])) }),
        )
        .procedure(
            "feed",
            Procedure::builder::<String>().subscription_with_last_event_id(
                |_, _: (), last: rspc::LastEventId| async move {
                    let start = last.parse::<u32>().unwrap_or(None).unwrap_or(0);
                    let mut items = Vec::new();
                    if start < 1 {
                        items.push(Ok(rspc::Tracked::new(1u32, "a".to_owned())));
                        items.push(Ok(rspc::Tracked::untracked("ephemeral".to_owned())));
                    }
                    if start < 2 {
                        items.push(Ok(rspc::Tracked::new(2u32, "b".to_owned())));
                    }
                    Ok(futures_util::stream::iter(items))
                },
            ),
        )
        .build()
        .unwrap();

    let app = mock_app();
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let window = webview.as_ref().window();
    let handler = Arc::new(RpcHandler::new(procedures, |_| (), 1));

    // Run one `requestV3` IPC call and collect every frame it produces.
    let request = |kind: &str, path: &str, last_event_id: Option<Value>| {
        let mut params = json!({ "kind": kind, "path": path, "input": null });
        if let Some(id) = last_event_id {
            params["lastEventId"] = id;
        }
        let req = json!({ "method": "requestV3", "params": params });
        let (tx, rx) = mpsc::channel();
        let channel = Channel::new(move |body| {
            tx.send(body.deserialize::<Value>().unwrap()).unwrap();
            Ok(())
        });
        let req: Request = serde_json::from_value(req).unwrap();
        match handler.clone().handle_rpc(window.clone(), channel, req) {
            CommandResult::Started => {
                let mut frames = Vec::new();
                loop {
                    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                        Ok(frame) => frames.push(frame),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break frames,
                        Err(err) => panic!("missing terminal frame: {err}"),
                    }
                }
            }
            CommandResult::Failed { frame } => vec![serde_json::to_value(frame).unwrap()],
            CommandResult::Aborted => panic!("unexpected abort"),
        }
    };
    let ok = |data: &str| json!({ "status": 200, "envelope": { "type": "ok", "data": data } });
    let tracked = |data: &str, id: &str| json!({ "status": 200, "envelope": { "type": "ok", "data": data }, "eventId": id });
    let done = json!({ "status": 200, "envelope": { "type": "done" } });

    // A fresh resumable subscription emits `eventId` on tracked items only (never on untracked
    // items or `done`); resuming with `lastEventId` replays only the subsequent items.
    assert_eq!(
        request("subscription", "feed", None),
        [
            tracked("a", "1"),
            ok("ephemeral"),
            tracked("b", "2"),
            done.clone()
        ]
    );
    assert_eq!(
        request("subscription", "feed", Some(json!("1"))),
        [tracked("b", "2"), done]
    );

    // Explicit `null`, non-string, invalid grammar, oversized, or non-resumable `lastEventId` -> 400 BadInput.
    let too_long = "a".repeat(rspc_procedure::MAX_EVENT_ID_BYTES + 1);
    for (kind, path, last_event_id) in [
        ("subscription", "feed", Value::Null),
        ("subscription", "feed", json!(123)),
        ("subscription", "feed", json!("")),
        ("subscription", "feed", json!("bad id")),
        ("subscription", "feed", json!(too_long)),
        ("subscription", "plain", json!("1")),
        ("query", "get", json!("1")),
    ] {
        let frames = request(kind, path, Some(last_event_id));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["status"], 400);
        assert_eq!(frames[0]["envelope"]["code"], "BadInput");
    }
}

#[test]
fn in_router_change_feed_streams_and_resumes_over_tauri_ipc() {
    use std::time::Duration;

    let log = Arc::new(rspc::freshness::InMemoryChangeLog::new());
    let (procedures, _) = Router::<()>::new()
        .freshness(rspc::Freshness::with_changelog(Arc::clone(&log)))
        .freshness_scope(|_| rspc::FreshnessScope::new("tauri:main").ok())
        .procedure("changes", rspc::change_feed())
        .procedure("write", mutation(write).writes([TauriTag::Item]))
        .build()
        .unwrap();

    let app = mock_app();
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let window = webview.as_ref().window();
    let handler = Arc::new(RpcHandler::new(procedures, |_| (), 1));

    // Open live change_feed subscription over Tauri IPC.
    let (tx, rx) = mpsc::channel();
    let channel = Channel::new(move |body| {
        tx.send(body.deserialize::<Value>().unwrap()).unwrap();
        Ok(())
    });
    let feed_id = channel.id();
    let start_req: Request = serde_json::from_value(
        json!({"method":"requestV3","params":{"kind":"subscription","path":"changes","input":null}}),
    )
    .unwrap();
    assert!(matches!(
        handler
            .clone()
            .handle_rpc(window.clone(), channel, start_req),
        CommandResult::Started
    ));

    let ready = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ready["status"], 200);
    assert_eq!(ready["envelope"]["data"]["type"], "ready");
    assert_eq!(ready["envelope"]["data"]["scope"], "tauri:main");
    let ready_rev = ready["envelope"]["data"]["rev"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(ready["eventId"], ready_rev);

    // Run a mutation over Tauri IPC and verify the live feed receives the tracked change event.
    let (mut_tx, mut_rx) = mpsc::channel();
    let mut_ch = Channel::new(move |body| {
        mut_tx.send(body.deserialize::<Value>().unwrap()).unwrap();
        Ok(())
    });
    let mut_req: Request = serde_json::from_value(
        json!({"method":"requestV3","params":{"kind":"mutation","path":"write","input":null}}),
    )
    .unwrap();
    let _ = handler.clone().handle_rpc(window.clone(), mut_ch, mut_req);
    let _ = mut_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let change = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(change["status"], 200);
    assert_eq!(change["envelope"]["data"]["type"], "change");
    assert_eq!(
        change["envelope"]["data"]["event"]["tags"],
        json!(["TauriTag/Item"])
    );
    let change_rev = change["envelope"]["data"]["event"]["rev"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(change["eventId"], change_rev);

    // Abort the live feed cleanly.
    let abort_ch = Channel::new(|_| Ok(()));
    assert!(matches!(
        handler
            .clone()
            .handle_rpc(window.clone(), abort_ch, Request::Abort(feed_id)),
        CommandResult::Aborted
    ));

    // Resume from `ready_rev` using `lastEventId` over Tauri IPC -> replays `change` then `ready`.
    let (rtx, rrx) = mpsc::channel();
    let rch = Channel::new(move |body| {
        rtx.send(body.deserialize::<Value>().unwrap()).unwrap();
        Ok(())
    });
    let resume_id = rch.id();
    let resume_req: Request = serde_json::from_value(json!({
        "method": "requestV3",
        "params": { "kind": "subscription", "path": "changes", "input": null, "lastEventId": ready_rev }
    }))
    .unwrap();
    assert!(matches!(
        handler.clone().handle_rpc(window.clone(), rch, resume_req),
        CommandResult::Started
    ));
    let replayed = rrx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(replayed["envelope"]["data"]["type"], "change");
    assert_eq!(replayed["eventId"], change_rev);
    let ready2 = rrx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ready2["envelope"]["data"]["type"], "ready");
    assert_eq!(ready2["eventId"], change_rev);

    let abort_ch2 = Channel::new(|_| Ok(()));
    let _ = handler.handle_rpc(window.clone(), abort_ch2, Request::Abort(resume_id));
}
