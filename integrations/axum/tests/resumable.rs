#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]

use std::{
    future::ready,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, header},
};
use futures_util::{StreamExt, stream};
use rspc::{
    ContextHeader, ContextHeaderError, Error, LastEventId, Procedure, ProcedureError,
    ResolverError, Router, Tracked, middleware::Layer,
};
use rspc_axum::{Endpoint, ResponseMeta, ResponseMetaError};
use serde::Serialize;
use serde_json::{Value, json};
use specta::Type;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use tower::ServiceExt;

#[derive(Debug, Serialize, Type)]
#[serde(tag = "code")]
enum FeedError {
    CursorExpired,
}

impl Error for FeedError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

struct AuthHeader(String);

impl ContextHeader for AuthHeader {
    const KEY: &'static str = "auth";
    const HEADER: &'static str = "authorization";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        raw.strip_prefix("Bearer ")
            .filter(|t| !t.is_empty())
            .map(|t| Self(t.to_owned()))
            .ok_or_else(|| ContextHeaderError::unauthorized("missing Bearer token"))
    }
}

/// Sets its flag when dropped.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

const DONE: &str = "data: {\"type\":\"done\"}\n\n";

/// Send one request to `/rspc/{path}` (a `POST` carries a `null` input). Returns the summary
/// `"<status>; <Cache-Control>; Vary: <Vary or ->"` and the body.
async fn send(
    app: &axum::Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
) -> (String, String) {
    let mut req = Request::builder()
        .method(&method)
        .uri(format!("/rspc/{path}"));
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    let body = if method == Method::POST {
        req = req.header(header::CONTENT_TYPE, "application/json");
        Body::from(r#"{"input":null}"#)
    } else {
        Body::empty()
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let text = |name| {
        resp.headers()
            .get(name)
            .map_or("-", |v| v.to_str().unwrap())
    };
    let head = format!(
        "{}; {}; Vary: {}",
        resp.status().as_u16(),
        text(header::CACHE_CONTROL),
        text(header::VARY)
    );
    let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    (head, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn axum_resumable_get_post_headers_precedence_and_error_paths() {
    let ctx_calls = Arc::new(AtomicUsize::new(0));
    let ctx_calls_clone = Arc::clone(&ctx_calls);
    let bad_id_dropped = Arc::new(AtomicBool::new(false));
    let bad_id_dropped_clone = Arc::clone(&bad_id_dropped);

    let router = Router::<()>::new()
        .query("q", |_: ()| async { Ok::<_, FeedError>(1u32) })
        .mutation("m", |_: ()| async { Ok::<_, FeedError>(1u32) })
        .subscription("plain", |_: ()| async {
            Ok::<_, FeedError>(stream::iter([Ok(1u32)]))
        })
        .subscription("feed", |_: (), last: LastEventId| async move {
            let start = match last.parse::<u32>() {
                Ok(None) => 0,
                Ok(Some(n)) if n <= 5 => n,
                _ => return Err(FeedError::CursorExpired),
            };
            let mut items = Vec::new();
            for seq in (start + 1)..=3 {
                items.push(Ok(Tracked::new(seq, format!("ev-{seq}"))));
                if seq == 1 {
                    items.push(Ok(Tracked::untracked("ephemeral".to_owned())));
                }
            }
            Ok(stream::iter(items))
        })
        .procedure(
            "authedFeed",
            Procedure::builder::<FeedError>()
                .with(
                    Layer::<(), String, AuthHeader, std::convert::Infallible>::map(
                        |_, auth: AuthHeader| async move { Ok(auth.0) },
                    ),
                )
                .subscription_with_last_event_id(|user: String, _: (), last| async move {
                    let from = last.get().unwrap_or("start").to_owned();
                    Ok(stream::iter([Ok(Tracked::new(
                        "s1",
                        format!("{user}:{from}"),
                    ))]))
                }),
        )
        .procedure(
            "badEmit",
            Procedure::builder::<FeedError>().subscription_with_last_event_id(
                move |_, _: (), _last| {
                    // The stream owns the guard, so dropping the producer sets the flag.
                    let guard = DropFlag(Arc::clone(&bad_id_dropped_clone));
                    let items = [Tracked::new("bad\nid", 1u32), Tracked::new("2", 2)];
                    ready(Ok(
                        stream::iter(items.map(Ok)).scan(guard, |_, item| ready(Some(item)))
                    ))
                },
            ),
        );

    let (procedures, _) = router.build().unwrap();
    let app = Endpoint::new(procedures, move |()| {
        ctx_calls_clone.fetch_add(1, Ordering::SeqCst);
    })
    .mount("/rspc");

    // A fresh GET stream emits `id:` for tracked items only (never for untracked items or
    // `done`), is private, and varies on `Last-Event-ID`.
    let (head, body) = send(&app, Method::GET, "feed", &[]).await;
    assert_eq!(
        head,
        "200; private, no-store, no-transform; Vary: Last-Event-ID"
    );
    assert_eq!(
        body,
        concat!(
            "id: 1\ndata: {\"type\":\"ok\",\"data\":\"ev-1\"}\n\n",
            "data: {\"type\":\"ok\",\"data\":\"ephemeral\"}\n\n",
            "id: 2\ndata: {\"type\":\"ok\",\"data\":\"ev-2\"}\n\n",
            "id: 3\ndata: {\"type\":\"ok\",\"data\":\"ev-3\"}\n\n",
            "data: {\"type\":\"done\"}\n\n",
        )
    );

    // A POST stream with Last-Event-ID replays after seq 2 and omits `Vary`.
    let (head, body) = send(&app, Method::POST, "feed", &[("Last-Event-ID", "2")]).await;
    assert_eq!(head, "200; private, no-store, no-transform; Vary: -");
    assert_eq!(
        body,
        format!("id: 3\ndata: {{\"type\":\"ok\",\"data\":\"ev-3\"}}\n\n{DONE}")
    );

    // A resumable GET stream behind a ContextHeader follows SSE-01/RESUME-03, while its
    // pre-stream JSON rejection varies on both the context header and Last-Event-ID.
    let authed = [("authorization", "Bearer ada"), ("Last-Event-ID", "c9")];
    let (head, body) = send(&app, Method::GET, "authedFeed", &authed).await;
    assert_eq!(
        head,
        "200; private, no-store, no-transform; Vary: Last-Event-ID"
    );
    assert!(body.contains("id: s1\ndata: {\"type\":\"ok\",\"data\":\"ada:c9\"}\n\n"));
    let (head, _) = send(&app, Method::GET, "authedFeed", &authed[1..]).await;
    assert_eq!(
        head,
        "401; private, no-store; Vary: authorization, Last-Event-ID"
    );

    // A pre-stream domain error (CursorExpired) is a private 422 JSON response.
    let (head, body) = send(&app, Method::GET, "feed", &[("Last-Event-ID", "999")]).await;
    assert_eq!(head, "422; private, no-store; Vary: Last-Event-ID");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({ "type": "error", "error": { "code": "CursorExpired" } })
    );

    // `400 BadInput` that never echoes the header value and never runs `ctx_fn`:
    // - ORD-01 step 5a: an invalid Last-Event-ID precedes a missing required ContextHeader (401);
    // - Last-Event-ID on a query, a mutation, or a non-resumable subscription;
    // - duplicate Last-Event-ID headers.
    let before_ctx = ctx_calls.load(Ordering::SeqCst);
    let rejected: [(Method, &str, &[&str]); 5] = [
        (Method::GET, "authedFeed", &["bad id with spaces"]),
        (Method::GET, "q", &["SECRET_CURSOR_42"]),
        (Method::POST, "m", &["SECRET_CURSOR_42"]),
        (Method::GET, "plain", &["SECRET_CURSOR_42"]),
        (Method::GET, "feed", &["1", "2"]),
    ];
    for (method, path, ids) in rejected {
        let headers: Vec<_> = ids.iter().map(|id| ("Last-Event-ID", *id)).collect();
        let (head, body) = send(&app, method, path, &headers).await;
        assert!(head.starts_with("400;"), "path {path}: {head}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["code"], "BadInput", "path {path}");
        assert!(ids.iter().all(|id| id.len() == 1 || !body.contains(id)));
    }
    assert_eq!(ctx_calls.load(Ordering::SeqCst), before_ctx);

    // A mid-stream invalid emitted ID is a terminal Internal frame without an `id:` line, and
    // the producer is dropped.
    let (head, body) = send(&app, Method::GET, "badEmit", &[]).await;
    assert!(head.starts_with("200;"));
    assert_eq!(
        body,
        "data: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
    );
    assert!(bad_id_dropped.load(Ordering::SeqCst));

    // ResponseMeta reserves `last-event-id`.
    assert_eq!(
        ResponseMeta::default().set("last-event-id", "1"),
        Err(ResponseMetaError::Reserved)
    );
}

#[tokio::test]
async fn axum_live_tcp_midstream_drop_and_drop_before_done_replay_cleanly() {
    let gate = Arc::new(Notify::new());
    let gate_sub = Arc::clone(&gate);

    let router = Router::<()>::new().subscription("log", move |_: (), last: LastEventId| {
        let gate = Arc::clone(&gate_sub);
        async move {
            let start = last.parse::<u32>().unwrap_or(None).unwrap_or(0);
            let s = stream::unfold((start + 1, false), move |(seq, pause)| {
                let gate = Arc::clone(&gate);
                async move {
                    if pause {
                        // Pause briefly so the test can drop TCP right after item 2 or right before done.
                        let _ =
                            tokio::time::timeout(Duration::from_millis(80), gate.notified()).await;
                    }
                    if seq > 4 {
                        return None;
                    }
                    let next_pause = seq == 2 || seq == 4;
                    Some((
                        Ok::<_, FeedError>(Tracked::new(seq, seq * 10)),
                        (seq + 1, next_pause),
                    ))
                }
            });
            Ok::<_, FeedError>(s)
        }
    });

    let (procedures, _) = router.build().unwrap();
    let app = Endpoint::new(procedures, |()| ()).mount("/rspc");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Raw HTTP/1.1 GET that reads until `stop_on` appears (or EOF), then closes the TCP socket.
    let raw_get_until = async |last_id: Option<&str>, stop_on: Option<&str>| {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET /rspc/log HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(id) = last_id {
            req.push_str(&format!("Last-Event-ID: {id}\r\n"));
        }
        req.push_str("\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();

        let mut out = String::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            out.push_str(&String::from_utf8_lossy(&buf[..n]));
            if n == 0 || stop_on.is_some_and(|needle| out.contains(needle)) {
                return out;
            }
        }
    };
    let frame = |seq: u32| {
        format!(
            "id: {seq}\ndata: {{\"type\":\"ok\",\"data\":{}}}\n\n",
            seq * 10
        )
    };

    // Drop mid-stream right after seq 2.
    let part1 = raw_get_until(None, Some(&frame(2))).await;
    assert!(part1.contains(&frame(1)) && part1.contains(&frame(2)));
    assert!(!part1.contains("id: 3"));

    // Resume from seq 2, then drop right after seq 4 BEFORE `done` arrives.
    let part2 = raw_get_until(Some("2"), Some(&frame(4))).await;
    assert!(part2.contains(&frame(3)) && part2.contains(&frame(4)));
    assert!(!part2.contains(r#""type":"done""#));

    // Resume from seq 4: receives ONLY `done` with zero duplicates!
    gate.notify_waiters();
    let part3 = raw_get_until(Some("4"), None).await;
    assert!(!part3.contains("id:"));
    assert!(part3.contains(DONE));

    server.abort();
}
