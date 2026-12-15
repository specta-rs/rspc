#![allow(clippy::unwrap_used, clippy::panic)]
use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request as HttpRequest,
};
use rspc::{middleware::Layer, Procedure, ProcedureExt, Router, TestCaller, TestError};
use serde_json::{json, Value};
use std::sync::mpsc;
use tauri::{ipc::Channel, test::mock_app};
use tower::ServiceExt;

fn get() -> rspc::Query<(), (), u32, String> {
    Procedure::builder::<String>().query(|_, _| async { Ok(7) })
}
fn write() -> rspc::Mutation<(), (), (), String> {
    Procedure::builder::<String>()
        .mutation(|_, _| async { Ok(()) })
        .invalidates_all(get)
}

#[test]
fn same_router_over_axum_tauri_and_test_caller() {
    let (procedures, _) = Router::<()>::new()
        .register("get", get)
        .register("write", write)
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
                .query(|_, _: ()| async { Ok(()) }),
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
    let handler = Arc::new(RpcHandler {
        procedures,
        ctx_fn: |_| (),
        subscriptions: Mutex::default(),
        supervised_limit: Arc::new(ConcurrencyLimiter::new(1)),
        phantom: Default::default(),
    });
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
        match handler
            .clone()
            .handle_rpc_impl(window.clone(), channel, req)
        {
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
        ("boom", "query"),
    ] {
        let (status, body) = request(key);
        assert!(!body.contains("private panic"));
        assert_eq!(
            ipc(key, kind),
            [json!({"status":status,"envelope":serde_json::from_str::<Value>(&body).unwrap()})]
        );
    }
    assert_eq!(
        ipc("badInput", "subscription")[0]["envelope"]["code"],
        "BadInput"
    );
    assert_eq!(ipc("write", "query")[0]["envelope"]["code"], "BadInput");
    assert_eq!(
        ipc("write", "mutation")[0]["envelope"]["invalidations"],
        json!([{"path":["get"]}])
    );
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
        assert_eq!(caller.call((), get.at(())).await.unwrap(), 7);
        assert!(matches!(
            caller
                .subscription::<_, u32, String>((), "badInput", &())
                .await,
            Err(TestError::BadInput(_))
        ));
        let (_, hints) = caller
            .call_with_invalidations((), write.at(()), &[])
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(hints).unwrap(),
            json!([{"path":["get"]}])
        );
        assert!(
            matches!(caller.query::<_,(),String>((),"deny",&()).await,Err(TestError::Middleware{status:422,error}) if error=="denied")
        );
        assert!(matches!(
            caller.query::<_, (), String>((), "boom", &()).await,
            Err(TestError::Internal(_))
        ));
        assert!(
            matches!(caller.subscription::<_,u32,String>((),"events",&()).await,Err(TestError::Domain(e)) if e=="end")
        );
    });
}

#[test]
fn legacy_request_cannot_execute_a_write() {
    assert!(serde_json::from_value::<Request>(
        json!({"method":"request","params":{"path":"write","input":null}})
    )
    .is_err());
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
    let handler = Arc::new(RpcHandler {
        procedures,
        ctx_fn: |_| (),
        subscriptions: Mutex::default(),
        supervised_limit: Arc::new(ConcurrencyLimiter::new(1)),
        phantom: Default::default(),
    });
    let result = handler.clone().handle_rpc_impl(
        webview.as_ref().window(),
        Channel::new(|_| panic!("idle stream emitted a frame")),
        Request::Start {
            path: "idle".into(),
            kind: "subscription".into(),
            input: None,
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
