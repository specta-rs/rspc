#![allow(clippy::unwrap_used)]

use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

use axum::{body::Body, extract::Request, response::Response};
use futures_util::{stream, FutureExt};
use http_body_util::BodyExt;
use rspc::{Procedure, Router};
use rspc_axum::Endpoint;
use rspc_procedure::Procedures;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tower::ServiceExt;

const BUDGET: Duration = Duration::from_secs(5);

fn post(path: &str, body: impl Into<Body>) -> Request {
    Request::post(path)
        .header("content-type", "application/json")
        .body(body.into())
        .unwrap()
}

fn get(path: &str) -> Request {
    Request::get(path).body(Body::empty()).unwrap()
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[derive(Default)]
struct Counter {
    started: Notify,
    release: Notify,
    writes: AtomicUsize,
    contexts: AtomicUsize,
}

#[derive(Clone, Copy)]
enum Scope {
    Endpoint,
    Router,
    Separate,
}

fn counter(version: u32, scope: Scope) -> Procedures<Arc<Counter>> {
    let router = Router::new().procedure(
        "read",
        Procedure::builder::<String>().query(move |ctx: Arc<Counter>, ()| async move {
            Ok((version, ctx.writes.load(SeqCst)))
        }),
    );
    let mut router = match scope {
        Scope::Router => router.max_concurrent_mutations(Some(1)),
        _ => router,
    };
    for key in ["add", "other"] {
        let builder = Procedure::builder::<String>();
        let builder = match scope {
            Scope::Separate => builder.max_concurrent_mutations(Some(1)),
            _ => builder,
        };
        router = router.procedure(
            key,
            builder.mutation(move |ctx: Arc<Counter>, ()| async move {
                if version == 1 {
                    ctx.started.notify_one();
                    ctx.release.notified().await;
                }
                Ok(ctx.writes.fetch_add(1, SeqCst) + 1)
            }),
        );
    }
    router.build().unwrap().0
}

#[tokio::test(start_paused = true)]
async fn replacement_keeps_state_and_detached_writes_count_against_rebuilt_limits() {
    for scope in [Scope::Endpoint, Scope::Router, Scope::Separate] {
        let state = Arc::new(Counter::default());
        let root = state.clone();
        let (app, mut publisher) = Endpoint::new(counter(1, scope), move |()| {
            root.contexts.fetch_add(1, SeqCst);
            root.clone()
        })
        .supervise_mutations(true)
        .max_concurrent_mutations(Some(1))
        .mount_replaceable("/rpc");
        let write = |path| app.clone().oneshot(post(path, r#"{"input":null}"#));
        let mut pending = Box::pin(write("/rpc/add"));
        assert!(pending.as_mut().now_or_never().is_none());
        state.started.notified().await;
        drop(pending); // Disconnect after dispatch. Only supervision owns the write.

        let retired = publisher.replace(counter(2, scope)).unwrap();
        assert_eq!(retired.in_flight_mutations(), 1);
        assert!(!retired.drain_timeout(BUDGET).await);
        assert_eq!(publisher.shutdown_handle().in_flight_mutations(), 0);
        let blocked = match scope {
            Scope::Separate => "/rpc/add",
            _ => "/rpc/other",
        };
        assert_eq!(write(blocked).await.unwrap().status(), 503);
        assert_eq!(state.contexts.load(SeqCst), 1);
        let read = || app.clone().oneshot(get("/rpc/read"));
        assert_eq!(
            json_body(read().await.unwrap()).await["data"],
            json!([2, 0])
        );

        state.release.notify_one();
        assert!(retired.drain_timeout(BUDGET).await);
        assert_eq!(
            json_body(read().await.unwrap()).await["data"],
            json!([2, 1])
        );
        assert_eq!(json_body(write(blocked).await.unwrap()).await["data"], 2);
        assert_eq!(state.writes.load(SeqCst), 2);
    }
}

#[tokio::test]
async fn incompatible_limit_groups_leave_the_previous_handlers_live() {
    for (old, new) in [
        (Scope::Router, Scope::Separate),
        (Scope::Separate, Scope::Router),
    ] {
        let (app, mut publisher) =
            Endpoint::new(counter(1, old), |()| Arc::new(Counter::default()))
                .mount_replaceable("/rpc");
        assert!(publisher.replace(counter(2, new)).is_err());
        let res = app.oneshot(get("/rpc/read")).await.unwrap();
        assert_eq!(json_body(res).await["data"], json!([1, 0]));
    }
}

#[tokio::test(start_paused = true)]
async fn full_drain_counts_body_and_query_until_their_futures_are_dropped() {
    let held = Arc::new(());
    let root = held.clone();
    let procedures = Router::new()
        .procedure(
            "wait",
            Procedure::builder::<String>().query(|ctx: Arc<()>, ()| async move {
                let _held = ctx;
                std::future::pending::<Result<(), String>>().await
            }),
        )
        .build()
        .unwrap()
        .0;
    let (app, shutdown) =
        Endpoint::new(procedures, move |()| root.clone()).mount_with_shutdown("/rpc");
    let mut read = Box::pin(app.clone().oneshot(get("/rpc/wait")));
    let body = Body::from_stream(stream::pending::<Result<String, Infallible>>());
    let mut upload = Box::pin(app.clone().oneshot(post("/rpc/wait", body)));
    assert!(read.as_mut().now_or_never().is_none());
    assert!(upload.as_mut().now_or_never().is_none());
    assert!(shutdown.shutdown_timeout(BUDGET).await);
    assert!(read.as_mut().now_or_never().is_none());
    assert_eq!(Arc::strong_count(&held), 3);
    let mut drain = Box::pin(shutdown.drain_timeout(BUDGET));
    assert!(drain.as_mut().now_or_never().is_none());
    assert_eq!(read.await.unwrap().status(), 503);
    assert_eq!(Arc::strong_count(&held), 2);
    assert!(drain.as_mut().now_or_never().is_none());
    assert_eq!(upload.await.unwrap().status(), 503);
    assert!(drain.await);
    assert_eq!(app.oneshot(get("/rpc/wait")).await.unwrap().status(), 503);
}

#[tokio::test(start_paused = true)]
async fn replacement_cancels_pending_extraction_before_a_write_can_start() {
    struct Pending;
    impl axum::extract::FromRequestParts<()> for Pending {
        type Rejection = Infallible;
        async fn from_request_parts(
            _: &mut axum::http::request::Parts,
            _: &(),
        ) -> Result<Self, Self::Rejection> {
            std::future::pending().await
        }
    }

    let (app, mut publisher) = Endpoint::new(counter(1, Scope::Endpoint), |_: Pending| {
        Arc::new(Counter::default())
    })
    .supervise_mutations(true)
    .mount_replaceable("/rpc");
    let mut write = Box::pin(app.oneshot(post("/rpc/add", r#"{"input":null}"#)));
    assert!(write.as_mut().now_or_never().is_none());
    let retired = publisher.replace(counter(2, Scope::Endpoint)).unwrap();
    assert_eq!(retired.in_flight_mutations(), 1);
    assert!(!retired.drain_timeout(BUDGET).await);
    assert_eq!(write.await.unwrap().status(), 503);
    assert!(retired.drain_timeout(BUDGET).await);
}

#[tokio::test(start_paused = true)]
async fn drain_waits_for_backpressured_sse_until_disconnect_or_terminal_frame() {
    let procedures = Router::new()
        .procedure(
            "idle",
            Procedure::builder::<String>()
                .subscription(|(), ()| async { Ok(stream::pending::<Result<(), String>>()) }),
        )
        .build()
        .unwrap()
        .0;
    let (app, mut publisher) = Endpoint::new(procedures.clone(), |()| ()).mount_replaceable("/rpc");
    let open = || app.clone().oneshot(get("/rpc/idle"));
    let mut body = open().await.unwrap().into_body();
    let stalled = open().await.unwrap().into_body();
    assert!(body.frame().now_or_never().is_none());
    let retired = publisher.replace(procedures).unwrap();
    assert!(!retired.drain_timeout(BUDGET).await);
    let mut drain = Box::pin(retired.drain_timeout(BUDGET));
    drop(stalled);
    assert!(drain.as_mut().now_or_never().is_none());
    let terminal = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(std::str::from_utf8(&terminal)
        .unwrap()
        .contains("Unavailable"));
    assert!(drain.await); // No need to poll EOF or release the network body.
    assert!(body.frame().await.is_none());
    let mut reconnected = open().await.unwrap().into_body();
    assert!(reconnected.frame().now_or_never().is_none());
    drop(reconnected);
    assert!(publisher.shutdown_handle().drain_timeout(BUDGET).await);
}
