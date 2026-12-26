//! Exercise the documented Tower layer behavior over real HTTP connections.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::{net::SocketAddr, time::Duration};

use axum::http::StatusCode;
use futures_util::{StreamExt, stream};
use rspc::{Procedures, Router};
use rspc_axum::Endpoint;
use support::{open, serve};
use tokio::{
    io::AsyncReadExt,
    time::{Instant, timeout_at},
};
use tower_http::{
    compression::{
        CompressionLayer,
        predicate::{NotForContentType, Predicate, SizeAbove},
    },
    timeout::{ResponseBodyDeadlineLayer, ResponseBodyTimeoutLayer, TimeoutLayer},
};

const TICK: Duration = Duration::from_millis(40);
const GZIP: &str = "Accept-Encoding: gzip\r\n";

fn procedures(slow: Duration) -> Procedures<()> {
    Router::new()
        .subscription("ticks", |()| async {
            Ok::<_, String>(stream::unfold(0u32, |n| async move {
                if n > 0 {
                    tokio::time::sleep(TICK).await;
                }
                Some((Ok(n), n + 1))
            }))
        })
        .subscription("idle", |()| async {
            Ok::<_, String>(stream::iter([Ok(0u32)]).chain(stream::pending()))
        })
        .query("slow", move |()| async move {
            tokio::time::sleep(slow).await;
            Ok::<_, String>("done")
        })
        .query("large", |()| async {
            Ok::<_, String>("x".repeat(8 * 1024))
        })
        .build()
        .unwrap()
        .0
}

fn app() -> axum::Router {
    Endpoint::new(procedures(Duration::ZERO), |()| ()).mount("/rspc")
}

#[derive(Debug)]
struct Observed {
    head: String,
    text: String,
    closed_after: Option<Duration>,
    last_read: Duration,
}

impl Observed {
    fn ok_frames(&self) -> usize {
        self.text.matches(r#""type":"ok""#).count()
    }
}

async fn observe(addr: SocketAddr, key: &str, headers: &str, window: Duration) -> Observed {
    let mut tcp = open(addr, &format!("GET /rspc/{key}"), headers).await;
    let start = Instant::now();
    let mut raw = Vec::new();
    let mut last_read = Duration::ZERO;
    let closed_after = loop {
        match timeout_at(start + window, tcp.read_buf(&mut raw)).await {
            Err(_) => break None,
            Ok(Ok(0) | Err(_)) => break Some(start.elapsed()),
            Ok(Ok(_)) => last_read = start.elapsed(),
        }
    };
    let text = String::from_utf8_lossy(&raw).into_owned();
    let head = text.split_once("\r\n\r\n").unwrap().0.to_ascii_lowercase();
    Observed {
        head,
        text,
        closed_after,
        last_read,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_layer_bounds_headers_but_leaves_open_streams_alone() {
    let limit = Duration::from_millis(300);
    let layer = TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, limit);
    let app = Endpoint::new(procedures(limit * 3), |()| ())
        .mount("/rspc")
        .layer(layer);
    let addr = serve(app).await;
    for key in ["ticks", "idle"] {
        let stream = observe(addr, key, "", limit * 3).await;
        assert!(stream.head.starts_with("http/1.1 200"), "{key}: {stream:?}");
        assert_eq!(stream.closed_after, None, "{key}");
        if key == "ticks" {
            assert!(stream.last_read > limit * 2, "{stream:?}");
            assert!(stream.ok_frames() > 3, "{stream:?}");
        }
    }

    let slow = observe(addr, "slow", "", limit * 5).await;
    assert!(slow.head.starts_with("http/1.1 408"), "{slow:?}");
    assert!(slow.head.contains("content-length: 0"), "{slow:?}");
    assert!(!slow.text.contains("\"type\""), "{slow:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn endpoint_timeout_keeps_the_typed_envelope() {
    let limit = Duration::from_millis(100);
    let app = Endpoint::new(procedures(Duration::from_secs(30)), |()| ())
        .timeout(Some(limit))
        .mount("/rspc");
    let slow = observe(serve(app).await, "slow", "", limit * 30).await;
    assert!(slow.head.starts_with("http/1.1 504"), "{slow:?}");
    assert!(
        slow.text.contains(r#""type":"failure","code":"Timeout""#),
        "{slow:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn response_body_timeout_layer_cuts_streams_idle_longer_than_keep_alive() {
    let limit = Duration::from_millis(500);
    let layer = ResponseBodyTimeoutLayer::new(limit);
    let addr = serve(app().layer(layer.clone())).await;
    let quiet = observe(addr, "idle", "", limit * 6).await;
    assert_eq!(quiet.ok_frames(), 1);
    assert!(quiet.closed_after.unwrap() >= limit, "{quiet:?}");

    let kept_alive = Endpoint::new(procedures(Duration::ZERO), |()| ())
        .keep_alive(Duration::from_millis(50))
        .mount("/rspc")
        .layer(layer);
    let kept = observe(serve(kept_alive).await, "idle", "", limit * 3).await;
    assert_eq!(kept.closed_after, None);
    assert!(kept.text.contains(": keepalive"), "{kept:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn response_body_deadline_layer_cuts_every_stream_it_wraps() {
    let deadline = Duration::from_millis(300);
    let layer = ResponseBodyDeadlineLayer::new(deadline);
    let addr = serve(app().layer(layer.clone())).await;
    let cut = observe(addr, "ticks", "", deadline * 6).await;
    assert!(cut.ok_frames() > 0);
    assert!(cut.closed_after.unwrap() >= deadline, "{cut:?}");

    // Only routes added before the layer are subject to the deadline.
    let merged = axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .layer(layer)
        .merge(app());
    let kept = observe(serve(merged).await, "ticks", "", deadline * 3).await;
    assert_eq!(kept.closed_after, None);
    assert!(kept.last_read > deadline * 2, "{kept:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn compression_layer_must_keep_excluding_sse() {
    let window = TICK * 10;
    let custom = SizeAbove::new(1024);
    let gzip = CompressionLayer::new();
    let default = app().layer(gzip.clone());
    let unguarded = app().layer(gzip.clone().compress_when(custom));
    let guarded = serve(app().layer(gzip.compress_when(custom.and(NotForContentType::SSE)))).await;

    for addr in [serve(default).await, guarded] {
        let stream = observe(addr, "ticks", GZIP, window).await;
        assert!(!stream.head.contains("content-encoding"), "{stream:?}");
        assert!(stream.ok_frames() > 1, "{stream:?}");
    }
    for (addr, key, duration) in [
        (serve(unguarded).await, "ticks", window),
        (guarded, "large", window * 5),
    ] {
        let response = observe(addr, key, GZIP, duration).await;
        assert!(
            response.head.contains("content-encoding: gzip"),
            "{response:?}"
        );
    }
}
