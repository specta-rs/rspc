//! How `tower-http` timeout and compression layers behave around a mounted endpoint.
//!
//! These back the "Tower layers around the endpoint" section of the crate docs. The durations
//! leave wide margins so a slow machine cannot change an outcome.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{net::SocketAddr, time::Duration};

use axum::http::StatusCode;
use futures_util::{StreamExt, stream};
use rspc::{Procedure, Router};
use rspc_axum::Endpoint;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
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

/// `ticks` yields forever, `idle` yields once and then stays open, `slow` answers after
/// `slow`, and `large` returns a body big enough to be worth compressing.
fn endpoint(keep_alive: Duration, slow: Duration) -> axum::Router {
    let (procedures, _) = Router::<()>::new()
        .procedure(
            "ticks",
            Procedure::builder::<String>().subscription(|_, _: ()| async move {
                Ok(stream::unfold(0u32, |n| async move {
                    if n > 0 {
                        tokio::time::sleep(TICK).await;
                    }
                    Some((Ok::<_, String>(n), n + 1))
                })
                .boxed())
            }),
        )
        .procedure(
            "idle",
            Procedure::builder::<String>().subscription(|_, _: ()| async move {
                Ok(stream::once(async { Ok::<_, String>(0u32) })
                    .chain(stream::pending())
                    .boxed())
            }),
        )
        .procedure(
            "slow",
            Procedure::builder::<String>().query(move |_, _: ()| async move {
                tokio::time::sleep(slow).await;
                Ok("done")
            }),
        )
        .procedure(
            "large",
            Procedure::builder::<String>()
                .query(|_, _: ()| async move { Ok("x".repeat(8 * 1024)) }),
        )
        .build()
        .unwrap();
    Endpoint::new(procedures, |()| ())
        .keep_alive(keep_alive)
        .mount("/rspc")
}

async fn serve(app: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Everything read from one response within the observation window.
struct Observed {
    raw: Vec<u8>,
    /// When the server closed the connection, if it did within the window.
    closed_after: Option<Duration>,
    /// When the last bytes arrived.
    last_read: Duration,
}

impl Observed {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    fn head(&self) -> String {
        let text = self.text();
        text.split("\r\n\r\n")
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    fn ok_frames(&self) -> usize {
        self.text().matches(r#""type":"ok""#).count()
    }
}

async fn observe(addr: SocketAddr, path: &str, headers: &str, window: Duration) -> Observed {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n");
    tcp.write_all(request.as_bytes()).await.unwrap();

    let start = Instant::now();
    let mut observed = Observed {
        raw: Vec::new(),
        closed_after: None,
        last_read: Duration::ZERO,
    };
    let mut buf = [0u8; 4096];
    loop {
        match timeout_at(start + window, tcp.read(&mut buf)).await {
            Err(_) => break,
            Ok(Ok(0) | Err(_)) => {
                observed.closed_after = Some(start.elapsed());
                break;
            }
            Ok(Ok(n)) => {
                observed.last_read = start.elapsed();
                observed.raw.extend_from_slice(&buf[..n]);
            }
        }
    }
    observed
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_layer_bounds_headers_but_leaves_open_streams_alone() {
    let limit = Duration::from_millis(300);
    let app = endpoint(Duration::from_secs(15), limit * 3).layer(TimeoutLayer::with_status_code(
        StatusCode::REQUEST_TIMEOUT,
        limit,
    ));
    let addr = serve(app).await;

    // A stream that opened in time keeps delivering long after the layer's timeout.
    for path in ["/rspc/ticks", "/rspc/idle"] {
        let stream = observe(addr, path, "", limit * 3).await;
        assert!(stream.head().starts_with("http/1.1 200"), "{path}");
        assert_eq!(stream.closed_after, None, "{path} was cut by TimeoutLayer");
    }
    let ticks = observe(addr, "/rspc/ticks", "", limit * 3).await;
    assert!(ticks.last_read > limit * 2, "{:?}", ticks.last_read);
    assert!(ticks.ok_frames() > 3, "{}", ticks.text());

    // A call that has not produced headers in time gets the layer's bare status: no envelope.
    let slow = observe(addr, "/rspc/slow", "", limit * 5).await;
    assert!(slow.head().starts_with("http/1.1 408"), "{}", slow.text());
    assert!(slow.head().contains("content-length: 0"), "{}", slow.text());
    assert!(!slow.text().contains("\"type\""), "{}", slow.text());
}

#[tokio::test(flavor = "multi_thread")]
async fn endpoint_timeout_keeps_the_typed_envelope() {
    let limit = Duration::from_millis(100);
    let (procedures, _) = Router::<()>::new()
        .procedure(
            "slow",
            Procedure::builder::<String>().query(|_, _: ()| async move {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("done")
            }),
        )
        .build()
        .unwrap();
    let app = Endpoint::new(procedures, |()| ())
        .timeout(Some(limit))
        .mount("/rspc");
    let slow = observe(serve(app).await, "/rspc/slow", "", limit * 30).await;
    assert!(slow.head().starts_with("http/1.1 504"), "{}", slow.text());
    assert!(
        slow.text().contains(r#""type":"failure","code":"Timeout""#),
        "{}",
        slow.text()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn response_body_timeout_layer_cuts_streams_idle_longer_than_keep_alive() {
    let idle_limit = Duration::from_millis(500);
    let window = idle_limit * 3;

    // The default 15 s keep-alive is longer than the idle limit, so a quiet stream is cut.
    let app = endpoint(Duration::from_secs(15), Duration::ZERO)
        .layer(ResponseBodyTimeoutLayer::new(idle_limit));
    let quiet = observe(serve(app).await, "/rspc/idle", "", window * 2).await;
    assert_eq!(quiet.ok_frames(), 1);
    let closed = quiet.closed_after.expect("idle stream should be cut");
    assert!(closed >= idle_limit, "{closed:?}");

    // A keep-alive shorter than the idle limit keeps the same stream open.
    let app = endpoint(Duration::from_millis(50), Duration::ZERO)
        .layer(ResponseBodyTimeoutLayer::new(idle_limit));
    let kept = observe(serve(app).await, "/rspc/idle", "", window).await;
    assert_eq!(kept.closed_after, None);
    assert!(kept.text().contains(": keepalive"), "{}", kept.text());
}

#[tokio::test(flavor = "multi_thread")]
async fn response_body_deadline_layer_cuts_every_stream_it_wraps() {
    let deadline = Duration::from_millis(300);
    let window = deadline * 6;

    // An active stream is still cut at the deadline.
    let app = endpoint(Duration::from_secs(15), Duration::ZERO)
        .layer(ResponseBodyDeadlineLayer::new(deadline));
    let cut = observe(serve(app).await, "/rspc/ticks", "", window).await;
    assert!(cut.ok_frames() > 0);
    let closed = cut.closed_after.expect("stream should be cut");
    assert!(closed >= deadline, "{closed:?}");

    // `Router::layer` only wraps routes added before it, so merge the endpoint afterwards.
    let app = axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .layer(ResponseBodyDeadlineLayer::new(deadline))
        .merge(endpoint(Duration::from_secs(15), Duration::ZERO));
    let kept = observe(serve(app).await, "/rspc/ticks", "", deadline * 3).await;
    assert_eq!(kept.closed_after, None);
    assert!(kept.last_read > deadline * 2, "{:?}", kept.last_read);
}

#[tokio::test(flavor = "multi_thread")]
async fn compression_layer_must_keep_excluding_sse() {
    let window = TICK * 10;
    let app = || endpoint(Duration::from_secs(15), Duration::ZERO);

    // The default predicate already skips `text/event-stream`.
    let addr = serve(app().layer(CompressionLayer::new())).await;
    let stream = observe(addr, "/rspc/ticks", GZIP, window).await;
    assert!(
        !stream.head().contains("content-encoding"),
        "{}",
        stream.head()
    );
    assert!(stream.ok_frames() > 1, "{}", stream.text());

    // `compress_when` replaces the default, so a custom predicate compresses SSE again.
    let layer = CompressionLayer::new().compress_when(SizeAbove::new(1024));
    let stream = observe(serve(app().layer(layer)).await, "/rspc/ticks", GZIP, window).await;
    assert!(
        stream.head().contains("content-encoding: gzip"),
        "{}",
        stream.head()
    );

    // The documented recipe: a custom predicate that still excludes SSE.
    let layer =
        CompressionLayer::new().compress_when(SizeAbove::new(1024).and(NotForContentType::SSE));
    let addr = serve(app().layer(layer)).await;
    let stream = observe(addr, "/rspc/ticks", GZIP, window).await;
    assert!(
        !stream.head().contains("content-encoding"),
        "{}",
        stream.head()
    );
    assert!(stream.ok_frames() > 1, "{}", stream.text());
    // JSON responses above the size threshold are still compressed.
    let large = observe(addr, "/rspc/large", GZIP, window * 5).await;
    assert!(
        large.head().contains("content-encoding: gzip"),
        "{}",
        large.head()
    );
}
