#![cfg(feature = "upload")]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::Request,
};
use futures_util::{StreamExt, stream};
use rspc_axum::upload::{self, Config, ContextHeaderParseError, Error, Stage};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::ServiceExt;

const HEAD: &str = "--abc\r\nContent-Disposition: form-data; name=\"meta\"\r\n\r\n42\r\n--abc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x\"\r\n\r\n";
const END: &str = "\r\n--abc--\r\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanicAt {
    Authenticate,
    Begin,
    Write,
    Commit,
}

#[derive(Default)]
struct Log {
    writes: AtomicUsize,
    commits: AtomicUsize,
    discarded: AtomicUsize,
    writing: Notify,
    block: bool,
    fail_write: bool,
    stall_commit: bool,
    panic_at: Option<PanicAt>,
}

struct Pending {
    log: Arc<Log>,
    data: Option<Vec<u8>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.data.is_some() {
            self.log.discarded.fetch_add(1, SeqCst);
        }
    }
}

impl Stage for Pending {
    type Output = Vec<u8>;
    type Error = ();

    async fn write(&mut self, bytes: Bytes) -> Result<(), Error<Self::Error>> {
        self.log.writes.fetch_add(1, SeqCst);
        self.log.writing.notify_one();
        assert_ne!(self.log.panic_at, Some(PanicAt::Write));
        if self.log.block {
            std::future::pending::<()>().await;
        }
        if self.log.fail_write {
            return Err(Error::internal(io::Error::other("private storage details")));
        }
        self.data.as_mut().unwrap().extend_from_slice(&bytes);
        Ok(())
    }

    async fn commit(mut self) -> Result<Vec<u8>, Error<Self::Error>> {
        assert_ne!(self.log.panic_at, Some(PanicAt::Commit));
        if self.log.stall_commit {
            std::future::pending::<()>().await;
        }
        self.log.commits.fetch_add(1, SeqCst);
        Ok(self.data.take().unwrap())
    }
}

fn app(log: &Arc<Log>, config: Config) -> Router {
    let log = log.clone();
    Router::new().route(
        "/",
        upload::route(
            config,
            move |headers| {
                assert_ne!(log.panic_at, Some(PanicAt::Authenticate));
                let log = log.clone();
                async move {
                    headers
                        .contains_key("authorization")
                        .then_some(log)
                        .ok_or_else(|| ContextHeaderParseError::unauthorized("missing"))
                }
            },
            |log, id: u32| async move {
                assert_eq!(id, 42);
                assert_ne!(log.panic_at, Some(PanicAt::Begin));
                Ok(Pending {
                    log,
                    data: Some(vec![]),
                })
            },
        ),
    )
}

fn request(body: impl Into<Body>) -> Request<Body> {
    Request::post("/")
        .header("content-type", "multipart/form-data; boundary=abc")
        .header("authorization", "test")
        .header("x-rspc-upload", "1")
        .body(body.into())
        .unwrap()
}

async fn send(router: &Router, req: Request<Body>, status: u16) -> Value {
    let response = router.clone().oneshot(req).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(actual, status, "{json}");
    json
}

#[tokio::test]
async fn callback_panics_return_fixed_internal_and_drop_unpublished_stages() {
    for (at, staged) in [
        (PanicAt::Authenticate, false),
        (PanicAt::Begin, false),
        (PanicAt::Write, true),
        (PanicAt::Commit, true),
    ] {
        let log = Arc::new(Log {
            panic_at: Some(at),
            ..Log::default()
        });
        let router = app(
            &log,
            Config {
                concurrency: 1,
                ..Config::default()
            },
        );
        // A second request also reaches the callback only if the permit was released.
        for attempt in 1..=2 {
            let reply = send(&router, request(format!("{HEAD}bytes{END}")), 500).await;
            assert_eq!(
                reply,
                json!({"type":"failure","code":"Internal","message":"internal server error"})
            );
            assert_eq!(log.commits.load(SeqCst), 0);
            assert_eq!(log.discarded.load(SeqCst), if staged { attempt } else { 0 });
        }
    }
}

#[tokio::test]
async fn rejects_headers_and_auth_before_reading_any_bytes() {
    let router = app(&Arc::default(), Config::default());
    for (name, status) in [
        ("authorization", 401),
        ("x-rspc-upload", 403),
        ("origin", 403),
        ("content-type", 415),
    ] {
        let mut req = request(Body::from_stream(stream::poll_fn(
            |_| -> std::task::Poll<Option<io::Result<Bytes>>> { panic!("polled body") },
        )));
        req.headers_mut().remove(name);
        if name == "origin" {
            req.headers_mut()
                .insert(name, "https://other.example".parse().unwrap());
        }
        assert_eq!(send(&router, req, status).await["type"], "failure");
    }
}

#[tokio::test]
async fn binary_is_streamed_across_arbitrary_frame_boundaries() {
    let log = Arc::default();
    let router = app(
        &log,
        Config {
            origin: Some("https://app.example".into()),
            ..Config::default()
        },
    );
    let data = [0, 0xff, 0xfe, 13, 10, 0x89, 80, 78, 71].repeat(500);
    let wire = [HEAD.as_bytes(), &data, END.as_bytes()].concat();
    let body = Body::from_stream(stream::iter(
        wire.into_iter().map(|b| Ok::<_, io::Error>(vec![b])),
    ));
    let mut req = request(body);
    req.headers_mut()
        .insert("origin", "https://app.example".parse().unwrap());
    assert_eq!(
        send(&router, req, 200).await,
        json!({"type":"ok","data":data})
    );
    assert!(log.writes.load(SeqCst) > 1);
    assert_eq!(log.commits.load(SeqCst), 1);
    assert_eq!(log.discarded.load(SeqCst), 0);
}

#[tokio::test]
async fn metadata_and_file_shape_are_validated_before_staging() {
    let log = Arc::default();
    let router = app(&log, Config::default());
    for head in [
        HEAD.replace("42", "null"),
        HEAD.replace("form-data", "attachment"),
        HEAD.replace("42", "{"),
        HEAD.replace("meta", "file"),
        HEAD.replace("file\"", "meta\""),
        HEAD.replace("; filename=\"x\"", ""),
    ] {
        send(&router, request(format!("{head}x{END}")), 400).await;
    }
    let router = app(
        &log,
        Config {
            metadata_bytes: 1,
            ..Config::default()
        },
    );
    send(&router, request(format!("{HEAD}x{END}")), 413).await;
    assert_eq!(log.discarded.load(SeqCst) + log.commits.load(SeqCst), 0);
}

fn split(last: io::Result<Bytes>) -> Body {
    Body::from_stream(stream::iter([
        Ok(Bytes::from(format!("{HEAD}already staged"))),
        last,
    ]))
}

#[tokio::test]
async fn invalid_end_or_limits_rollback_even_after_staging() {
    let log = Arc::default();
    let router = app(&log, Config::default());
    for tail in [
        Ok(Bytes::from(format!(
            "\r\n--abc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"extra\"\r\n\r\nx{END}"
        ))),
        Ok(Bytes::from_static(b"\r\n--abc\r\nbroken")),
        Ok(Bytes::from_static(b"\r\n--abc--oops")),
        Err(io::Error::other("connection reset")),
    ] {
        send(&router, request(split(tail)), 400).await;
    }
    for config in [
        Config {
            file_bytes: 14,
            ..Config::default()
        },
        Config {
            total_bytes: HEAD.len() + 14,
            ..Config::default()
        },
    ] {
        let router = app(&log, config);
        send(
            &router,
            request(split(Ok(Bytes::from(format!("x{END}"))))),
            413,
        )
        .await;
    }
    assert!(log.writes.load(SeqCst) >= 6);
    assert_eq!(log.discarded.load(SeqCst), 6);
    assert_eq!(log.commits.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn clean_http_eof_is_required_and_cancellation_releases_the_permit() {
    let log = Arc::default();
    let router = app(
        &log,
        Config {
            concurrency: 1,
            ..Config::default()
        },
    );
    let stalled = || {
        request(Body::from_stream(
            stream::iter([Ok::<_, io::Error>(format!("{HEAD}partial{END}"))])
                .chain(stream::pending()),
        ))
    };
    let task = tokio::spawn(router.clone().oneshot(stalled()));
    log.writing.notified().await;
    send(&router, request(""), 503).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    send(&router, stalled(), 504).await;
    assert_eq!(log.discarded.load(SeqCst), 2);
    assert_eq!(log.commits.load(SeqCst), 0);
    send(&router, request(format!("{HEAD}done{END}")), 200).await;
}

#[tokio::test(start_paused = true)]
async fn slow_storage_applies_backpressure_and_times_out() {
    let log = Arc::new(Log {
        block: true,
        ..Log::default()
    });
    let router = app(&log, Config::default());
    let first = stream::iter([Ok::<_, io::Error>(format!("{HEAD}{}", "x".repeat(4096)))]);
    let body =
        Body::from_stream(first.chain(stream::poll_fn(|_| panic!("read past blocked write"))));
    send(&router, request(body), 504).await;
    assert_eq!(log.discarded.load(SeqCst), 1);
    assert_eq!(log.commits.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn failed_write_and_timed_out_commit_discard_the_stage() {
    for (failure, status) in [
        (
            Log {
                fail_write: true,
                ..Log::default()
            },
            500,
        ),
        (
            Log {
                stall_commit: true,
                ..Log::default()
            },
            504,
        ),
    ] {
        let log = Arc::new(failure);
        let router = app(&log, Config::default());
        let reply = send(&router, request(format!("{HEAD}bytes{END}")), status).await;
        assert!(!reply.to_string().contains("private storage details"));
        assert_eq!(log.discarded.load(SeqCst), 1);
        assert_eq!(log.commits.load(SeqCst), 0);
    }
}
