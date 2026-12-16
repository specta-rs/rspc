#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]

use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::http::request::Parts;
use futures_core::Stream;
use futures_util::stream;
use rspc::{
    Error, Procedure, ProcedureError, ProcedureKind, ProcedureStream, ResolverError, Router,
};
use rspc_axum::{Endpoint, SingleFlight};
use rspc_procedure::Procedure as LowLevelProcedure;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use specta::Type;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

#[derive(Debug, Serialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    NameEmpty,
    Boom { reason: String },
}

impl Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

// Bypass the typed builder to exercise the protocol's unary response checks.
fn malformed_query<S: Stream<Item = Result<u32, AppError>> + Send + 'static>(
    f: impl Fn() -> S + Send + Sync + 'static,
) -> LowLevelProcedure<()> {
    LowLevelProcedure::new(ProcedureKind::Query, move |_, _| {
        ProcedureStream::from_stream(futures_util::TryStreamExt::map_err(
            f(),
            Error::into_procedure_error,
        ))
    })
}

#[derive(Deserialize, Serialize, Type)]
struct EchoInput {
    msg: String,
}

#[derive(Type)]
struct FailingSerialize;

impl Serialize for FailingSerialize {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("secret serialization detail"))
    }
}

#[derive(Type)]
struct PanickingSerialize;

impl Serialize for PanickingSerialize {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        panic!("TOP_SECRET_SERIALIZE_PANIC");
    }
}

#[derive(Debug, Type)]
struct PanickingError;

impl Serialize for PanickingError {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        panic!("TOP_SECRET_ERR_SERIALIZE_PANIC");
    }
}

impl Error for PanickingError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

struct DropGuard(Arc<AtomicBool>);
impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct WaitThenDropStream {
    _guard: DropGuard,
    gate: Arc<Notify>,
}

impl Stream for WaitThenDropStream {
    type Item = Result<u32, AppError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let _ = &self.gate;
        Poll::Pending
    }
}

struct GatedFirstItemStream {
    gate: Arc<Notify>,
    sent: bool,
}

impl Stream for GatedFirstItemStream {
    type Item = Result<u32, AppError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.sent {
            return Poll::Ready(None);
        }
        let gate = Arc::clone(&self.gate);
        let fut = gate.notified();
        tokio::pin!(fut);
        match fut.poll(cx) {
            Poll::Ready(()) => {
                self.sent = true;
                Poll::Ready(Some(Ok(99)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A stream holding a value whose `Drop` impl panics, so dropping the procedure stream after a
/// terminal decision must be contained (ORD-03).
struct PanicDropStream {
    items: std::collections::VecDeque<Result<u32, AppError>>,
}

impl PanicDropStream {
    fn new(items: impl IntoIterator<Item = Result<u32, AppError>>) -> Self {
        Self {
            items: items.into_iter().collect(),
        }
    }
}

impl Stream for PanicDropStream {
    type Item = Result<u32, AppError>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.items.pop_front())
    }
}

impl Drop for PanicDropStream {
    fn drop(&mut self) {
        panic!("TOP_SECRET_DROP_PANIC");
    }
}

struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("response body should be valid JSON")
    }
}

async fn serve(app: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn request(addr: SocketAddr, line: &str) -> RawResponse {
    let req = format!("{line} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    send_raw(addr, &req).await
}

async fn post_json(addr: SocketAddr, path: &str, body: &str) -> RawResponse {
    let body = format!(r#"{{"input":{body}}}"#);
    post_envelope(addr, path, &body).await
}

async fn post_envelope(addr: SocketAddr, path: &str, body: &str) -> RawResponse {
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    send_raw(addr, &req).await
}

async fn send_raw(addr: SocketAddr, request: &str) -> RawResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    parse_raw_http(&raw)
}

fn parse_raw_http(raw: &[u8]) -> RawResponse {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response should contain header/body separator");
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let mut body = raw[split + 4..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut headers = Vec::new();
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k_trim = k.trim().to_string();
            let v_trim = v.trim().to_string();
            if k_trim.eq_ignore_ascii_case("transfer-encoding")
                && v_trim.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
            headers.push((k_trim, v_trim));
        }
    }

    if is_chunked {
        body = decode_chunked(&body);
    }

    RawResponse {
        status,
        headers,
        body,
    }
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&data[..pos]).unwrap().trim();
        let size = usize::from_str_radix(size_str.split(';').next().unwrap(), 16).unwrap();
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    out
}

struct TestServer {
    addr: SocketAddr,
    app_calls: Arc<AtomicUsize>,
    ctx_calls: Arc<AtomicUsize>,
    sub_dropped: Arc<AtomicBool>,
    query_dropped: Arc<AtomicBool>,
    mutation_dropped: Arc<AtomicBool>,
    head_gate: Arc<Notify>,
}

async fn spawn_test_server(body_limit: usize, keep_alive: Duration) -> TestServer {
    let app_calls = Arc::new(AtomicUsize::new(0));
    let ctx_calls = Arc::new(AtomicUsize::new(0));
    let sub_dropped = Arc::new(AtomicBool::new(false));
    let query_dropped = Arc::new(AtomicBool::new(false));
    let mutation_dropped = Arc::new(AtomicBool::new(false));
    let head_gate = Arc::new(Notify::new());

    let app_calls_q = app_calls.clone();
    let app_calls_m = app_calls.clone();
    let sub_dropped_c = sub_dropped.clone();
    let query_dropped_c = query_dropped.clone();
    let mutation_dropped_c = mutation_dropped.clone();
    let head_gate_c = head_gate.clone();

    let users = Router::<()>::new()
        .procedure(
            "get",
            Procedure::builder::<AppError>().query(move |_, input: Option<EchoInput>| {
                let calls = app_calls_q.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(input.map(|i| i.msg))
                }
            }),
        )
        .procedure(
            "create",
            Procedure::builder::<AppError>().mutation(move |_, input: EchoInput| {
                let calls = app_calls_m.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if input.msg.is_empty() {
                        return Err(AppError::NameEmpty);
                    }
                    Ok(input.msg)
                }
            }),
        );

    let router = Router::<()>::new()
        .nest("users", users)
        .procedure(
            "space key",
            Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("spaced") }),
        )
        .procedure(
            "panic.async",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                panic!("TOP_SECRET_PANIC_PAYLOAD");
                #[allow(unreachable_code)]
                Ok(())
            }),
        )
        .procedure(
            "ser.fail",
            Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok(FailingSerialize) }),
        )
        .procedure(
            "ser.panic",
            Procedure::builder::<AppError>()
                .query(|_, _: ()| async move { Ok(PanickingSerialize) }),
        )
        .procedure(
            "ser.errpanic",
            Procedure::builder::<PanickingError>()
                .query(|_, _: ()| async move { Err::<(), _>(PanickingError) }),
        )
        .procedure(
            "sub.serpanic",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::once(async {
                    Ok::<_, AppError>(PanickingSerialize)
                }))
            }),
        )
        .procedure(
            "sub.errpanic",
            Procedure::builder::<PanickingError>().subscription(|_, _: ()| async move {
                Ok(stream::once(async { Err::<u32, _>(PanickingError) }))
            }),
        )
        .procedure(
            "sub.errfirst",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::once(async {
                    Err::<u32, _>(AppError::Boom {
                        reason: "before-first".into(),
                    })
                }))
            }),
        )
        .procedure(
            "sub.droppanic.err",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(PanicDropStream::new([Err::<u32, _>(AppError::Boom {
                    reason: "drop-sub".into(),
                })]))
            }),
        )
        .procedure(
            "sub.droppanic.done",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(PanicDropStream::new([Ok::<u32, AppError>(7)]))
            }),
        )
        .procedure(
            "query.slow",
            Procedure::builder::<AppError>().query(move |_, _: ()| {
                let flag = query_dropped_c.clone();
                async move {
                    let _guard = DropGuard(flag);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok("late")
                }
            }),
        )
        .procedure(
            "mutation.slow",
            Procedure::builder::<AppError>().mutation(move |_, _: ()| {
                let flag = mutation_dropped_c.clone();
                async move {
                    let _guard = DropGuard(flag);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok("late")
                }
            }),
        )
        .procedure(
            "sub.ticks",
            Procedure::builder::<AppError>().subscription(|_, count: u32| async move {
                Ok(stream::iter((0..count).map(Ok::<_, AppError>)))
            }),
        )
        .procedure(
            "sub.error",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::iter(vec![
                    Ok(1u32),
                    Err(AppError::Boom {
                        reason: "midstream".into(),
                    }),
                    Ok(2u32),
                ]))
            }),
        )
        .procedure(
            "sub.panic",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::unfold(0u32, |s| async move {
                    if s == 0 {
                        Some((Ok(10u32), 1))
                    } else {
                        panic!("TOP_SECRET_SUB_PANIC");
                    }
                }))
            }),
        )
        .procedure(
            "sub.serfail",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::once(async { Ok::<_, AppError>(FailingSerialize) }))
            }),
        )
        .procedure(
            "sub.gated",
            Procedure::builder::<AppError>().subscription(move |_, _: ()| {
                let gate = head_gate_c.clone();
                async move { Ok(GatedFirstItemStream { gate, sent: false }) }
            }),
        )
        .procedure(
            "sub.idle",
            Procedure::builder::<AppError>().subscription(move |_, _: ()| {
                let flag = sub_dropped_c.clone();
                async move {
                    Ok(WaitThenDropStream {
                        _guard: DropGuard(flag),
                        gate: Arc::new(Notify::new()),
                    })
                }
            }),
        );

    let (mut procedures, _) = router.build().unwrap();

    procedures.insert("stream.empty".into(), malformed_query(stream::empty));
    procedures.insert(
        "stream.two".into(),
        malformed_query(|| stream::iter([Ok(1), Ok(2)])),
    );
    procedures.insert(
        "query.droppanic.err".into(),
        malformed_query(|| {
            PanicDropStream::new([Err(AppError::Boom {
                reason: "drop-err".into(),
            })])
        }),
    );
    procedures.insert(
        "query.droppanic.two".into(),
        malformed_query(|| PanicDropStream::new([Ok(1), Ok(2)])),
    );

    // Low-level procedures whose handlers fail synchronously with a domain error, so the
    // immediate-error path (ORD-01 step 7) sees a `ProcedureError::Resolver` (RES-03).
    procedures.insert(
        "immediate.domain".into(),
        LowLevelProcedure::new(ProcedureKind::Query, |_, _| {
            ProcedureStream::from(ProcedureError::Resolver(ResolverError::new(
                AppError::Boom {
                    reason: "immediate".into(),
                },
                None::<std::io::Error>,
            )))
        }),
    );
    procedures.insert(
        "immediate.sub.domain".into(),
        LowLevelProcedure::new(ProcedureKind::Subscription, |_, _| {
            ProcedureStream::from(ProcedureError::Resolver(ResolverError::new(
                AppError::NameEmpty,
                None::<std::io::Error>,
            )))
        }),
    );

    let ctx_calls_c = ctx_calls.clone();

    let app = axum::Router::new().merge(
        Endpoint::new(procedures, move |parts: Parts| {
            ctx_calls_c.fetch_add(1, Ordering::SeqCst);
            if parts.headers.get("x-panic-ctx").is_some() {
                panic!("TOP_SECRET_CTX_PANIC");
            }
        })
        .body_limit(body_limit)
        .keep_alive(keep_alive)
        .mount("/rspc"),
    );

    let addr = serve(app).await;

    TestServer {
        addr,
        app_calls,
        ctx_calls,
        sub_dropped,
        query_dropped,
        mutation_dropped,
        head_gate,
    }
}

#[tokio::test]
async fn http_01_02_routing_case_sensitive_percent_decode_and_404s() {
    let srv = spawn_test_server(1024, Duration::from_secs(15)).await;

    // HTTP-01: percent-decoded key matches
    let res = request(srv.addr, "GET /rspc/space%20key").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "spaced" }));

    // HTTP-01: case-sensitive
    let res = request(srv.addr, "GET /rspc/Users.get").await;
    assert_eq!(res.status, 404);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "NotFound", "message": "procedure not found" })
    );

    // HTTP-02: empty segment, trailing slash, extra segment, encoded slash, unknown key on any method
    for req in [
        "GET /rspc/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "GET /rspc/users.get/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "GET /rspc/users.get/extra HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "GET /rspc/users%2Fget HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "DELETE /rspc/nope HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    ] {
        let res = send_raw(srv.addr, req).await;
        assert_eq!(
            res.status,
            404,
            "failed status for {req}: body={:?}",
            String::from_utf8_lossy(&res.body)
        );
        assert!(
            !res.body.is_empty(),
            "empty body for {req}: status={} headers={:?}",
            res.status,
            res.headers
        );
        assert_eq!(res.json()["code"], "NotFound", "failed for {req}");
    }
}

#[tokio::test]
async fn http_03_04_05_06_methods_allow_header_head_and_ignore_accept() {
    let srv = spawn_test_server(1024, Duration::from_secs(15)).await;

    // HTTP-03/04: GET on mutation -> 405 Allow: POST
    let res = request(srv.addr, "GET /rspc/users.create").await;
    assert_eq!(res.status, 405);
    assert_eq!(res.header("allow"), Some("POST"));
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "MethodNotAllowed", "message": "method not allowed" })
    );

    // HTTP-04: PUT/OPTIONS on query -> 405 Allow: GET, POST
    for method in ["PUT", "DELETE", "PATCH", "OPTIONS"] {
        let res = request(srv.addr, &format!("{method} /rspc/users.get")).await;
        assert_eq!(res.status, 405, "method {method}");
        assert_eq!(res.header("allow"), Some("GET, POST"));
        assert_eq!(res.json()["code"], "MethodNotAllowed");
    }

    // HTTP-05: HEAD on existing procedure -> 405, Allow header, empty body, procedure NOT called!
    let res = request(srv.addr, "HEAD /rspc/users.get").await;
    assert_eq!(res.status, 405);
    assert_eq!(res.header("allow"), Some("GET, POST"));
    assert!(res.body.is_empty());
    assert_eq!(srv.app_calls.load(Ordering::SeqCst), 0);

    // HTTP-05: HEAD on missing procedure -> 404, empty body
    let res = request(srv.addr, "HEAD /rspc/missing").await;
    assert_eq!(res.status, 404);
    assert!(res.body.is_empty());

    // HTTP-06: Accept header ignored
    let res = send_raw(
        srv.addr,
        "GET /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.json(), json!({ "type": "ok", "data": null }));
}

#[tokio::test]
async fn in_01_to_07_and_ord_01_02_inputs_csrf_limit_and_order() {
    let srv = spawn_test_server(32, Duration::from_secs(15)).await;

    // IN-01 / IN-02: GET absent/empty input = null, extra query params ignored
    let res = request(srv.addr, "GET /rspc/users.get?foo=bar&input=").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": null }));

    // IN-02: duplicate input param -> 400 BadInput
    let res = request(srv.addr, "GET /rspc/users.get?input=null&input=null").await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "BadInput");

    // IN-02: valid percent-encoded JSON on GET
    let res = request(
        srv.addr,
        "GET /rspc/users.get?input=%7B%22msg%22%3A%22hi%22%7D",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "hi" }));

    // IN-03: POST missing or wrong Content-Type -> 415 even with empty body
    for ct in [
        "",
        "Content-Type: text/plain\r\n",
        "Content-Type: application/problem+json\r\n",
    ] {
        let req = format!(
            "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\n{ct}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let res = send_raw(srv.addr, &req).await;
        assert_eq!(res.status, 415);
        assert_eq!(
            res.json(),
            json!({
                "type": "failure",
                "code": "UnsupportedMediaType",
                "message": "content-type must be application/json"
            })
        );
    }

    // IN-03 / IN-04: POST with uppercase Content-Type + charset and explicit null
    let res = send_raw(
        srv.addr,
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: APPLICATION/JSON; charset=utf-8\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": null }));

    // IN-05: POST Content-Length > 32 -> 413 PayloadTooLarge without reading body
    let res = send_raw(
        srv.addr,
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 413);
    assert_eq!(res.json()["code"], "PayloadTooLarge");

    // IN-05: POST chunked body > 32 -> 413 PayloadTooLarge
    let big = "a".repeat(40);
    let chunked_req = format!(
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{big}\r\n0\r\n\r\n",
        big.len()
    );
    let res = send_raw(srv.addr, &chunked_req).await;
    assert_eq!(res.status, 413);
    assert_eq!(res.json()["code"], "PayloadTooLarge");

    // IN-06: whitespace-only and trailing JSON -> 400 BadInput
    for bad_body in ["   ", "1 2", "{bad"] {
        let res = post_json(srv.addr, "/rspc/users.get", bad_body).await;
        assert_eq!(res.status, 400, "body: {bad_body:?}");
        assert_eq!(res.json()["code"], "BadInput");
    }

    // IN-07: typed deserialization mismatch on subscription is 400 application/json PRE-STREAM!
    let res = request(srv.addr, "GET /rspc/sub.ticks?input=%22not-a-u32%22").await;
    assert_eq!(res.status, 400);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.json()["code"], "BadInput");

    // ORD-01 & ORD-02: steps 1-5 run NO application/ctx code!
    let ctx_before = srv.ctx_calls.load(Ordering::SeqCst);
    let _ = send_raw(
        srv.addr,
        "POST /rspc/users.create HTTP/1.1\r\nHost: localhost\r\nX-Panic-Ctx: 1\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await;
    assert_eq!(srv.ctx_calls.load(Ordering::SeqCst), ctx_before);
}

#[tokio::test]
async fn res_01_02_ord_03_env_06_domain_errors_panics_and_stream_violations() {
    let srv = spawn_test_server(1024, Duration::from_secs(15)).await;

    // RES-01: typed domain error -> 422 with Cache-Control: no-store
    let body = r#"{"msg":""}"#;
    let res = post_json(srv.addr, "/rspc/users.create", body).await;
    assert_eq!(res.status, 422);
    assert_eq!(res.header("cache-control"), Some("no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "NameEmpty" } })
    );

    // RES-03: an immediate domain error for a query uses the RES-01/422 JSON envelope.
    let res = request(srv.addr, "GET /rspc/immediate.domain").await;
    assert_eq!(res.status, 422);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("cache-control"), Some("no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "Boom", "detail": { "reason": "immediate" } } })
    );

    // RES-03: the same applies to a subscription before its SSE stream starts.
    let res = request(srv.addr, "GET /rspc/immediate.sub.domain").await;
    assert_eq!(res.status, 422);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "NameEmpty" } })
    );

    // ORD-03 / ENV-06: panic in context function -> 500 Internal, secret NOT leaked
    let res = send_raw(
        srv.addr,
        "GET /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nX-Panic-Ctx: 1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));

    // ORD-03 / ENV-06: panic in async resolver -> 500 Internal, secret NOT leaked
    let res = request(srv.addr, "GET /rspc/panic.async").await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));

    // ENV-06: serialization error -> 500 Internal, secret NOT leaked
    let res = request(srv.addr, "GET /rspc/ser.fail").await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("secret"));

    // RES-02: query yielding 0 items or 2 items -> 500 Internal
    for path in ["stream.empty", "stream.two"] {
        let res = request(srv.addr, &format!("GET /rspc/{path}")).await;
        assert_eq!(res.status, 500, "path {path}");
        assert_eq!(res.json()["code"], "Internal");
    }
}

#[tokio::test]
async fn sse_01_to_09_subscription_frames_headers_keepalive_and_terminal_errors() {
    let srv = spawn_test_server(1024, Duration::from_millis(80)).await;

    // SSE-01..04, SSE-07: clean subscription over GET and POST
    let res = request(srv.addr, "GET /rspc/sub.ticks?input=2").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(res.header("cache-control"), Some("no-cache, no-transform"));
    assert_eq!(res.header("x-accel-buffering"), Some("no"));
    let body_str = std::str::from_utf8(&res.body).unwrap();
    assert!(!body_str.contains("event:"));
    assert!(!body_str.contains("id:"));
    assert!(!body_str.contains("retry:"));
    assert_eq!(
        body_str,
        "data: {\"type\":\"ok\",\"data\":0}\n\ndata: {\"type\":\"ok\",\"data\":1}\n\ndata: {\"type\":\"done\"}\n\n"
    );

    // SSE-01: response head sent WITHOUT waiting for first item!
    let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
    tcp.write_all(b"GET /rspc/sub.gated HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_millis(500), tcp.read(&mut buf))
        .await
        .expect("headers should arrive before first item is ready")
        .unwrap();
    let head = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"));
    assert!(head.to_ascii_lowercase().contains("text/event-stream"));
    // Now release the item and read the rest
    srv.head_gate.notify_one();
    let mut rest = buf[..n].to_vec();
    tcp.read_to_end(&mut rest).await.unwrap();
    let parsed = parse_raw_http(&rest);
    let text = std::str::from_utf8(&parsed.body).unwrap();
    assert!(text.contains("data: {\"type\":\"ok\",\"data\":99}\n\n"));
    assert!(text.ends_with("data: {\"type\":\"done\"}\n\n"));

    // SSE-05: domain error is terminal (no item after, no done!)
    let res = request(srv.addr, "GET /rspc/sub.error").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"ok\",\"data\":1}\n\ndata: {\"type\":\"error\",\"error\":{\"code\":\"Boom\",\"detail\":{\"reason\":\"midstream\"}}}\n\n"
    );

    // SSE-06: mid-stream panic is terminal Internal failure (no secret leaked, no done!)
    let res = request(srv.addr, "GET /rspc/sub.panic").await;
    assert_eq!(res.status, 200);
    let body_str = std::str::from_utf8(&res.body).unwrap();
    assert!(!body_str.contains("TOP_SECRET"));
    assert_eq!(
        body_str,
        "data: {\"type\":\"ok\",\"data\":10}\n\ndata: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
    );

    // SSE-06: serialization failure in stream -> terminal Internal failure
    let res = request(srv.addr, "GET /rspc/sub.serfail").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
    );

    // SSE-09: idle stream receives `: keepalive\n\n`
    let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
    tcp.write_all(b"GET /rspc/sub.idle HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut received = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        let mut chunk = [0u8; 256];
        match tokio::time::timeout(Duration::from_millis(200), tcp.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                received.extend_from_slice(&chunk[..n]);
                if String::from_utf8_lossy(&received).contains(": keepalive\n\n") {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(
        String::from_utf8_lossy(&received).contains(": keepalive\n\n"),
        "expected keepalive comment, got: {}",
        String::from_utf8_lossy(&received)
    );
}

#[tokio::test]
async fn cancel_01_02_client_disconnect_drops_query_and_idle_subscription() {
    let srv = spawn_test_server(1024, Duration::from_millis(50)).await;

    // CANCEL-01: disconnecting mid-query drops the procedure future
    {
        let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
        tcp.write_all(
            b"GET /rspc/query.slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        // drop tcp immediately
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !srv.query_dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        srv.query_dropped.load(Ordering::SeqCst),
        "slow query future should be dropped on client disconnect"
    );

    // CANCEL-01 / CANCEL-02: disconnecting idle subscription drops it within keepalive interval
    {
        let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
        tcp.write_all(
            b"GET /rspc/sub.idle HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = [0u8; 256];
        let _ = tcp.read(&mut buf).await.unwrap();
        // drop tcp immediately
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !srv.sub_dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        srv.sub_dropped.load(Ordering::SeqCst),
        "idle subscription stream should be dropped after client disconnect"
    );

    // CANCEL-01: disconnecting mid-mutation drops the procedure future
    {
        let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
        tcp.write_all(
            b"POST /rspc/mutation.slow HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !srv.mutation_dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        srv.mutation_dropped.load(Ordering::SeqCst),
        "slow mutation future should be dropped on client disconnect"
    );
}

#[tokio::test]
async fn audit_regressions_panicking_serialize_double_slash_utf8_chunked_and_root_mount() {
    let srv = spawn_test_server(32, Duration::from_secs(15)).await;

    // B1: Serialize panic in unary ok/error -> 500 Internal, no panic payload leak
    for path in ["ser.panic", "ser.errpanic"] {
        let res = request(srv.addr, &format!("GET /rspc/{path}")).await;
        assert_eq!(res.status, 500, "path {path}");
        assert_eq!(
            res.json(),
            json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
        );
        assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));
    }

    // B1: Serialize panic in SSE item or error -> terminal Internal failure, no done, no leak
    for path in ["sub.serpanic", "sub.errpanic"] {
        let res = request(srv.addr, &format!("GET /rspc/{path}")).await;
        assert_eq!(res.status, 200, "path {path}");
        let body = std::str::from_utf8(&res.body).unwrap();
        assert!(!body.contains("TOP_SECRET"));
        assert_eq!(
            body,
            "data: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
        );
    }

    // I1 & I2: exact prefix matching without Router::nest aliasing
    for req in [
        "GET /rspc HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "GET /rspc/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "GET /rspc//users.get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "POST /rspc//users.create HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"msg\":\"x\"}",
    ] {
        let res = send_raw(srv.addr, req).await;
        assert_eq!(res.status, 404, "req: {req}");
        assert_eq!(res.header("content-type"), Some("application/json"));
        assert_eq!(res.json()["code"], "NotFound");
    }

    for req in [
        "HEAD /rspc HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "HEAD /rspc/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    ] {
        let res = send_raw(srv.addr, req).await;
        assert_eq!(res.status, 404, "req: {req}");
        assert!(res.body.is_empty());
    }

    // I3: duplicate JSON object keys rejected by typed serde Deserialize (no Value intermediate)
    let dup = r#"{"msg":"a","msg":"b"}"#;
    let res = post_json(srv.addr, "/rspc/users.create", dup).await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "BadInput");

    // I4: invalid UTF-8 percent-encoding in GET input -> 400 BadInput (not U+FFFD replacement)
    for query in ["input=%22%FF%22", "input=%22%GG%22", "input=%2"] {
        let res = request(srv.addr, &format!("GET /rspc/users.get?{query}")).await;
        assert_eq!(res.status, 400, "query {query}");
        assert_eq!(res.json()["code"], "BadInput");
    }

    // I5 / N1: malformed chunked body -> 400 BadInput with constant message (no inner error leak)
    let res = send_raw(
        srv.addr,
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZZZ\r\n",
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(
        res.json(),
        json!({
            "type": "failure",
            "code": "BadInput",
            "message": "failed reading request body"
        })
    );

    // I7: DeserializeError Display is clean (no "Deserialize(...)" Debug wrapper)
    let res = request(srv.addr, "GET /rspc/sub.ticks?input=%22not-a-u32%22").await;
    assert_eq!(res.status, 400);
    let msg = res.json()["message"].as_str().unwrap().to_string();
    assert!(
        !msg.contains("Deserialize("),
        "unexpected raw Debug wrapper: {msg}"
    );

    // I8: POST subscription, RFC 9110 OWS before `;`, duplicate conflicting Content-Type,
    // exact body-limit boundary (32 ok, 33 -> 413), and domain error before first SSE item.
    let res = send_raw(
        srv.addr,
        "POST /rspc/sub.ticks HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json ; charset=utf-8\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"input\":2}",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"ok\",\"data\":0}\n\ndata: {\"type\":\"ok\",\"data\":1}\n\ndata: {\"type\":\"done\"}\n\n"
    );

    let res = send_raw(
        srv.addr,
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
    )
    .await;
    assert_eq!(res.status, 415);
    assert_eq!(res.json()["code"], "UnsupportedMediaType");

    // Body limit boundary: exactly 32 bytes passes, 33 bytes fails with 413
    let exact_32 = format!(r#"{{"input":{{"msg":"{}"}}}}"#, "a".repeat(12));
    assert_eq!(exact_32.len(), 32);
    let req_32 = format!(
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{exact_32}"
    );
    let res = send_raw(srv.addr, &req_32).await;
    assert_eq!(res.status, 200);

    let exact_33 = format!(r#"{{"input":{{"msg":"{}"}}}}"#, "a".repeat(13));
    assert_eq!(exact_33.len(), 33);
    let req_33 = format!(
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 33\r\nConnection: close\r\n\r\n{exact_33}"
    );
    let res = send_raw(srv.addr, &req_33).await;
    assert_eq!(res.status, 413);
    assert_eq!(res.json()["code"], "PayloadTooLarge");

    // SSE domain error before first item: 200 SSE with error frame and no done
    let res = request(srv.addr, "GET /rspc/sub.errfirst").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"error\",\"error\":{\"code\":\"Boom\",\"detail\":{\"reason\":\"before-first\"}}}\n\n"
    );

    // Root mount (`endpoint("/", ...)`) handles `/ping`, `/` -> 404, `//ping` -> 404
    let root_router = Router::<()>::new().procedure(
        "ping",
        Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("pong") }),
    );
    let (root_procs, _) = root_router.build().unwrap();
    let root_app = rspc_axum::endpoint("/", root_procs, |()| {});
    let root_addr = serve(root_app).await;

    let res = request(root_addr, "GET /ping").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "pong" }));

    for bad in ["/", "//ping", "/ping/extra"] {
        let res = request(root_addr, &format!("GET {bad}")).await;
        assert_eq!(res.status, 404, "root path {bad}");
        assert_eq!(res.json()["code"], "NotFound");
    }
}

#[tokio::test]
async fn ord_03_panicking_drop_does_not_close_connection_or_lose_terminal_frame() {
    let srv = spawn_test_server(1024, Duration::from_secs(15)).await;

    // RES-02 / ORD-03: a domain error decided while the procedure stream holds a value whose
    // `Drop` panics must still send the 422 error envelope.
    let res = request(srv.addr, "GET /rspc/query.droppanic.err").await;
    assert_eq!(res.status, 422);
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "Boom", "detail": { "reason": "drop-err" } } })
    );

    // RES-02 / ORD-03: the second-item path is decided before the stream is dropped; the
    // panicking `Drop` must not eat the 500 Internal response.
    let res = request(srv.addr, "GET /rspc/query.droppanic.two").await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );

    // SSE-05 / ORD-03: the terminal `error` frame must be delivered in full even when dropping
    // the procedure stream panics.
    let res = request(srv.addr, "GET /rspc/sub.droppanic.err").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"error\",\"error\":{\"code\":\"Boom\",\"detail\":{\"reason\":\"drop-sub\"}}}\n\n"
    );

    // SSE-06 / ENV-06: when the panicking `Drop` runs while the procedure layer finishes the
    // stream (EOF), that layer's own `catch_unwind` makes it a terminal `failure` frame. It must
    // still be delivered in full and must not leak the panic payload.
    let res = request(srv.addr, "GET /rspc/sub.droppanic.done").await;
    assert_eq!(res.status, 200);
    let body = std::str::from_utf8(&res.body).unwrap();
    assert_eq!(
        body,
        "data: {\"type\":\"ok\",\"data\":7}\n\ndata: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
    );
    assert!(!body.contains("TOP_SECRET"));
}

#[tokio::test]
#[should_panic(expected = "keep_alive interval must be greater than zero")]
async fn sse_09_zero_keepalive_interval_is_rejected() {
    let (procedures, _) = Router::<()>::new().build().unwrap();
    let _ = Endpoint::<(), _, _, ()>::new(procedures, |()| {}).keep_alive(Duration::ZERO);
}

#[tokio::test]
#[should_panic(expected = "timeout duration must be greater than zero")]
async fn lim_01_zero_endpoint_timeout_is_rejected() {
    let (procedures, _) = Router::<()>::new().build().unwrap();
    let _ = Endpoint::<(), _, _, ()>::new(procedures, |()| {}).timeout(Some(Duration::ZERO));
}

#[tokio::test]
#[should_panic(expected = "response_limit must be greater than zero")]
async fn lim_02_zero_response_limit_is_rejected() {
    let (procedures, _) = Router::<()>::new().build().unwrap();
    let _ = Endpoint::<(), _, _, ()>::new(procedures, |()| {}).response_limit(Some(0));
}

#[tokio::test]
#[should_panic(expected = "max_concurrent_mutations must be greater than zero")]
async fn lim_03_zero_max_concurrent_mutations_is_rejected() {
    let (procedures, _) = Router::<()>::new().build().unwrap();
    let _ = Endpoint::<(), _, _, ()>::new(procedures, |()| {}).max_concurrent_mutations(Some(0));
}

#[test]
#[should_panic(expected = "procedure timeout must be greater than zero")]
fn lim_01_zero_procedure_builder_timeout_is_rejected() {
    let _ = Procedure::<(), (), ()>::builder::<AppError>().timeout(Some(Duration::ZERO));
}

#[test]
#[should_panic(expected = "procedure timeout must be greater than zero")]
fn lim_01_zero_procedure_timeout_is_rejected() {
    let _ = Procedure::builder::<AppError>()
        .query(|_: (), _: ()| async move { Ok(()) })
        .timeout(Some(Duration::ZERO));
}

/// Stream that yields one `Ok` item immediately and then hangs on the second poll (`RES-02`
/// end-of-stream confirmation), so a unary timeout must still fire during the second poll.
struct HangAfterFirstStream {
    sent: bool,
    _guard: DropGuard,
}

impl Stream for HangAfterFirstStream {
    type Item = Result<u32, AppError>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if !self.sent {
            self.sent = true;
            Poll::Ready(Some(Ok(1)))
        } else {
            Poll::Pending
        }
    }
}

#[tokio::test]
async fn lim_01_endpoint_and_per_procedure_timeouts_drop_procedure_and_send_504() {
    let default_dropped = Arc::new(AtomicBool::new(false));
    let override_short_dropped = Arc::new(AtomicBool::new(false));
    let second_poll_dropped = Arc::new(AtomicBool::new(false));

    let d1 = default_dropped.clone();
    let d2 = override_short_dropped.clone();
    let d3 = second_poll_dropped.clone();

    let router = Router::<()>::new()
        .procedure(
            "query.slow_default",
            Procedure::builder::<AppError>().query(move |_, _: ()| {
                let flag = d1.clone();
                async move {
                    let _guard = DropGuard(flag);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok("late")
                }
            }),
        )
        .procedure(
            "query.override_longer",
            Procedure::builder::<AppError>()
                .timeout(Some(Duration::from_millis(500)))
                .query(|_, _: ()| async move {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok("finished-within-override")
                }),
        )
        .procedure(
            "query.override_shorter",
            Procedure::builder::<AppError>()
                .query(move |_, _: ()| {
                    let flag = d2.clone();
                    async move {
                        let _guard = DropGuard(flag);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Ok("late")
                    }
                })
                .timeout(Some(Duration::from_millis(30))),
        )
        .procedure(
            "sub.long",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::unfold(0u32, |i| async move {
                    if i == 0 {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        Some((Ok::<_, AppError>(42u32), 1))
                    } else {
                        None
                    }
                }))
            }),
        );

    let (mut procedures, _) = router.build().unwrap();
    procedures.insert(
        "query.hang_second_poll".into(),
        malformed_query(move || HangAfterFirstStream {
            sent: false,
            _guard: DropGuard(d3.clone()),
        }),
    );
    let app = Endpoint::new(procedures, |()| {})
        .timeout(Some(Duration::from_millis(80)))
        .mount("/rspc");

    let addr = serve(app).await;

    // Endpoint default timeout fires -> 504 Timeout and drops procedure.
    let res = request(addr, "GET /rspc/query.slow_default").await;
    assert_eq!(res.status, 504);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("cache-control"), Some("no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Timeout", "message": "procedure timed out" })
    );
    assert!(default_dropped.load(Ordering::SeqCst));

    // Per-procedure longer timeout overrides endpoint default (120ms > 80ms default, < 500ms override).
    let res = request(addr, "GET /rspc/query.override_longer").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.json(),
        json!({ "type": "ok", "data": "finished-within-override" })
    );

    // Per-procedure shorter timeout via Procedure::timeout fires and drops procedure.
    let res = request(addr, "GET /rspc/query.override_shorter").await;
    assert_eq!(res.status, 504);
    assert_eq!(res.json()["code"], "Timeout");
    assert!(override_short_dropped.load(Ordering::SeqCst));

    // Timeout during RES-02 second poll (after first item succeeded) still returns 504 and drops.
    let res = request(addr, "GET /rspc/query.hang_second_poll").await;
    assert_eq!(res.status, 504);
    assert_eq!(res.json()["code"], "Timeout");
    assert!(second_poll_dropped.load(Ordering::SeqCst));

    // Subscriptions are NOT subject to unary timeouts (120ms > 80ms default still completes).
    let res = request(addr, "GET /rspc/sub.long").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"ok\",\"data\":42}\n\ndata: {\"type\":\"done\"}\n\n"
    );
}

#[tokio::test]
async fn lim_02_response_and_sse_frame_limits_return_internal_without_leak() {
    let router = Router::<()>::new()
        .procedure(
            "query.sized",
            Procedure::builder::<AppError>()
                .query(|_, len: usize| async move { Ok("S".repeat(len)) }),
        )
        .procedure(
            "query.big_err",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Err::<(), _>(AppError::Boom {
                    reason: "TOP_SECRET_LONG_ERROR_PAYLOAD_1234567890".into(),
                })
            }),
        )
        .procedure(
            "sub.oversized",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::iter(vec![
                    Ok::<_, AppError>("ok".to_string()),
                    Ok("TOP_SECRET_OVERSIZED_FRAME_PAYLOAD_1234567890".to_string()),
                    Ok("never-sent".to_string()),
                ]))
            }),
        );

    let (mut procedures, _) = router.build().unwrap();
    procedures.insert(
        "immediate.big_err".into(),
        LowLevelProcedure::new(ProcedureKind::Query, |_, _| {
            ProcedureStream::from(ProcedureError::Resolver(ResolverError::new(
                AppError::Boom {
                    reason: "TOP_SECRET_IMMEDIATE_OVERSIZED_ERROR_1234567890".into(),
                },
                None::<std::io::Error>,
            )))
        }),
    );

    // `{"type":"ok","data":"SSSSSSSSSS"}` is 33 bytes; limit = 33 passes, 34 fails.
    let app = Endpoint::new(procedures, |()| {})
        .response_limit(Some(33))
        .mount("/rspc");

    let addr = serve(app).await;

    // Exactly 33 bytes succeeds.
    let res = request(addr, "GET /rspc/query.sized?input=10").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body.len(), 33);

    // 34 bytes exceeds limit -> 500 Internal without leaking payload.
    let res = request(addr, "GET /rspc/query.sized?input=11").await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("SSS"));

    // Oversized domain error -> 500 Internal without leaking error payload.
    for path in ["query.big_err", "immediate.big_err"] {
        let res = request(addr, &format!("GET /rspc/{path}")).await;
        assert_eq!(res.status, 500, "path {path}");
        assert_eq!(res.json()["code"], "Internal");
        assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));
    }

    // SSE: small first frame passes, oversized second frame emits terminal Internal failure, no done.
    let res = request(addr, "GET /rspc/sub.oversized").await;
    assert_eq!(res.status, 200);
    let body = std::str::from_utf8(&res.body).unwrap();
    assert!(!body.contains("TOP_SECRET"));
    assert!(!body.contains("never-sent"));
    assert_eq!(
        body,
        "data: {\"type\":\"ok\",\"data\":\"ok\"}\n\ndata: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
    );
}

#[tokio::test]
async fn cancel_01_lim_03_supervised_mutations_finish_after_disconnect_and_enforce_cap() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let completed = Arc::new(AtomicUsize::new(0));
    let ctx_calls = Arc::new(AtomicUsize::new(0));

    let started_c = started.clone();
    let release_c = release.clone();
    let completed_c = completed.clone();

    let router = Router::<()>::new()
        .procedure(
            "mutation.gated",
            Procedure::builder::<AppError>().mutation(move |_, _: ()| {
                let started = started_c.clone();
                let release = release_c.clone();
                let completed = completed_c.clone();
                async move {
                    started.notify_one();
                    release.notified().await;
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok("done")
                }
            }),
        )
        .procedure(
            "query.ping",
            Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("pong") }),
        );

    let (procedures, _) = router.build().unwrap();
    let ctx_calls_c = ctx_calls.clone();
    let (app, handle) = Endpoint::new(procedures, move |()| {
        ctx_calls_c.fetch_add(1, Ordering::SeqCst);
    })
    .supervise_mutations(true)
    .max_concurrent_mutations(Some(1))
    .mount_with_shutdown("/rspc");

    let addr = serve(app).await;

    // Start mutation #1 and wait until it is executing, then abruptly disconnect the TCP client!
    {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"POST /rspc/mutation.gated HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("mutation should start");
        // Drop TCP connection while mutation is blocked on `release`.
    }

    // Give the server a moment to observe EOF on the first socket.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(handle.in_flight_mutations(), 1);
    assert_eq!(completed.load(Ordering::SeqCst), 0);

    // LIM-03: while mutation #1 holds the sole concurrency slot, mutation #2 gets 503 Unavailable
    // WITHOUT running ctx_fn.
    let ctx_before = ctx_calls.load(Ordering::SeqCst);
    let res = post_json(addr, "/rspc/mutation.gated", "null").await;
    assert_eq!(res.status, 503);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Unavailable", "message": "service unavailable" })
    );
    assert_eq!(ctx_calls.load(Ordering::SeqCst), ctx_before);

    // Queries are NOT blocked by the mutation concurrency cap.
    let res = request(addr, "GET /rspc/query.ping").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "pong" }));

    // Release mutation #1: it completes despite the disconnected client and frees its permit!
    release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (completed.load(Ordering::SeqCst) < 1 || handle.in_flight_mutations() != 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    assert_eq!(handle.in_flight_mutations(), 0);

    // Now the concurrency slot is free and a new mutation succeeds end-to-end!
    let release_c = release.clone();
    let started_c = started.clone();
    let releaser = tokio::spawn(async move {
        started_c.notified().await;
        release_c.notify_one();
    });
    let res = post_json(addr, "/rspc/mutation.gated", "null").await;
    releaser.await.unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "done" }));
    assert_eq!(completed.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn lim_04_graceful_shutdown_rejects_new_calls_ends_sse_and_drains_supervised_mutations() {
    let mut_started = Arc::new(Notify::new());
    let mut_release = Arc::new(Notify::new());
    let mut_done = Arc::new(AtomicBool::new(false));
    let sub_dropped = Arc::new(AtomicBool::new(false));

    let ms = mut_started.clone();
    let mr = mut_release.clone();
    let md = mut_done.clone();
    let sd = sub_dropped.clone();

    let router = Router::<()>::new()
        .procedure(
            "mutation.slow",
            Procedure::builder::<AppError>().mutation(move |_, _: ()| {
                let started = ms.clone();
                let release = mr.clone();
                let done = md.clone();
                async move {
                    started.notify_one();
                    release.notified().await;
                    done.store(true, Ordering::SeqCst);
                    Ok("saved")
                }
            }),
        )
        .procedure(
            "query.ping",
            Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("pong") }),
        )
        .procedure(
            "sub.idle",
            Procedure::builder::<AppError>().subscription(move |_, _: ()| {
                let flag = sd.clone();
                async move {
                    Ok(WaitThenDropStream {
                        _guard: DropGuard(flag),
                        gate: Arc::new(Notify::new()),
                    })
                }
            }),
        );

    let (procedures, _) = router.build().unwrap();
    let (app, handle) = Endpoint::new(procedures, |()| {})
        .supervise_mutations(true)
        .keep_alive(Duration::from_secs(30))
        .mount_with_shutdown("/rspc");

    let addr = serve(app).await;

    assert!(!handle.is_shutting_down());

    // 1. Open an idle SSE subscription (30s keepalive -> proves shutdown wakes it immediately).
    let mut sse_tcp = TcpStream::connect(addr).await.unwrap();
    sse_tcp
        .write_all(b"GET /rspc/sub.idle HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut sse_buf = vec![0u8; 512];
    let head_n = tokio::time::timeout(Duration::from_secs(2), sse_tcp.read(&mut sse_buf))
        .await
        .expect("SSE headers should arrive")
        .unwrap();
    sse_buf.truncate(head_n);

    // 2. Start an in-flight supervised mutation.
    let mut_req = tokio::spawn(post_json(addr, "/rspc/mutation.slow", "null"));
    tokio::time::timeout(Duration::from_secs(2), mut_started.notified())
        .await
        .expect("mutation should start");
    assert_eq!(handle.in_flight_mutations(), 1);

    // 3. shutdown_timeout with a short budget returns false while mutation is still running,
    //    AND already initiates shutdown.
    let finished_early = handle.shutdown_timeout(Duration::from_millis(30)).await;
    assert!(!finished_early);
    assert!(handle.is_shutting_down());

    // 4. Active idle SSE stream receives terminal `Unavailable` frame immediately and is dropped!
    tokio::time::timeout(Duration::from_secs(2), sse_tcp.read_to_end(&mut sse_buf))
        .await
        .expect("SSE stream should close immediately on shutdown")
        .unwrap();
    let parsed_sse = parse_raw_http(&sse_buf);
    assert_eq!(parsed_sse.status, 200);
    assert_eq!(
        std::str::from_utf8(&parsed_sse.body).unwrap(),
        "data: {\"type\":\"failure\",\"code\":\"Unavailable\",\"message\":\"service unavailable\"}\n\n"
    );
    assert!(sub_dropped.load(Ordering::SeqCst));

    // 5. New requests (GET, POST, HEAD) are rejected with 503 Unavailable.
    let res = request(addr, "GET /rspc/query.ping").await;
    assert_eq!(res.status, 503);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Unavailable", "message": "service unavailable" })
    );

    let head_res = request(addr, "HEAD /rspc/query.ping").await;
    assert_eq!(head_res.status, 503);
    assert!(head_res.body.is_empty());

    // 6. Start `shutdown().await`, then release the in-flight mutation and confirm `shutdown()`
    //    waits until the mutation finishes!
    let handle_c = handle.clone();
    let drain_task = tokio::spawn(async move {
        handle_c.shutdown().await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!drain_task.is_finished());

    mut_release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), drain_task)
        .await
        .expect("shutdown should finish once mutation finishes")
        .unwrap();
    assert!(mut_done.load(Ordering::SeqCst));
    assert_eq!(handle.in_flight_mutations(), 0);

    let mut_res = mut_req.await.unwrap();
    assert_eq!(mut_res.status, 200);
    assert_eq!(mut_res.json(), json!({ "type": "ok", "data": "saved" }));
}

#[tokio::test]
async fn multi_level_precedence_endpoint_root_nested_merged_and_procedure() {
    let billing_started = Arc::new(Notify::new());
    let billing_release = Arc::new(Notify::new());
    let billing_completed = Arc::new(AtomicUsize::new(0));
    let preview_dropped = Arc::new(AtomicBool::new(false));
    let root_dropped = Arc::new(AtomicBool::new(false));

    let bs = billing_started.clone();
    let br = billing_release.clone();
    let bc = billing_completed.clone();
    let pd = preview_dropped.clone();
    let rd = root_dropped.clone();

    // Nested `billing` router overrides root (`supervise_mutations: true`, shared cap of 1,
    // larger response_limit of 64 bytes).
    let billing = Router::<()>::new()
        .supervise_mutations(true)
        .max_concurrent_mutations(Some(1))
        .response_limit(Some(64))
        .procedure(
            "charge",
            Procedure::builder::<AppError>()
                .timeout(Some(Duration::from_secs(5)))
                .mutation(move |_, _: ()| {
                    let started = bs.clone();
                    let release = br.clone();
                    let completed = bc.clone();
                    async move {
                        started.notify_one();
                        release.notified().await;
                        completed.fetch_add(1, Ordering::SeqCst);
                        Ok("charged")
                    }
                }),
        )
        .procedure(
            "refund",
            Procedure::builder::<AppError>().mutation(|_, _: ()| async move { Ok("refunded") }),
        )
        // Procedure explicitly opts OUT of billing's supervision AND billing's shared cap!
        .procedure(
            "preview",
            Procedure::builder::<AppError>()
                .supervise_mutations(false)
                .max_concurrent_mutations(None)
                .mutation(move |_, _: ()| {
                    let flag = pd.clone();
                    async move {
                        let _guard = DropGuard(flag);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Ok("preview")
                    }
                }),
        )
        .procedure(
            "uncapped_ping",
            Procedure::builder::<AppError>()
                .max_concurrent_mutations(None)
                .mutation(|_, _: ()| async move { Ok("ok") }),
        )
        // Procedure explicitly opts OUT of router/endpoint timeout with `.timeout(None)`.
        .procedure(
            "slow_no_timeout",
            Procedure::builder::<AppError>()
                .timeout(None)
                .query(|_, _: ()| async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok("S".repeat(30))
                }),
        );

    // Merged router explicitly disables response_limit (`None`) for its procedure.
    let merged = Router::<()>::new().response_limit(None).procedure(
        "merged_large",
        Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("X".repeat(200)) }),
    );

    // Root router sets tight defaults (`timeout: 50ms`, `response_limit: 30 bytes`,
    // `supervise_mutations: false`).
    let root = Router::<()>::new()
        .timeout(Some(Duration::from_millis(50)))
        .response_limit(Some(30))
        .supervise_mutations(false)
        .procedure(
            "root_slow_mut",
            Procedure::builder::<AppError>().mutation(move |_, _: ()| {
                let flag = rd.clone();
                async move {
                    let _guard = DropGuard(flag);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok("late")
                }
            }),
        )
        .procedure(
            "root_too_big",
            Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("Z".repeat(30)) }),
        )
        .nest("billing", billing)
        .merge(merged);

    let (procedures, _) = root.build().unwrap();
    // Endpoint sets supervise_mutations(true), which root's `false` overrides, and billing's
    // `true` overrides back!
    let (app, handle) = Endpoint::new(procedures, |()| {})
        .supervise_mutations(true)
        .timeout(Some(Duration::from_millis(50)))
        .mount_with_shutdown("/rspc");

    let addr = serve(app).await;

    // 1. Root `supervise_mutations(false)` overrides Endpoint `supervise_mutations(true)`:
    //    disconnecting mid-call drops `root_slow_mut` instead of supervising it.
    {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"POST /rspc/root_slow_mut HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !root_dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(root_dropped.load(Ordering::SeqCst));
    assert_eq!(handle.in_flight_mutations(), 0);

    // 2. Nested `billing` router overrides root with `supervise_mutations(true)` and a shared
    //    concurrency cap of 1: start `billing.charge`, disconnect, confirm it stays alive!
    {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"POST /rspc/billing.charge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), billing_started.notified())
            .await
            .expect("billing.charge should start");
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(handle.in_flight_mutations(), 1);

    // 3. Sibling `billing.refund` shares `billing`'s 1-slot cap -> 503 Unavailable while
    //    `billing.charge` is in flight!
    let res = post_json(addr, "/rspc/billing.refund", "null").await;
    assert_eq!(res.status, 503);
    assert_eq!(res.json()["code"], "Unavailable");

    // 4. `billing.uncapped_ping` explicitly opted out (`max_concurrent_mutations(None)`), so it
    //    STILL succeeds while `billing`'s shared cap is saturated!
    let res = post_json(addr, "/rspc/billing.uncapped_ping", "null").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "ok" }));

    // 5. `billing.preview` opted out of BOTH billing's cap and supervision: disconnecting drops it!
    {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"POST /rspc/billing.preview HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"input\":null}",
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !preview_dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(preview_dropped.load(Ordering::SeqCst));

    // 6. Release `billing.charge` -> completes despite disconnect and frees billing's cap!
    billing_release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (billing_completed.load(Ordering::SeqCst) < 1 || handle.in_flight_mutations() != 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(billing_completed.load(Ordering::SeqCst), 1);

    let res = post_json(addr, "/rspc/billing.refund", "null").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "refunded" }));

    // 7. Response limit & timeout opt-out across levels:
    //    - `root_too_big` (53 bytes > root 30 byte limit) -> 500 Internal.
    //    - `billing.slow_no_timeout` (100ms > 50ms root timeout, 53 bytes <= billing 64 byte limit) -> 200 OK!
    //    - `merged_large` (223 bytes, merged router set `response_limit(None)`) -> 200 OK!
    let res = request(addr, "GET /rspc/root_too_big").await;
    assert_eq!(res.status, 500);
    assert_eq!(res.json()["code"], "Internal");

    let res = request(addr, "GET /rspc/billing.slow_no_timeout").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json()["data"], "S".repeat(30));

    let res = request(addr, "GET /rspc/merged_large").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json()["data"], "X".repeat(200));
}

#[tokio::test]
async fn observer_and_trace_id_header_cover_all_outcomes_and_panicking_observer() {
    use rspc_procedure::{CallEvent, CallObserver, CallOutcome};
    use std::sync::Mutex;

    struct RecordingObserver(Mutex<Vec<CallEvent>>);

    impl CallObserver for RecordingObserver {
        fn on_call(&self, event: CallEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    struct PanickingObserver;

    impl CallObserver for PanickingObserver {
        fn on_call(&self, _event: CallEvent) {
            panic!("OBSERVER_PANIC_MUST_NOT_BREAK_HTTP");
        }
    }

    let sub_item_sent = Arc::new(Notify::new());
    let sub_item_sent_c = Arc::clone(&sub_item_sent);
    let mut_started = Arc::new(Notify::new());
    let mut_started_c = Arc::clone(&mut_started);
    let mut_release = Arc::new(Notify::new());
    let mut_release_c = Arc::clone(&mut_release);

    let router = Router::<()>::new()
        .procedure(
            "ok",
            Procedure::builder::<AppError>().query(|_, x: u32| async move { Ok(x + 1) }),
        )
        .procedure(
            "dom",
            Procedure::builder::<AppError>()
                .query(|_, _: ()| async move { Err::<(), _>(AppError::NameEmpty) }),
        )
        .procedure(
            "slow",
            Procedure::builder::<AppError>()
                .timeout(Some(Duration::from_millis(40)))
                .query(|_, _: ()| async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(())
                }),
        )
        .procedure(
            "cancel_me",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(())
            }),
        )
        .procedure(
            "panic",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                panic!("OBSERVER_CAPTURED_PANIC");
                #[allow(unreachable_code)]
                Ok::<String, AppError>(String::new())
            }),
        )
        .procedure(
            "cap_mut",
            Procedure::builder::<AppError>()
                .max_concurrent_mutations(Some(1))
                .mutation(move |_, _: ()| {
                    let started = Arc::clone(&mut_started_c);
                    let release = Arc::clone(&mut_release_c);
                    async move {
                        started.notify_one();
                        release.notified().await;
                        Ok("done")
                    }
                }),
        )
        .procedure(
            "sub_ok",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::iter([Ok::<_, AppError>(1u32), Ok(2), Ok(3)]))
            }),
        )
        .procedure(
            "sub_cancel",
            Procedure::builder::<AppError>().subscription(move |_, _: ()| {
                let sent = Arc::clone(&sub_item_sent_c);
                async move {
                    let first = stream::once(async move {
                        sent.notify_one();
                        Ok::<_, AppError>(10u32)
                    });
                    let hang = stream::pending();
                    Ok(futures_util::StreamExt::chain(first, hang))
                }
            }),
        );

    let (procs, _) = router.build().unwrap();

    // 1. Default Endpoint omits `X-Rspc-Trace-Id`, and a panicking observer never breaks HTTP!
    let panic_app = Endpoint::new(&procs, |()| ())
        .observer(Arc::new(PanickingObserver))
        .mount("/rspc");
    let addr_p = serve(panic_app).await;
    let res = request(addr_p, "GET /rspc/ok?input=41").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": 42 }));
    assert!(
        res.header("x-rspc-trace-id").is_none(),
        "x-rspc-trace-id must be opt-in"
    );

    // 2. Full observer + `expose_trace_id_header(true)` covers all CallOutcome variants.
    let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    let app = Endpoint::new(&procs, |()| ())
        .observer(Arc::clone(&observer) as Arc<dyn CallObserver>)
        .expose_trace_id_header(true)
        .keep_alive(Duration::from_millis(40))
        .mount("/rspc");
    let addr = serve(app).await;

    // Ok + trace_id header
    let r_ok = request(addr, "GET /rspc/ok?input=10").await;
    assert_eq!(r_ok.status, 200);
    let tid1: u64 = r_ok.header("x-rspc-trace-id").unwrap().parse().unwrap();

    // BadInput
    let r_bad = request(addr, "GET /rspc/ok?input=%22nope%22").await;
    assert_eq!(r_bad.status, 400);
    let tid2: u64 = r_bad.header("x-rspc-trace-id").unwrap().parse().unwrap();
    assert!(tid2 > tid1);

    // DomainError
    let r_dom = request(addr, "GET /rspc/dom").await;
    assert_eq!(r_dom.status, 422);

    // Timeout
    let r_to = request(addr, "GET /rspc/slow").await;
    assert_eq!(r_to.status, 504);

    // Internal (panic captured in internal_error!)
    let r_panic = request(addr, "GET /rspc/panic").await;
    assert_eq!(r_panic.status, 500);
    assert!(!String::from_utf8_lossy(&r_panic.body).contains("OBSERVER_CAPTURED_PANIC"));

    // Unavailable (503 mutation cap)
    let hold_task = tokio::spawn(post_json(addr, "/rspc/cap_mut", "null"));
    tokio::time::timeout(Duration::from_secs(2), mut_started.notified())
        .await
        .unwrap();
    let r_unavail = post_json(addr, "/rspc/cap_mut", "null").await;
    assert_eq!(r_unavail.status, 503);
    assert!(r_unavail.header("x-rspc-trace-id").is_some());
    mut_release.notify_one();
    assert_eq!(hold_task.await.unwrap().status, 200);

    // SSE Ok (3 items)
    let r_sub = request(addr, "GET /rspc/sub_ok").await;
    assert_eq!(r_sub.status, 200);
    assert!(r_sub.header("x-rspc-trace-id").is_some());

    // Cancelled query
    {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /rspc/cancel_me HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Cancelled SSE after 1 item emitted
    {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /rspc/sub_cancel HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub_item_sent.notified())
            .await
            .unwrap();
        let mut buf = [0u8; 256];
        let _ = tcp.read(&mut buf).await.unwrap();
    }

    // Wait for both cancellation drop guards to fire.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let count = observer
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.outcome == CallOutcome::Cancelled)
            .count();
        if count >= 2 || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let events = observer.0.lock().unwrap().clone();
    let find = |key: &str, outcome: CallOutcome| {
        events
            .iter()
            .find(|e| e.key == key && e.outcome == outcome)
            .cloned()
    };

    assert_eq!(find("ok", CallOutcome::Ok).unwrap().items_emitted, 1);
    assert_eq!(
        find("ok", CallOutcome::BadInput).unwrap().http_status,
        Some(400)
    );
    assert_eq!(
        find("dom", CallOutcome::DomainError).unwrap().http_status,
        Some(422)
    );
    assert_eq!(
        find("slow", CallOutcome::Timeout).unwrap().http_status,
        Some(504)
    );
    let panic_ev = find("panic", CallOutcome::Internal).unwrap();
    assert!(panic_ev
        .internal_error
        .as_deref()
        .unwrap()
        .contains("OBSERVER_CAPTURED_PANIC"));
    assert_eq!(
        find("cap_mut", CallOutcome::Unavailable)
            .unwrap()
            .http_status,
        Some(503)
    );
    assert_eq!(find("sub_ok", CallOutcome::Ok).unwrap().items_emitted, 3);
    assert!(find("cancel_me", CallOutcome::Cancelled).is_some());
    let sub_cancel = find("sub_cancel", CallOutcome::Cancelled).unwrap();
    assert_eq!(sub_cancel.items_emitted, 1);
}

#[tokio::test]
async fn ctx_01_to_05_and_middleware_error_http_sse_and_observer() {
    use rspc::{middleware::Layer, ContextHeader, ContextHeaderError};
    use rspc_procedure::{CallEvent, CallObserver, CallOutcome};
    use std::{convert::Infallible, sync::Mutex};

    struct AuthHeader(String);
    impl ContextHeader for AuthHeader {
        const KEY: &'static str = "auth";
        const HEADER: &'static str = "authorization";

        fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
            if raw == "Bearer panic" {
                panic!("TOP_SECRET_CTX_PANIC");
            }
            if raw == "Bearer internal500" {
                return Err(ContextHeaderError::new(500, "TOP_SECRET_CTX_500"));
            }
            let Some(token) = raw.strip_prefix("Bearer ") else {
                return Err(ContextHeaderError::unauthorized("expected Bearer token"));
            };
            if token.is_empty() {
                return Err(ContextHeaderError::unauthorized("empty Bearer token"));
            }
            Ok(Self(token.to_string()))
        }
    }

    struct TenantHeader(String);
    impl ContextHeader for TenantHeader {
        const KEY: &'static str = "tenant";
        const HEADER: &'static str = "x-tenant-id";

        fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
            if raw.starts_with("t_") {
                Ok(Self(raw.to_string()))
            } else {
                Err(ContextHeaderError::bad_request("invalid tenant prefix"))
            }
        }
    }

    #[derive(Debug, Serialize, Type)]
    #[serde(tag = "code")]
    enum AuthMwError {
        Expired,
        Forbidden,
        ServerBug,
    }

    impl Error for AuthMwError {
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::from_value(self).into()
        }

        fn http_status(&self) -> u16 {
            match self {
                Self::Expired => 401,
                Self::Forbidden => 403,
                Self::ServerBug => 500,
            }
        }
    }

    struct RecordingObserver(Mutex<Vec<CallEvent>>);
    impl CallObserver for RecordingObserver {
        fn on_call(&self, event: CallEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    let ctx_fn_calls = Arc::new(AtomicUsize::new(0));
    let ctx_fn_calls_c = Arc::clone(&ctx_fn_calls);

    let auth_layer = || {
        Layer::<(), String, AuthHeader, AuthMwError>::map(|(), auth: AuthHeader| async move {
            match auth.0.as_str() {
                "expired" => Err(AuthMwError::Expired),
                "forbidden" => Err(AuthMwError::Forbidden),
                "bug" => Err(AuthMwError::ServerBug),
                user => Ok(user.to_string()),
            }
        })
    };

    let tenant_layer = || {
        Layer::<String, (String, Option<String>), Option<TenantHeader>, Infallible>::map(
            |user: String, tenant: Option<TenantHeader>| async move { Ok((user, tenant.map(|t| t.0))) },
        )
    };

    let router = Router::<()>::new()
        .procedure(
            "ctx.profile",
            Procedure::builder::<AppError>()
                .with(auth_layer())
                .with(tenant_layer())
                .query(|(user, tenant), _: ()| async move {
                    Ok(format!("{user}:{}", tenant.as_deref().unwrap_or("none")))
                }),
        )
        .procedure(
            "ctx.update",
            Procedure::builder::<AppError>()
                .with(auth_layer())
                .mutation(|user: String, val: String| async move { Ok(format!("{user}:{val}")) }),
        )
        .procedure(
            "ctx.stream",
            Procedure::builder::<AppError>()
                .with(auth_layer())
                .subscription(|user: String, _: ()| async move {
                    Ok(stream::iter([Ok::<_, AppError>(format!("hi:{user}"))]))
                }),
        );

    let (procs, _) = router.build().unwrap();
    let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    let early = serve(
        Endpoint::new(&procs, |()| ())
            .subscription_setup_timeout(Duration::from_secs(2))
            .observer(observer.clone())
            .mount("/rspc"),
    )
    .await;
    let app = Endpoint::new(procs, move |()| {
        ctx_fn_calls_c.fetch_add(1, Ordering::SeqCst);
    })
    .observer(Arc::clone(&observer) as Arc<dyn CallObserver>)
    .mount("/rspc");

    let addr = serve(app).await;

    // 1. CTX-02 & CTX-03: missing required header -> 401 ContextHeader BEFORE ctx_fn runs!
    // Query param, body, and cookie attempts must all be ignored.
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile?authorization=Bearer%20alice HTTP/1.1\r\nHost: localhost\r\nCookie: authorization=Bearer alice\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 401);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("vary"), Some("authorization, x-tenant-id"));
    assert_eq!(res.json()["type"], "failure");
    assert_eq!(res.json()["code"], "ContextHeader");
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // POST body smuggling ignored too; POST gets `private, no-store` and no `Vary`.
    let body = r#"{"input":{"authorization":"Bearer alice"}}"#;
    let req = format!(
        "POST /rspc/ctx.update HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let res = send_raw(addr, &req).await;
    assert_eq!(res.status, 401);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("vary"), None);
    assert_eq!(res.json()["code"], "ContextHeader");
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 2. Duplicate header -> 400 ContextHeader before ctx_fn!
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer a\r\nAuthorization: Bearer b\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "ContextHeader");
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 3. Optional header invalid -> 400 ContextHeader (never degrades to None, no raw echo!)
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer alice\r\nX-Tenant-Id: SECRET_BAD_TENANT\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "ContextHeader");
    assert!(!String::from_utf8_lossy(&res.body).contains("SECRET_BAD_TENANT"));
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 4. Parser returning 500 or panicking -> 500 Internal with NO secret leak!
    for hdr in ["Bearer internal500", "Bearer panic"] {
        let req = format!(
            "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: {hdr}\r\nConnection: close\r\n\r\n"
        );
        let res = send_raw(addr, &req).await;
        assert_eq!(res.status, 500);
        assert_eq!(res.header("cache-control"), Some("private, no-store"));
        assert_eq!(
            res.json(),
            json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
        );
        assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));
    }
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 5. Valid headers -> 200 OK with private, no-store + Vary
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer alice\r\nX-Tenant-Id: t_acme\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("vary"), Some("authorization, x-tenant-id"));
    assert_eq!(res.json(), json!({ "type": "ok", "data": "alice:t_acme" }));
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 1);

    // 6. Middleware errors with custom status (401, 403) and >=500 -> 500 Internal
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer forbidden\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 403);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "middleware_error", "error": { "code": "Forbidden" } })
    );

    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer bug\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 500);
    assert_eq!(res.json()["code"], "Internal");

    // 7. Subscription: valid SSE keeps `no-cache, no-transform`; middleware error sends terminal frame
    let res = send_raw(
        addr,
        "GET /rspc/ctx.stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer alice\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(res.header("cache-control"), Some("no-cache, no-transform"));
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"ok\",\"data\":\"hi:alice\"}\n\ndata: {\"type\":\"done\"}\n\n"
    );

    let res = send_raw(
        addr,
        "GET /rspc/ctx.stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer expired\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"middleware_error\",\"error\":{\"code\":\"Expired\"}}\n\n"
    );

    // The opt-in setup boundary returns the same rejection as an HTTP error.
    let res = send_raw(
        early,
        "GET /rspc/ctx.stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer expired\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 401);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("vary"), Some("authorization"));
    assert_eq!(
        res.json(),
        json!({"type":"middleware_error","error":{"code":"Expired"}})
    );

    // 8. CallObserver observed ContextHeader and MiddlewareError with exact statuses!
    let events = observer.0.lock().unwrap().clone();
    assert!(events.iter().any(|e| e.key == "ctx.profile"
        && e.outcome == CallOutcome::ContextHeader
        && e.http_status == Some(401)));
    assert!(events.iter().any(|e| e.key == "ctx.profile"
        && e.outcome == CallOutcome::MiddlewareError
        && e.http_status == Some(403)));
    assert_eq!(
        events
            .iter()
            .filter(|e| e.key == "ctx.stream"
                && e.outcome == CallOutcome::MiddlewareError
                && e.http_status == Some(401))
            .count(),
        1
    );
    assert!(events.iter().any(|e| e.key == "ctx.stream"
        && e.outcome == CallOutcome::MiddlewareError
        && e.http_status == Some(200)));
}

mod single_flight {
    use super::*;
    use rspc::{Mutation, Query};

    #[derive(Default)]
    struct State {
        calls: AtomicUsize,
        clones: AtomicUsize,
        fail_clone: AtomicUsize,
        reads: AtomicUsize,
        started: Notify,
    }

    struct Root(Arc<State>);

    impl Clone for Root {
        fn clone(&self) -> Self {
            let count = self.0.clones.fetch_add(1, Ordering::SeqCst) + 1;
            assert_ne!(count, self.0.fail_clone.load(Ordering::SeqCst));
            Self(self.0.clone())
        }
    }

    fn read() -> Query<Root, u32, String, String> {
        Procedure::builder::<String>()
            .query(|Root(state), id| async move {
                state.reads.fetch_add(1, Ordering::SeqCst);
                match id {
                    1 => Err("denied".to_owned()),
                    2 => panic!("read failed"),
                    3 => Ok("x".repeat(4096)),
                    4 => {
                        state.started.notify_one();
                        std::future::pending().await
                    }
                    _ => Ok(format!("result {id}")),
                }
            })
            .response_limit(Some(512))
    }

    fn write() -> Mutation<Root, u32, u32, String> {
        Procedure::builder::<String>().mutation_with_invalidation(|_, id, changes| async move {
            changes.invalidate_all(read).unwrap();
            if id == 0 {
                return Err("failed write".into());
            }
            Ok(id)
        })
    }

    fn procedures(enabled: bool) -> rspc::Procedures<Root> {
        Router::new()
            .single_flight(enabled)
            .register("read.list", read)
            .register("write", write)
            .build()
            .unwrap()
            .0
    }

    async fn server(
        enabled: bool,
        limits: SingleFlight,
        body_limit: usize,
    ) -> (SocketAddr, Arc<State>) {
        let state = Arc::new(State::default());
        let factory = state.clone();
        let app = Endpoint::new(procedures(enabled), move |()| root(&factory))
            .single_flight(limits)
            .body_limit(body_limit)
            .mount("/rpc");
        (serve(app).await, state)
    }

    fn root(state: &Arc<State>) -> Root {
        state.calls.fetch_add(1, Ordering::SeqCst);
        Root(state.clone())
    }

    fn offer(id: u32) -> Value {
        json!({"path":["read.list"],"input":id})
    }

    #[tokio::test]
    async fn event_hints_select_only_matching_offers_and_survive_refresh() {
        struct Changed(u32);
        async fn edit(_: Root, id: u32, changes: rspc::Invalidator) -> Result<(), String> {
            changes.emit(Changed(id)).map_err(|e| e.to_string())
        }

        let (procedures, _) = Router::new()
            .single_flight(true)
            .procedure(
                "read.list",
                read().invalidated_by(|e: &Changed| rspc::Affected::One(e.0)),
            )
            .mutation("edit", edit)
            .build()
            .unwrap();
        let state = Arc::new(State::default());
        let factory = state.clone();
        let app = Endpoint::new(procedures, move |()| root(&factory))
            .single_flight(SingleFlight::new())
            .mount("/rpc");
        let addr = serve(app).await;
        let post = json!({"input":5,"refresh":[offer(6),offer(5)]});
        let response = post_envelope(addr, "/rpc/edit", &post.to_string()).await;
        assert_eq!(
            response.json(),
            json!({
                "type":"ok", "data":null, "invalidations":[offer(5)],
                "refreshed":[{"index":1,"data":"result 5"}]
            })
        );
        assert_eq!(state.reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn created_detail_requires_an_exact_hint_and_preserves_every_write() {
        let state = Arc::new(State::default());
        let next = AtomicUsize::new(1);
        let create = move |_: Root, changes: rspc::Invalidator| {
            let id = next.fetch_add(1, Ordering::SeqCst) as u32;
            async move {
                match id {
                    6 => changes.invalidate_all(read).unwrap(),
                    7 => changes.invalidate(read, 17).unwrap(),
                    _ => changes.invalidate(read, id).unwrap(),
                }
                Ok::<_, String>(id)
            }
        };
        let procedures = Router::new()
            .single_flight(true)
            .register("read.list", read)
            .procedure(
                "create",
                rspc::mutation(create).created_detail(read, |id| *id),
            )
            .build()
            .unwrap()
            .0;
        let factory = state.clone();
        let limit = r#","refreshed":[{"index":1,"input":5,"data":"result 5"}]"#.len();
        let app = Endpoint::new(procedures, move |()| root(&factory))
            .single_flight(SingleFlight::new().response_limit(limit))
            .mount("/rpc");
        let addr = serve(app).await;
        let detail = json!({"path":["read.list"],"from":"createdDetail"});
        for id in 1..=10 {
            let refresh = match id {
                8 => json!([{"path":["read","list"],"from":"createdDetail"}]),
                9 => json!([{"path":["read.list"],"from":"createdDetail","input":9}]),
                _ => json!([null, detail, detail]),
            };
            let post = json!({"input":null,"refresh":refresh,"timeoutMs":25});
            let res = post_envelope(addr, "/rpc/create", &post.to_string()).await;
            assert_eq!(res.status, 200);
            let hint = match id {
                6 => json!({"path":["read.list"]}),
                7 => json!({"path":["read.list"],"input":17}),
                _ => offer(id),
            };
            let mut expected = json!({"type":"ok","data":id,"invalidations":[hint]});
            // 1–4 deny, panic, exceed the query limit, or time out. 5 fits
            // exactly. 6–9 never dispatch. 10 exceeds the shared slot budget.
            if id == 5 {
                expected["refreshed"] = json!([{"index":1,"input":5,"data":"result 5"}]);
            }
            assert_eq!(res.json(), expected);
        }
        assert_eq!(state.reads.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn ambiguous_candidates_are_ignored_and_do_not_consume_read_slots() {
        let (addr, state) = server(true, SingleFlight::new(), rspc_axum::DEFAULT_BODY_LIMIT).await;
        let post = r#"{"input":5,"refresh":[
          {"path":["read.list"],"input":{"k":1,"k":2}},
          {"path":["read.list"],"input":9007199254740993},
          {"path":["read.list"],"input":0.1234567890123456789},
          {"path":["read.list"],"input":5},{"path":["read.list"],"input":6},
          {"path":["read.list"],"input":7},{"path":["read.list"],"input":8},
          {"path":["read.list"],"input":9}
        ]}"#;
        let res = post_envelope(addr, "/rpc/write", post).await;
        assert_eq!(res.json()["refreshed"].as_array().unwrap().len(), 5);
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn both_sides_opt_in_and_the_lower_read_limit_wins_after_matching() {
        for (enabled, hard, soft, expected) in [
            (true, 8, Some(2), 2),
            (true, 6, Some(20), 6),
            (true, 6, None, 6),
            (true, 0, Some(2), 0),
            (true, 8, Some(0), 0),
            (false, 8, Some(2), 0),
        ] {
            // {"input":1} exactly fills the base allowance, even with SFM off.
            let (addr, state) = server(enabled, SingleFlight::new().max_reads(hard), 11).await;
            let mut offers = vec![json!({"path":["other"],"input":5}), offer(5), offer(5)];
            offers.extend((6..=12).map(offer));
            let mut post = json!({"input":1, "refresh":offers});
            if let Some(soft) = soft {
                post["maxReads"] = json!(soft);
            }
            let res = post_envelope(addr, "/rpc/write", &post.to_string()).await;
            assert_eq!(res.status, 200);
            let body = res.json();
            assert_eq!(body["invalidations"], json!([{"path":["read.list"]}]));
            assert_eq!(state.calls.load(Ordering::SeqCst), 1);
            assert_eq!(state.reads.load(Ordering::SeqCst), expected);
            // Snapshot only when both sides allow reads, then clone once per read.
            assert_eq!(
                state.clones.load(Ordering::SeqCst),
                expected + usize::from(expected > 0)
            );
            if expected == 0 {
                assert!(body.get("refreshed").is_none());
            } else {
                let items = body["refreshed"].as_array().unwrap();
                assert_eq!(items.len(), expected);
                assert!(items.contains(&json!({"index":1,"data":"result 5"})));
                assert!(items.contains(&json!({"index":3,"data":"result 6"})));
            }
        }
    }

    #[tokio::test]
    async fn refresh_deadlines_and_parallelism_bound_only_optional_work() {
        // A pending first read blocks the second only at concurrency one.
        for (parallel, server_ms, client_ms, reads) in [
            (1, 30_000, 50, 1),
            (2, 50, 30_000, 2),
            (2, 0, 100, 0),
            (2, 100, 0, 0),
        ] {
            let limits = SingleFlight::new()
                .concurrency(parallel)
                .timeout(Duration::from_millis(server_ms));
            let (addr, state) = server(true, limits, rspc_axum::DEFAULT_BODY_LIMIT).await;
            let post = json!({"input":1, "refresh":[offer(4), offer(5)], "timeoutMs":client_ms});
            let res = tokio::time::timeout(
                Duration::from_secs(2),
                post_envelope(addr, "/rpc/write", &post.to_string()),
            )
            .await
            .unwrap();
            assert_eq!(res.status, 200);
            assert_eq!(state.reads.load(Ordering::SeqCst), reads);
            let body = res.json();
            assert_eq!(body["invalidations"], json!([{"path":["read.list"]}]));
            if reads == 2 {
                assert_eq!(body["refreshed"], json!([{"index":1,"data":"result 5"}]));
            } else {
                assert!(body.get("refreshed").is_none());
            }
        }
    }

    #[tokio::test]
    async fn refresh_budgets_are_distinct_from_procedure_failures() {
        use rspc::{CallEvent, CallObserver, CallOutcome};
        #[derive(Default)]
        struct Events(std::sync::Mutex<Vec<CallEvent>>);
        impl CallObserver for Events {
            fn on_call(&self, event: CallEvent) {
                self.0.lock().unwrap().push(event);
            }
        }
        for (input, bytes, outcome, status) in [
            (5, 12, CallOutcome::RefreshSkipped, None),
            (4, 1024, CallOutcome::RefreshSkipped, None),
            (3, 1024, CallOutcome::Internal, Some(500)),
            (2, 12, CallOutcome::Internal, Some(500)),
            (5, 1024, CallOutcome::Ok, Some(200)),
        ] {
            let events = Arc::new(Events::default());
            let state = Arc::new(State::default());
            let app = Endpoint::new(procedures(true), move |()| root(&state))
                .observer(events.clone())
                .single_flight(
                    SingleFlight::new()
                        .response_limit(bytes)
                        .timeout(Duration::from_millis(50)),
                )
                .mount("/rpc");
            let post = json!({"input":1,"refresh":[offer(input)]});
            let res = post_envelope(serve(app).await, "/rpc/write", &post.to_string()).await;
            assert_eq!(res.status, 200);
            assert_eq!(res.json()["invalidations"], json!([{"path":["read.list"]}]));
            let events = events.0.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].parent_trace_id, Some(events[0].trace_id));
            assert_eq!(events[1].outcome, outcome);
            assert_eq!(events[1].http_status, status);
        }
    }

    #[tokio::test]
    async fn optional_byte_limit_excludes_framing_overflow_without_losing_hints() {
        let post = json!({"input":1, "refresh":[offer(5),offer(6)]}).to_string();
        let first = r#","refreshed":[{"index":0,"data":"result 5"}]"#.len();
        for limit in [0, first - 1, first] {
            let limits = SingleFlight::new().response_limit(limit).concurrency(1);
            let (addr, state) = server(true, limits, rspc_axum::DEFAULT_BODY_LIMIT).await;
            let res = post_envelope(addr, "/rpc/write", &post).await;
            assert_eq!(res.status, 200);
            let body = res.json();
            assert_eq!(body["invalidations"], json!([{"path":["read.list"]}]));
            if limit == first {
                assert_eq!(body["refreshed"], json!([{"index":0,"data":"result 5"}]));
            } else {
                assert!(body.get("refreshed").is_none());
            }
            if limit == 0 {
                assert_eq!(state.reads.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn filters_before_capping_and_preserves_wire_indices_and_base_limits() {
        let (addr, state) = server(true, SingleFlight::new(), 11).await;
        for bad in [
            "",
            "1",
            "{}",
            "[]",
            r#"{"input":0,"input":1}"#,
            r#"{"input":1,"refresh":null}"#,
            r#"{"input":1,"maxReads":1}"#,
            r#"{"input":1,"refresh":[],"maxReads":null}"#,
            r#"{"input":1,"refresh":[],"maxReads":1.5}"#,
            r#"{"input":1,"refresh":[],"maxReads":-1}"#,
            r#"{"input":1,"refresh":[],"maxReads":1,"maxReads":2}"#,
            r#"{"input":1,"timeoutMs":1}"#,
            r#"{"input":1,"refresh":[],"timeoutMs":null}"#,
            r#"{"input":1,"refresh":[],"timeoutMs":-1}"#,
            r#"{"input":1,"refresh":[],"timeoutMs":1.5}"#,
            r#"{"input":1,"refresh":[],"timeoutMs":1,"timeoutMs":1}"#,
        ] {
            assert_eq!(post_envelope(addr, "/rpc/write", bad).await.status, 400);
        }
        let refresh = json!([null,{"path":["read","list"],"input":7},{"path":["read.list"]}, {"path":["write"],"input":1},offer(5),offer(5),offer(6)]);
        let post = |input| {
            json!({"input":input,"refresh":refresh,"maxReads":2,"timeoutMs":500}).to_string()
        };
        assert_eq!(
            post_envelope(addr, "/rpc/write", &post(10)).await.status,
            413
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        let error = post_envelope(addr, "/rpc/write", &post(0)).await;
        assert_eq!(error.status, 422);
        assert_eq!(state.reads.load(Ordering::SeqCst), 0);
        let res = post_envelope(addr, "/rpc/write", &post(1)).await;
        assert_eq!(res.status, 200);
        assert_eq!(res.header("cache-control"), Some("private, no-store"));
        assert_eq!(
            res.header("content-length")
                .unwrap()
                .parse::<usize>()
                .unwrap(),
            res.body.len()
        );
        let body = res.json();
        assert_eq!(body["invalidations"], json!([{"path":["read.list"]}]));
        let results = body["refreshed"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.contains(&json!({"index":4,"data":"result 5"})));
        assert!(results.contains(&json!({"index":6,"data":"result 6"})));
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn snapshot_and_read_clone_panics_preserve_the_write() {
        for failed_clone in [1, 2] {
            let (addr, state) =
                server(true, SingleFlight::new(), rspc_axum::DEFAULT_BODY_LIMIT).await;
            state.fail_clone.store(failed_clone, Ordering::SeqCst);
            let base = post_json(addr, "/rpc/write", "1").await;
            assert_eq!(state.clones.load(Ordering::SeqCst), 0);
            let post = json!({"input":1,"refresh":[offer(5)]});
            let res = post_envelope(addr, "/rpc/write", &post.to_string()).await;
            assert_eq!(res.status, 200);
            assert_eq!(res.body, base.body);
            assert_eq!(state.clones.load(Ordering::SeqCst), failed_clone);
            assert_eq!(state.reads.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn failed_optional_reads_never_replace_a_write() {
        let (addr, state) = server(true, SingleFlight::new(), rspc_axum::DEFAULT_BODY_LIMIT).await;
        for bad in [1, 2, 3, 4] {
            let post = json!({"input":1,"refresh":[offer(bad),offer(5)]});
            let res = post_envelope(addr, "/rpc/write", &post.to_string()).await;
            assert_eq!(res.status, 200);
            assert_eq!(
                res.json(),
                json!({"type":"ok","data":1,"invalidations":[{"path":["read.list"]}],"refreshed":[{"index":1,"data":"result 5"}]})
            );
        }
        let base = post_json(addr, "/rpc/write", "1").await;
        let tight = serve(
            Endpoint::new(procedures(true), move |()| root(&state))
                .response_limit(Some(base.body.len()))
                .mount("/rpc"),
        )
        .await;
        let post = json!({"input":1,"refresh":[offer(5)]}).to_string();
        assert_eq!(
            post_envelope(tight, "/rpc/write", &post).await.body,
            base.body
        );
    }

    #[tokio::test]
    async fn stalled_reads_release_write_permits_and_stop_on_shutdown() {
        let state = Arc::new(State::default());
        let factory = state.clone();
        let procedures = procedures(true);
        let (app, shutdown) = Endpoint::new(procedures, move |()| root(&factory))
            .supervise_mutations(true)
            .max_concurrent_mutations(Some(1))
            .mount_with_shutdown("/rpc");
        let addr = serve(app).await;
        let task = tokio::spawn(async move {
            post_envelope(
                addr,
                "/rpc/write",
                &json!({"input":1,"refresh":[offer(4)]}).to_string(),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), state.started.notified())
            .await
            .unwrap();
        assert_eq!(shutdown.in_flight_mutations(), 0);
        assert_eq!(post_json(addr, "/rpc/write", "2").await.status, 200);
        shutdown.shutdown().await;
        let res = task.await.unwrap();
        assert_eq!(res.status, 200);
        assert!(res.json().get("refreshed").is_none());
    }
}

#[tokio::test]
async fn single_flight_reauthorizes_each_query_and_requires_declared_headers() {
    use rspc::{middleware::Layer, ContextHeader, ContextHeaderError};

    struct Account(String);
    impl ContextHeader for Account {
        const KEY: &'static str = "account";
        const HEADER: &'static str = "x-account";
        fn parse(value: &str) -> Result<Self, ContextHeaderError> {
            Ok(Self(value.to_owned()))
        }
    }

    #[derive(Clone)]
    struct Identity {
        cookie: String,
        checks: Arc<AtomicUsize>,
    }

    async fn protected(name: String, _: Option<u32>) -> Result<String, String> {
        Ok(name)
    }

    async fn write(_: Identity, changes: rspc::Invalidator) -> Result<u32, String> {
        changes.invalidate(protected, None).unwrap();
        changes.invalidate(protected, Some(1)).unwrap();
        Ok(1)
    }

    let read_access = Layer::<Identity, String, Account, String>::map(|ctx, account| async move {
        ctx.checks.fetch_add(1, Ordering::SeqCst);
        if account.0 == "writer" || ctx.cookie == "demo=blocked" {
            return Err("cannot read".to_string());
        }
        Ok(ctx.cookie)
    });
    let write_access = Layer::<Identity, Identity, Account, String>::map(|mut ctx, _| async move {
        ctx.checks.fetch_add(1, Ordering::SeqCst);
        ctx.cookie.clear(); // Reads need the original identity.
        Ok(ctx)
    });
    let (procedures, _) = Router::new()
        .single_flight(true)
        .procedure("protected", rspc::query(protected).with(read_access))
        .procedure(
            "write",
            rspc::mutation(write)
                .created_detail(protected, |id| Some(*id))
                .with(write_access),
        )
        .procedure(
            "unscoped",
            rspc::mutation(|ctx, changes: rspc::Invalidator| write(ctx, changes))
                .created_detail(protected, |id| Some(*id)),
        )
        .build()
        .unwrap();
    let extractions = Arc::new(AtomicUsize::new(0));
    let checks = Arc::new(AtomicUsize::new(0));
    let extracted = extractions.clone();
    let seen = checks.clone();
    let (app, shutdown) = Endpoint::new(
        procedures,
        move |method: axum::http::Method, parts: Parts| {
            assert_eq!(method, "POST");
            extracted.fetch_add(1, Ordering::SeqCst);
            Identity {
                cookie: parts.headers["cookie"].to_str().unwrap().to_owned(),
                checks: seen.clone(),
            }
        },
    )
    .supervise_mutations(true)
    .mount_with_shutdown("/rpc");
    let addr = serve(app).await;
    let request = |path: &str, role: &str, user: &str| {
        let body = r#"{"input":null,"refresh":[{"path":["protected"],"input":2},{"path":["protected"],"input":null},{"path":["protected"],"from":"createdDetail"}]}"#;
        format!("POST /rpc/{path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Account: {role}\r\nCookie: demo={user}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())
    };
    for (path, role, user, allowed) in [
        ("write", "reader", "first", true),
        ("write", "writer", "first", false),
        ("write", "reader", "blocked", false),
        ("write", "reader", "second", true),
        ("unscoped", "reader", "second", false),
    ] {
        let res = send_raw(addr, &request(path, role, user)).await;
        assert_eq!(res.status, 200);
        let body = res.json();
        assert_eq!(
            body["invalidations"],
            json!([
                {"path":["protected"],"input":null}, {"path":["protected"],"input":1}
            ])
        );
        if allowed {
            let reads = body["refreshed"].as_array().unwrap();
            assert_eq!(reads.len(), 2);
            assert!(reads.contains(&json!({"index":1,"data":format!("demo={user}")})));
            assert!(reads.contains(&json!({"index":2,"input":1,"data":format!("demo={user}")})));
        } else {
            assert!(body.get("refreshed").is_none());
        }
    }
    shutdown.begin_shutdown();
    let late = request("write", "reader", "late");
    assert_eq!(send_raw(addr, &late).await.status, 503);
    assert_eq!(extractions.load(Ordering::SeqCst), 5);
    assert_eq!(checks.load(Ordering::SeqCst), 12); // Four writes and eight read checks.
}

#[path = "protocol/subscription_setup.rs"]
mod subscription_setup;

mod response_metadata {
    use super::*;
    use rspc::middleware::Layer;
    use rspc_axum::{ResponseMeta, ResponseMetaError};
    use std::sync::OnceLock;

    fn values<'a>(response: &'a RawResponse, name: &str) -> Vec<&'a str> {
        response
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    #[tokio::test]
    async fn res_04_replaces_appends_and_keeps_transport_fields() {
        use ResponseMetaError::*;
        let (procedures, _) = Router::new()
            .query("login", |reply: ResponseMeta| async move {
                reply.set("X-Example", "old").unwrap();
                reply.set("x-example", "first").unwrap();
                reply.append("x-example", "second").unwrap();
                reply.append_cookie("sid=fresh; HttpOnly").unwrap();
                reply.append_cookie("csrf=token; Secure").unwrap();
                reply
                    .on_middleware_error(401)
                    .append_cookie("sid=; Max-Age=0")
                    .unwrap();
                for name in [
                    "Status",
                    "Content-Length",
                    "Transfer-Encoding",
                    "Content-Type",
                    "Content-Encoding",
                    "Cache-Control",
                    "Vary",
                    "X-Rspc-Trace-Id",
                    "X-Accel-Buffering",
                    "Set-Cookie",
                ] {
                    assert_eq!(reply.append(name, "bad"), Err(Reserved));
                }
                assert_eq!(reply.set("bad name", "x"), Err(InvalidName));
                assert_eq!(reply.set("x-example", "bad\r\nx: y"), Err(InvalidValue));
                assert_eq!(reply.append_cookie("bad cookie"), Err(InvalidValue));
                assert_eq!(
                    reply.append_cookie("a=b; Path=/\r\nx: y"),
                    Err(InvalidValue)
                );
                assert_eq!(
                    reply.on_middleware_error(500).set("x", "y"),
                    Err(InvalidStatus)
                );
                Ok::<_, String>(())
            })
            .build()
            .unwrap();
        let addr = serve(
            Endpoint::new(procedures, |()| ResponseMeta::default())
                .response_meta(|ctx, reply| *ctx = reply)
                .expose_trace_id_header(true)
                .mount("/rpc"),
        )
        .await;
        let res = request(addr, "GET /rpc/login").await;
        assert_eq!(res.status, 200);
        assert_eq!(values(&res, "x-example"), ["first", "second"]);
        assert_eq!(
            values(&res, "set-cookie"),
            ["sid=fresh; HttpOnly", "csrf=token; Secure"]
        );
        assert_eq!(values(&res, "cache-control"), ["private, no-store"]);
        assert_eq!(res.header("x-rspc-trace-id"), Some("1"));
    }

    #[tokio::test]
    async fn res_04_rolls_back_except_for_matching_middleware_rejection() {
        #[derive(Debug, Serialize, Type)]
        struct Expired;
        impl Error for Expired {
            fn into_procedure_error(self) -> ProcedureError {
                ResolverError::from_value(self).into()
            }
            fn http_status(&self) -> u16 {
                401
            }
        }
        let reject = Layer::<ResponseMeta, (), (), Expired>::map(|reply, ()| async move {
            reply
                .on_middleware_error(401)
                .append_cookie("sid=; Max-Age=0")
                .unwrap();
            Err(Expired)
        });
        let (mut procedures, _) = Router::new()
            .procedure(
                "expired",
                rspc::query(|()| async { Ok::<_, String>(()) }).with(reject),
            )
            .mutation("encoding", |_: ResponseMeta| async {
                Ok::<_, String>(FailingSerialize)
            })
            .mutation("domain", |_: ResponseMeta| async {
                Err::<(), _>("denied".to_owned())
            })
            .mutation("size", |_: ResponseMeta| async {
                Ok::<_, String>("x".repeat(512))
            })
            .mutation("timeout", |_: ResponseMeta| {
                std::future::pending::<Result<(), String>>()
            })
            .mutation("panic", |_: ResponseMeta| async {
                Ok::<_, String>(PanickingSerialize)
            })
            .build()
            .unwrap();
        procedures.insert(
            "two".into(),
            LowLevelProcedure::new(ProcedureKind::Query, |_, _| {
                ProcedureStream::from_stream(stream::iter([Ok(1), Ok(2)]))
            }),
        );
        let addr = serve(
            Endpoint::new(procedures, |()| ResponseMeta::default())
                .response_meta(|ctx, reply| {
                    reply.set("x-staged", "yes").unwrap();
                    reply.append_cookie("uncommitted=1").unwrap();
                    reply
                        .on_middleware_error(422)
                        .append_cookie("wrong=1")
                        .unwrap();
                    *ctx = reply;
                })
                .response_limit(Some(128))
                .timeout(Some(Duration::from_millis(50)))
                .mount("/rpc"),
        )
        .await;
        for (path, status) in [
            ("encoding", 500),
            ("panic", 500),
            ("timeout", 504),
            ("size", 500),
            ("two", 500),
            ("domain", 422),
            ("expired", 401),
        ] {
            let res = post_json(addr, &format!("/rpc/{path}"), "null").await;
            assert_eq!(res.status, status, "{path}");
            assert_eq!(res.header("x-staged"), None);
            if status == 401 {
                assert_eq!(res.json()["type"], "middleware_error");
                assert_eq!(values(&res, "set-cookie"), ["sid=; Max-Age=0"]);
                assert_eq!(res.header("cache-control"), Some("private, no-store"));
            } else {
                assert_eq!(res.header("set-cookie"), None);
                assert_eq!(res.header("cache-control"), Some("no-store"));
            }
        }
    }

    #[tokio::test]
    async fn res_04_seals_before_reads_and_skips_them_on_workspace_switch() {
        #[derive(Clone)]
        struct Context {
            workspace: String,
            reply: ResponseMeta,
            retained: Arc<OnceLock<ResponseMeta>>,
            reads: Arc<AtomicUsize>,
        }
        async fn summary(ctx: Context, id: u32) -> Result<String, String> {
            ctx.reads.fetch_add(1, Ordering::SeqCst);
            for handle in [&ctx.reply, ctx.retained.get().unwrap()] {
                assert_eq!(
                    handle.append_cookie("read=1"),
                    Err(ResponseMetaError::Closed)
                );
            }
            if id == 1 {
                return Err("denied".into());
            }
            Ok(ctx.workspace)
        }
        async fn update(
            ctx: Context,
            switch: bool,
            changes: rspc::Invalidator,
        ) -> Result<(), String> {
            ctx.reply.set("x-primary", "yes").unwrap();
            ctx.retained.set(ctx.reply.clone()).unwrap();
            if switch {
                ctx.reply.append_cookie("ws=b; Path=/").unwrap();
            }
            changes.invalidate_all(summary).unwrap();
            Ok(())
        }
        let (procedures, _) = Router::new()
            .single_flight(true)
            .query("summary", summary)
            .mutation("update", update)
            .build()
            .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let addr = serve(
            Endpoint::new(procedures, move |parts: Parts| Context {
                workspace: parts.headers["cookie"].to_str().unwrap().to_owned(),
                reply: ResponseMeta::default(),
                retained: Arc::default(),
                reads: counter.clone(),
            })
            .response_meta(|ctx, reply| ctx.reply = reply)
            .supervise_mutations(true)
            .mount("/rpc"),
        )
        .await;
        for switch in [true, false] {
            let body = json!({"input": switch, "refresh": [
                {"path":["summary"],"input":0}, {"path":["summary"],"input":1}
            ]})
            .to_string();
            let res = send_raw(addr, &format!(
                "POST /rpc/update HTTP/1.1\r\nHost: localhost\r\nCookie: ws=a\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            )).await;
            assert_eq!(res.status, 200);
            assert_eq!(res.header("x-primary"), Some("yes"));
            assert_eq!(res.header("cache-control"), Some("private, no-store"));
            assert_eq!(res.json()["invalidations"], json!([{"path":["summary"]}]));
            if switch {
                assert_eq!(values(&res, "set-cookie"), ["ws=b; Path=/"]);
                assert!(res.json().get("refreshed").is_none());
                assert_eq!(reads.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(res.header("set-cookie"), None);
                assert_eq!(res.json()["refreshed"], json!([{"index":0,"data":"ws=a"}]));
                assert_eq!(reads.load(Ordering::SeqCst), 2);
            }
        }
    }
}
