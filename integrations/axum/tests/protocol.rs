#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]

mod support;

use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::http::request::Parts;
use futures_core::Stream;
use futures_util::stream;
use rspc::{
    CallContext, Error, Procedure, ProcedureError, ProcedureKind, ProcedureStream, ResolverError,
    Router,
};
use rspc_axum::{Endpoint, HttpContext, SingleFlight};
use rspc_procedure::Procedure as LowLevelProcedure;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;
use support::{open, open_raw, serve};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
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

async fn request(addr: SocketAddr, line: &str) -> RawResponse {
    read_response(open(addr, line, "").await).await
}

fn bearer_get(path: &str, user: &str) -> String {
    format!(
        "GET /rspc/{path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {user}\r\nConnection: close\r\n\r\n"
    )
}

async fn get_as(addr: SocketAddr, path: &str, user: &str) -> RawResponse {
    send_raw(addr, &bearer_get(path, user)).await
}

async fn post_json(addr: SocketAddr, path: &str, body: &str) -> RawResponse {
    let body = format!(r#"{{"input":{body}}}"#);
    post_envelope(addr, path, &body).await
}

async fn post_envelope(addr: SocketAddr, path: &str, body: &str) -> RawResponse {
    read_response(open_post(addr, path, body).await).await
}

async fn post_with_headers(addr: SocketAddr, path: &str, body: &str, headers: &str) -> RawResponse {
    read_response(open_post_with_headers(addr, path, body, headers).await).await
}

async fn open_post(addr: SocketAddr, path: &str, body: &str) -> TcpStream {
    open_post_with_headers(addr, path, body, "").await
}

async fn open_post_with_headers(
    addr: SocketAddr,
    path: &str,
    body: &str,
    headers: &str,
) -> TcpStream {
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    open_raw(addr, &req).await
}

async fn send_raw(addr: SocketAddr, request: &str) -> RawResponse {
    read_response(open_raw(addr, request).await).await
}

async fn read_response(mut stream: TcpStream) -> RawResponse {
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

    // Low-level procedures can also return a domain error synchronously (RES-03).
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
    let mut tcp = open(srv.addr, "GET /rspc/sub.gated", "").await;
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
    let mut tcp = open(srv.addr, "GET /rspc/sub.idle", "").await;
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
        let _tcp = open(srv.addr, "GET /rspc/query.slow", "").await;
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
        let mut tcp = open(srv.addr, "GET /rspc/sub.idle", "").await;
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
        let _tcp = open_post(srv.addr, "/rspc/mutation.slow", r#"{"input":null}"#).await;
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
        let _tcp = open_post(addr, "/rspc/mutation.gated", r#"{"input":null}"#).await;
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
    let mut sse_tcp = open(addr, "GET /rspc/sub.idle", "").await;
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
        let _tcp = open_post(addr, "/rspc/root_slow_mut", r#"{"input":null}"#).await;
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
        let _tcp = open_post(addr, "/rspc/billing.charge", r#"{"input":null}"#).await;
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
        let _tcp = open_post(addr, "/rspc/billing.preview", r#"{"input":null}"#).await;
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
    let survivor = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    let panic_app = Endpoint::new(&procs, |()| ())
        .observer(Arc::new(PanickingObserver))
        .observer(survivor.clone())
        .mount("/rspc");
    let addr_p = serve(panic_app).await;
    let res = request(addr_p, "GET /rspc/ok?input=41").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": 42 }));
    assert_eq!(survivor.0.lock().unwrap()[0].outcome, CallOutcome::Ok);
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
        let _tcp = open(addr, "GET /rspc/cancel_me", "").await;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Cancelled SSE after 1 item emitted
    {
        let mut tcp = open(addr, "GET /rspc/sub_cancel", "").await;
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
    assert!(
        panic_ev
            .internal_error
            .as_deref()
            .unwrap()
            .contains("OBSERVER_CAPTURED_PANIC")
    );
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

struct AuthHeader(String);
impl CallContext for AuthHeader {
    const KEY: &'static str = "auth";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw == "panic" {
            panic!("TOP_SECRET_CTX_PANIC");
        }
        Ok(Self(raw.to_string()))
    }
}

#[tokio::test]
async fn ctx_01_to_05_and_middleware_error_http_sse_and_observer() {
    use rspc::middleware::Layer;
    use rspc_procedure::{CallEvent, CallObserver, CallOutcome};
    use std::{convert::Infallible, sync::Mutex};

    struct TenantHeader(String);
    impl CallContext for TenantHeader {
        const KEY: &'static str = "tenant";
        const SENSITIVE: bool = false;

        fn parse(raw: &str) -> Result<Self, &'static str> {
            if raw.starts_with("t_") {
                Ok(Self(raw.to_string()))
            } else {
                Err("invalid tenant prefix")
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
    let routes = HttpContext::new()
        .bearer::<AuthHeader>()
        .header::<TenantHeader>("x-tenant-id")
        .bind(procs)
        .unwrap();
    let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    let app = Endpoint::new(routes, move |()| {
        ctx_fn_calls_c.fetch_add(1, Ordering::SeqCst);
    })
    .observer(Arc::clone(&observer) as Arc<dyn CallObserver>)
    .mount("/rspc");

    let addr = serve(app).await;

    // 1. CTX-02 & CTX-03: missing required Bearer header -> 401 BadContext BEFORE ctx_fn runs!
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
    assert_eq!(res.json()["code"], "BadContext");
    assert_eq!(res.json()["reason"], "missing");
    assert_eq!(res.json()["key"], "auth");
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // POST body smuggling ignored too; POST gets `private, no-store` and no `Vary`.
    let body = r#"{"input":{"authorization":"Bearer alice"}}"#;
    let res = post_envelope(addr, "/rspc/ctx.update", body).await;
    assert_eq!(res.status, 401);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("vary"), None);
    assert_eq!(res.json()["code"], "BadContext");
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 2. Duplicate header -> 400 BadContext before ctx_fn!
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer a\r\nAuthorization: Bearer b\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "BadContext");
    assert_eq!(res.json()["reason"], "duplicate");
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 3. Optional header invalid -> 400 BadContext (never degrades to None, no raw echo!)
    let res = send_raw(
        addr,
        "GET /rspc/ctx.profile HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer alice\r\nX-Tenant-Id: SECRET_BAD_TENANT\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "BadContext");
    assert_eq!(res.json()["reason"], "invalid");
    assert_eq!(res.json()["key"], "tenant");
    assert!(!String::from_utf8_lossy(&res.body).contains("SECRET_BAD_TENANT"));
    assert_eq!(ctx_fn_calls.load(Ordering::SeqCst), 0);

    // 4. Parser panicking -> 500 Internal with NO secret leak!
    let res = get_as(addr, "ctx.profile", "panic").await;
    assert_eq!(res.status, 500);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));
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
    let res = get_as(addr, "ctx.profile", "forbidden").await;
    assert_eq!(res.status, 403);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "middleware_error", "error": { "code": "Forbidden" } })
    );

    let res = get_as(addr, "ctx.profile", "bug").await;
    assert_eq!(res.status, 500);
    assert_eq!(res.json()["code"], "Internal");

    // 7. Subscription: only open SSE after authentication succeeds; contextual SSE is private + Vary on GET (Probe 13)
    let res = get_as(addr, "ctx.stream", "alice").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(
        res.header("cache-control"),
        Some("private, no-store, no-transform")
    );
    assert_eq!(res.header("vary"), Some("authorization"));
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"ok\",\"data\":\"hi:alice\"}\n\ndata: {\"type\":\"done\"}\n\n"
    );

    let res = get_as(addr, "ctx.stream", "expired").await;
    assert_eq!(res.status, 401);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("vary"), Some("authorization"));
    assert_eq!(
        res.json(),
        json!({"type":"middleware_error","error":{"code":"Expired"}})
    );

    // 8. CallObserver observed BadContext and MiddlewareError with exact statuses!
    let events = observer.0.lock().unwrap().clone();
    assert!(events.iter().any(|e| e.key == "ctx.profile"
        && e.outcome == CallOutcome::BadContext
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
    assert!(!events.iter().any(|e| e.key == "ctx.stream"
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
            .reads([SfmTag::List])
    }

    #[derive(rspc::Tag)]
    enum SfmTag {
        List,
    }

    fn write() -> Mutation<Root, u32, u32, String> {
        Procedure::builder::<String>()
            .mutation(|_, id| async move {
                if id == 0 {
                    return Err("failed write".into());
                }
                Ok(id)
            })
            .writes([SfmTag::List])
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
            assert_eq!(body["change"], json!({"tags":["SfmTag/List"]}));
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
                assert!(
                    items
                        .iter()
                        .any(|i| i["index"] == 1 && i["data"] == "result 5")
                );
                assert!(
                    items
                        .iter()
                        .any(|i| i["index"] == 3 && i["data"] == "result 6")
                );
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
            assert_eq!(body["change"], json!({"tags":["SfmTag/List"]}));
            if reads == 2 {
                let items = body["refreshed"].as_array().unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0]["index"], 1);
                assert_eq!(items[0]["data"], "result 5");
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
            assert_eq!(res.json()["change"], json!({"tags":["SfmTag/List"]}));
            let events = events.0.lock().unwrap();
            assert_eq!(events.len(), 2);
            let (read, write) = (&events[0], &events[1]);
            assert_eq!(read.parent_trace_id, Some(write.trace_id));
            assert_eq!(read.outcome, outcome);
            assert_eq!(read.http_status, status);
            let summary = write.single_flight.unwrap();
            assert_eq!(summary.offered, 1);
            assert_eq!(summary.refreshed, usize::from(outcome == CallOutcome::Ok));
            assert_eq!(summary.skipped, 1 - summary.refreshed);
        }
    }

    #[tokio::test]
    async fn optional_byte_limit_excludes_framing_overflow_without_losing_change() {
        let (probe_addr, _) =
            server(true, SingleFlight::new(), rspc_axum::DEFAULT_BODY_LIMIT).await;
        let base_len = post_json(probe_addr, "/rpc/write", "1").await.body.len();
        let one_len = post_envelope(
            probe_addr,
            "/rpc/write",
            &json!({"input":1, "refresh":[offer(5)]}).to_string(),
        )
        .await
        .body
        .len();
        let first = one_len - base_len;
        let post = json!({"input":1, "refresh":[offer(5),offer(6)]}).to_string();
        for limit in [0, first - 1, first] {
            let limits = SingleFlight::new().response_limit(limit).concurrency(1);
            let (addr, state) = server(true, limits, rspc_axum::DEFAULT_BODY_LIMIT).await;
            let res = post_envelope(addr, "/rpc/write", &post).await;
            assert_eq!(res.status, 200);
            let body = res.json();
            assert_eq!(body["change"], json!({"tags":["SfmTag/List"]}));
            if limit == first {
                let items = body["refreshed"].as_array().unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0]["index"], 0);
                assert_eq!(items[0]["data"], "result 5");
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
        assert_eq!(body["change"], json!({"tags":["SfmTag/List"]}));
        let results = body["refreshed"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .any(|i| i["index"] == 4 && i["data"] == "result 5")
        );
        assert!(
            results
                .iter()
                .any(|i| i["index"] == 6 && i["data"] == "result 6")
        );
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
            let body = res.json();
            assert_eq!(body["type"], "ok");
            assert_eq!(body["data"], 1);
            assert_eq!(body["change"], json!({"tags":["SfmTag/List"]}));
            let refreshed = body["refreshed"].as_array().unwrap();
            assert_eq!(refreshed.len(), 1);
            assert_eq!(refreshed[0]["index"], 1);
            assert_eq!(refreshed[0]["data"], "result 5");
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
    use rspc::middleware::Layer;

    struct Account(String);
    impl CallContext for Account {
        const KEY: &'static str = "account";
        const SENSITIVE: bool = false;
        fn parse(value: &str) -> Result<Self, &'static str> {
            Ok(Self(value.to_owned()))
        }
    }

    #[derive(Clone)]
    struct Identity {
        cookie: String,
        checks: Arc<AtomicUsize>,
    }

    #[derive(rspc::Tag)]
    enum AuthTag {
        Null,
        Item(u32),
    }

    async fn protected(name: String, _: Option<u32>) -> Result<String, String> {
        Ok(name)
    }

    async fn write(_: Identity, deps: rspc::Deps) -> Result<(), String> {
        deps.write(AuthTag::Null);
        deps.write(AuthTag::Item(1));
        Ok(())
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
        .procedure("write", rspc::mutation(write).with(write_access))
        .mutation("unscoped", |ctx, deps: rspc::Deps| write(ctx, deps))
        .build()
        .unwrap();
    let routes = HttpContext::new()
        .header::<Account>("x-account")
        .bind(procedures)
        .unwrap();
    let extractions = Arc::new(AtomicUsize::new(0));
    let checks = Arc::new(AtomicUsize::new(0));
    let extracted = extractions.clone();
    let seen = checks.clone();
    let (app, shutdown) = Endpoint::new(routes, move |method: axum::http::Method, parts: Parts| {
        assert_eq!(method, "POST");
        extracted.fetch_add(1, Ordering::SeqCst);
        Identity {
            cookie: parts.headers["cookie"].to_str().unwrap().to_owned(),
            checks: seen.clone(),
        }
    })
    .supervise_mutations(true)
    .mount_with_shutdown("/rpc");
    let addr = serve(app).await;
    let request = async |path: &str, role: &str, user: &str| {
        let body = r#"{"input":null,"refresh":[{"path":["protected"],"input":2,"tags":["AuthTag/Item/2"]},{"path":["protected"],"input":null,"tags":["AuthTag/Null"]},{"path":["protected"],"input":1,"tags":["AuthTag/Item/1"]}]}"#;
        let headers = format!("X-Account: {role}\r\nCookie: demo={user}\r\n");
        post_with_headers(addr, &format!("/rpc/{path}"), body, &headers).await
    };
    for (path, role, user, allowed) in [
        ("write", "reader", "first", true),
        ("write", "writer", "first", false),
        ("write", "reader", "blocked", false),
        ("write", "reader", "second", true),
        ("unscoped", "reader", "second", false),
    ] {
        let res = request(path, role, user).await;
        assert_eq!(res.status, 200);
        let body = res.json();
        let mut tags: Vec<String> = serde_json::from_value(body["change"]["tags"].clone()).unwrap();
        tags.sort();
        assert_eq!(tags, ["AuthTag/Item/1", "AuthTag/Null"]);
        if allowed {
            let reads = body["refreshed"].as_array().unwrap();
            assert_eq!(reads.len(), 2);
            for index in [1, 2] {
                assert!(reads.contains(&json!({"index":index,"data":format!("demo={user}")})));
            }
        } else {
            assert!(body.get("refreshed").is_none());
        }
    }
    shutdown.begin_shutdown();
    assert_eq!(request("write", "reader", "late").await.status, 503);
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
                    "ETag",
                    "Age",
                    "Last-Event-ID",
                    "X-Rspc-Trace-Id",
                    "X-Accel-Buffering",
                    "Set-Cookie",
                ] {
                    assert_eq!(reply.append(name, "bad"), Err(Reserved), "{name}");
                }
                for name in [
                    "Cache-Control",
                    "CDN-Cache-Control",
                    "Cloudflare-CDN-Cache-Control",
                    "Surrogate-Control",
                    "Expires",
                    "X-Accel-Expires",
                    "Edge-Control",
                ] {
                    assert_eq!(
                        reply
                            .on_middleware_error(401)
                            .set(name, "public, s-maxage=60"),
                        Err(Reserved),
                        "rejection {name}"
                    );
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
    async fn res_01_http_status_applies_to_middleware_errors_only() {
        #[derive(Debug, Serialize, Type)]
        struct Forbidden;
        impl Error for Forbidden {
            fn into_procedure_error(self) -> ProcedureError {
                ResolverError::from_value(self).into()
            }
            fn http_status(&self) -> u16 {
                403
            }
        }
        let reject = Layer::<(), (), (), Forbidden>::map(|(), ()| async { Err(Forbidden) });
        let (procedures, _) = Router::new()
            .query("domain", |()| async { Err::<(), _>(Forbidden) })
            .procedure(
                "middleware",
                rspc::query(|()| async { Ok::<_, String>(()) }).with(reject),
            )
            .build()
            .unwrap();
        let addr = serve(Endpoint::new(procedures, |()| ()).mount("/rpc")).await;
        for (path, status, kind) in [
            ("domain", 422, "error"),
            ("middleware", 403, "middleware_error"),
        ] {
            let res = request(addr, &format!("GET /rpc/{path}")).await;
            assert_eq!(res.status, status, "{path}");
            assert_eq!(res.json(), json!({"type":kind,"error":null}), "{path}");
        }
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
        #[derive(rspc::Tag)]
        enum MetaTag {
            Summary,
        }
        async fn update(ctx: Context, switch: bool) -> Result<(), String> {
            ctx.reply.set("x-primary", "yes").unwrap();
            ctx.retained.set(ctx.reply.clone()).unwrap();
            if switch {
                ctx.reply.append_cookie("ws=b; Path=/").unwrap();
            }
            Ok(())
        }
        let (procedures, _) = Router::new()
            .single_flight(true)
            .procedure("summary", rspc::query(summary).reads([MetaTag::Summary]))
            .procedure("update", rspc::mutation(update).writes([MetaTag::Summary]))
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
            let body = res.json();
            assert_eq!(body["change"], json!({"tags":["MetaTag/Summary"]}));
            if switch {
                assert_eq!(values(&res, "set-cookie"), ["ws=b; Path=/"]);
                assert!(body.get("refreshed").is_none());
                assert_eq!(reads.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(res.header("set-cookie"), None);
                let items = body["refreshed"].as_array().unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0]["index"], 0);
                assert_eq!(items[0]["data"], "ws=a");
                assert_eq!(reads.load(Ordering::SeqCst), 2);
            }
        }
    }

    #[tokio::test]
    async fn res_04_http_cacheable_get_emits_weak_etag_and_304_and_omits_trace_id() {
        #[derive(rspc::Tag)]
        enum CatalogTag {
            A,
            B,
        }

        let tag_toggle = Arc::new(AtomicBool::new(false));
        let tag_toggle_q = Arc::clone(&tag_toggle);

        let (procedures, _) = Router::new()
            .query("plain", |_: ResponseMeta| async move {
                Ok::<_, String>("plain")
            })
            .query("cached", |reply: ResponseMeta| async move {
                reply
                    .set("Cache-Control", "public, max-age=0, s-maxage=60")
                    .unwrap();
                reply.append("Vary", "Accept-Language").unwrap();
                reply.set("Surrogate-Key", "products").unwrap();
                Ok::<_, String>(vec![1u32, 2, 3])
            })
            .procedure(
                "fresh_cached",
                rspc::query(move |reply: ResponseMeta, deps: rspc::Deps| {
                    let toggle = Arc::clone(&tag_toggle_q);
                    async move {
                        reply
                            .set("Cache-Control", "public, max-age=0, s-maxage=60")
                            .unwrap();
                        if toggle.load(Ordering::SeqCst) {
                            deps.read(CatalogTag::B);
                        } else {
                            deps.read(CatalogTag::A);
                        }
                        Ok::<_, String>("same-data")
                    }
                })
                .unversioned(),
            )
            .build()
            .unwrap();

        let addr = serve(
            Endpoint::new(procedures, |()| ResponseMeta::default())
                .response_meta(|ctx, reply| *ctx = reply)
                .expose_trace_id_header(true)
                .mount("/rpc"),
        )
        .await;

        // Default no-store query has no ETag and keeps X-Rspc-Trace-Id.
        let plain = request(addr, "GET /rpc/plain").await;
        assert_eq!(plain.status, 200);
        assert_eq!(plain.header("cache-control"), Some("no-store"));
        assert_eq!(plain.header("etag"), None);
        assert!(plain.header("x-rspc-trace-id").is_some());

        // Cacheable GET emits weak full-body ETag, preserves headers, and omits X-Rspc-Trace-Id.
        let res = request(addr, "GET /rpc/cached").await;
        assert_eq!(res.status, 200);
        assert_eq!(
            res.header("cache-control"),
            Some("public, max-age=0, s-maxage=60")
        );
        assert_eq!(res.header("vary"), Some("Accept-Language"));
        assert_eq!(res.header("surrogate-key"), Some("products"));
        assert_eq!(res.header("x-rspc-trace-id"), None);
        let etag = res.header("etag").expect("weak ETag expected").to_owned();
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'));
        let strong = etag.strip_prefix("W/").unwrap();

        // Matching If-None-Match (weak, strong, list, wildcard) returns bodyless 304.
        for inm in [
            etag.clone(),
            strong.to_owned(),
            format!(r#""other", {etag}"#),
            "*".to_owned(),
        ] {
            let r304 = send_raw(
                addr,
                &format!(
                    "GET /rpc/cached HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {inm}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert_eq!(r304.status, 304, "If-None-Match: {inm}");
            assert!(r304.body.is_empty());
            assert_eq!(r304.header("content-type"), None);
            assert_eq!(r304.header("content-length"), None);
            assert_eq!(r304.header("etag"), Some(etag.as_str()));
            assert_eq!(
                r304.header("cache-control"),
                Some("public, max-age=0, s-maxage=60")
            );
            assert_eq!(r304.header("vary"), Some("Accept-Language"));
            assert_eq!(r304.header("surrogate-key"), Some("products"));
            assert_eq!(r304.header("x-rspc-trace-id"), None);
        }

        // Mismatched If-None-Match returns 200 OK with full body.
        let miss = send_raw(
            addr,
            "GET /rpc/cached HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: \"nope\"\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(miss.status, 200);
        assert_eq!(miss.header("etag"), Some(etag.as_str()));
        assert_eq!(miss.json()["data"], json!([1, 2, 3]));

        // Full-body ETag covers `fresh` metadata even when `data` is unchanged.
        let f1 = request(addr, "GET /rpc/fresh_cached").await;
        assert_eq!(f1.status, 200);
        let f1_etag = f1.header("etag").unwrap().to_owned();
        tag_toggle.store(true, Ordering::SeqCst);
        let f2 = send_raw(
            addr,
            &format!(
                "GET /rpc/fresh_cached HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {f1_etag}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(f2.status, 200);
        assert_ne!(f2.header("etag").unwrap(), f1_etag);
        assert_eq!(f2.json()["fresh"]["tags"], json!(["CatalogTag/B"]));
    }

    #[tokio::test]
    async fn res_04_http_cache_invariants_strip_ineligible_calls_and_preserve_vary() {
        #[derive(Clone)]
        struct Locale(#[allow(dead_code)] String);
        impl CallContext for Locale {
            const KEY: &'static str = "locale";
            const SENSITIVE: bool = false;
            fn parse(value: &str) -> Result<Self, &'static str> {
                Ok(Self(value.to_owned()))
            }
        }
        #[derive(rspc::Tag)]
        enum ItemTag {
            All,
        }

        let (procedures, _) = Router::new()
            .query("all_directives", |reply: ResponseMeta| async move {
                reply
                    .set("Cache-Control", "public, max-age=0, s-maxage=60")
                    .unwrap();
                reply.set("CDN-Cache-Control", "max-age=60").unwrap();
                reply
                    .set("Cloudflare-CDN-Cache-Control", "max-age=60")
                    .unwrap();
                reply.set("Surrogate-Control", "max-age=60").unwrap();
                reply
                    .set("Expires", "Wed, 21 Oct 2026 07:28:00 GMT")
                    .unwrap();
                reply.set("X-Accel-Expires", "60").unwrap();
                reply.set("Edge-Control", "max-age=60").unwrap();
                reply.append("Vary", "Accept-Language").unwrap();
                Ok::<_, String>("ok")
            })
            .mutation("write_directives", |reply: ResponseMeta| async move {
                reply.set("Cache-Control", "public, s-maxage=60").unwrap();
                reply
                    .set("Cloudflare-CDN-Cache-Control", "max-age=60")
                    .unwrap();
                Ok::<_, String>("written")
            })
            .procedure(
                "etag_query",
                rspc::query(|reply: ResponseMeta, deps: rspc::Deps| async move {
                    reply.set("Cache-Control", "public, s-maxage=60").unwrap();
                    reply
                        .set("Cloudflare-CDN-Cache-Control", "max-age=60")
                        .unwrap();
                    deps.read(ItemTag::All);
                    Ok::<_, String>("v1")
                })
                .unversioned(),
            )
            .query("with_cookie", |reply: ResponseMeta| async move {
                reply.set("Cache-Control", "public, s-maxage=60").unwrap();
                reply.set("CDN-Cache-Control", "max-age=60").unwrap();
                reply.append_cookie("sid=abc; HttpOnly").unwrap();
                Ok::<_, String>("authed")
            })
            .query("cdn_only", |reply: ResponseMeta| async move {
                reply
                    .set("Cloudflare-CDN-Cache-Control", "max-age=60")
                    .unwrap();
                reply.set("Cache-Tag", "catalog").unwrap();
                Ok::<_, String>("edge")
            })
            .procedure(
                "ctx_default",
                rspc::query(|reply: ResponseMeta| async move {
                    reply.append("Vary", "Accept-Language").unwrap();
                    Ok::<_, String>("ctx-default")
                })
                .with(Layer::map(|ctx: ResponseMeta, _l: Locale| {
                    std::future::ready(Ok::<_, String>(ctx))
                })),
            )
            .procedure(
                "ctx_cached",
                rspc::query(|reply: ResponseMeta, star: bool| async move {
                    reply
                        .set("Cache-Control", "public, max-age=0, s-maxage=60")
                        .unwrap();
                    if star {
                        reply.set("Vary", "*").unwrap();
                    } else {
                        reply.set("Vary", "Accept-Language").unwrap();
                    }
                    Ok::<_, String>("ctx-cached")
                })
                .with(Layer::map(|ctx: ResponseMeta, _l: Locale| {
                    std::future::ready(Ok::<_, String>(ctx))
                })),
            )
            .query("domain_err", |reply: ResponseMeta| async move {
                reply.set("Cache-Control", "public, s-maxage=60").unwrap();
                reply.set("CDN-Cache-Control", "max-age=60").unwrap();
                Err::<String, _>("nope".to_owned())
            })
            .subscription("stream", |reply: ResponseMeta| async move {
                reply.set("Cache-Control", "public, s-maxage=60").unwrap();
                reply.set("CDN-Cache-Control", "max-age=60").unwrap();
                reply.append("Vary", "Accept-Language").unwrap();
                Ok::<_, String>(stream::iter([Ok("hi".to_owned())]))
            })
            .build()
            .unwrap();

        let routes = HttpContext::new().bind(procedures).unwrap();
        let addr = serve(
            Endpoint::new(routes, |()| ResponseMeta::default())
                .response_meta(|ctx, reply| *ctx = reply)
                .expose_trace_id_header(true)
                .mount("/rpc"),
        )
        .await;

        // 1. POST query strips all cache directives, keeps no-store, merges Vary, keeps trace ID.
        let post_q = post_json(addr, "/rpc/all_directives", "null").await;
        assert_eq!(post_q.status, 200);
        assert_eq!(post_q.header("cache-control"), Some("no-store"));
        for stripped in [
            "cdn-cache-control",
            "cloudflare-cdn-cache-control",
            "surrogate-control",
            "expires",
            "x-accel-expires",
            "edge-control",
            "etag",
        ] {
            assert_eq!(post_q.header(stripped), None, "POST query {stripped}");
        }
        assert_eq!(post_q.header("vary"), Some("Accept-Language"));
        assert!(post_q.header("x-rspc-trace-id").is_some());

        // 2. POST mutation strips all cache directives.
        let post_m = post_json(addr, "/rpc/write_directives", "null").await;
        assert_eq!(post_m.status, 200);
        assert_eq!(post_m.header("cache-control"), Some("no-store"));
        assert_eq!(post_m.header("cloudflare-cdn-cache-control"), None);
        assert_eq!(post_m.header("etag"), None);

        // 3. X-Rspc-Etag unchanged forces private, no-store, strips CDN directives, omits ETag,
        //    and does not turn into 304 even when If-None-Match: * is also present.
        let first = request(addr, "GET /rpc/etag_query").await;
        assert_eq!(first.status, 200);
        assert_eq!(first.header("cache-control"), Some("public, s-maxage=60"));
        assert_eq!(
            first.header("cloudflare-cdn-cache-control"),
            Some("max-age=60")
        );
        assert!(first.header("etag").is_some());
        let rpc_etag = first.json()["fresh"]["etag"].as_str().unwrap().to_owned();
        let unchanged = send_raw(
            addr,
            &format!(
                "GET /rpc/etag_query HTTP/1.1\r\nHost: localhost\r\nX-Rspc-Etag: {rpc_etag}\r\nIf-None-Match: *\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(unchanged.status, 200);
        assert_eq!(unchanged.json()["unchanged"], json!(true));
        assert_eq!(unchanged.header("cache-control"), Some("private, no-store"));
        assert_eq!(unchanged.header("cloudflare-cdn-cache-control"), None);
        assert_eq!(unchanged.header("etag"), None);
        assert!(unchanged.header("x-rspc-trace-id").is_some());

        // 4. Set-Cookie strips cache directives, forces private, no-store, omits ETag, keeps trace ID.
        let cookie_res = request(addr, "GET /rpc/with_cookie").await;
        assert_eq!(cookie_res.status, 200);
        assert_eq!(values(&cookie_res, "set-cookie"), ["sid=abc; HttpOnly"]);
        assert_eq!(
            cookie_res.header("cache-control"),
            Some("private, no-store")
        );
        assert_eq!(cookie_res.header("cdn-cache-control"), None);
        assert_eq!(cookie_res.header("etag"), None);
        assert!(cookie_res.header("x-rspc-trace-id").is_some());

        // 5. RFC 9213 CDN-only header keeps Cache-Control: no-store while enabling ETag/304
        //    and omitting X-Rspc-Trace-Id.
        let cdn_res = request(addr, "GET /rpc/cdn_only").await;
        assert_eq!(cdn_res.status, 200);
        assert_eq!(cdn_res.header("cache-control"), Some("no-store"));
        assert_eq!(
            cdn_res.header("cloudflare-cdn-cache-control"),
            Some("max-age=60")
        );
        assert_eq!(cdn_res.header("cache-tag"), Some("catalog"));
        assert_eq!(cdn_res.header("x-rspc-trace-id"), None);
        let cdn_etag = cdn_res.header("etag").unwrap().to_owned();
        let cdn_304 = send_raw(
            addr,
            &format!(
                "GET /rpc/cdn_only HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {cdn_etag}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(cdn_304.status, 304);
        assert_eq!(cdn_304.header("cache-control"), Some("no-store"));
        assert_eq!(
            cdn_304.header("cloudflare-cdn-cache-control"),
            Some("max-age=60")
        );
        assert_eq!(cdn_304.header("x-rspc-trace-id"), None);

        // 6. CallContext defaults to private, no-store and merges Vary; explicit Cache-Control
        //    survives with merged Vary (including on 304) and canonicalizes `*`.
        let ctx_def = send_raw(
            addr,
            "GET /rpc/ctx_default HTTP/1.1\r\nHost: localhost\r\nx-rspc-ctx-locale: en\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(ctx_def.status, 200);
        assert_eq!(ctx_def.header("cache-control"), Some("private, no-store"));
        assert_eq!(
            ctx_def.header("vary"),
            Some("Accept-Language, x-rspc-ctx-locale")
        );
        assert_eq!(ctx_def.header("etag"), None);

        let ctx_ok = send_raw(
            addr,
            "GET /rpc/ctx_cached?input=false HTTP/1.1\r\nHost: localhost\r\nx-rspc-ctx-locale: en\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(ctx_ok.status, 200);
        assert_eq!(
            ctx_ok.header("cache-control"),
            Some("public, max-age=0, s-maxage=60")
        );
        assert_eq!(
            ctx_ok.header("vary"),
            Some("Accept-Language, x-rspc-ctx-locale")
        );
        assert_eq!(ctx_ok.header("x-rspc-trace-id"), None);
        let ctx_etag = ctx_ok.header("etag").unwrap().to_owned();
        let ctx_304 = send_raw(
            addr,
            &format!(
                "GET /rpc/ctx_cached?input=false HTTP/1.1\r\nHost: localhost\r\nx-rspc-ctx-locale: en\r\nIf-None-Match: {ctx_etag}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(ctx_304.status, 304);
        assert_eq!(
            ctx_304.header("vary"),
            Some("Accept-Language, x-rspc-ctx-locale")
        );

        let ctx_star = send_raw(
            addr,
            "GET /rpc/ctx_cached?input=true HTTP/1.1\r\nHost: localhost\r\nx-rspc-ctx-locale: en\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(ctx_star.status, 200);
        assert_eq!(ctx_star.header("vary"), Some("*"));

        // 7. Domain error discards staged cache directives.
        let err_res = request(addr, "GET /rpc/domain_err").await;
        assert_eq!(err_res.status, 422);
        assert_eq!(err_res.header("cache-control"), Some("no-store"));
        assert_eq!(err_res.header("cdn-cache-control"), None);
        assert_eq!(err_res.header("etag"), None);

        // 8. SSE subscription strips cache directives, keeps no-cache, no-transform and trace ID.
        let sse_res = request(addr, "GET /rpc/stream").await;
        assert_eq!(sse_res.status, 200);
        assert_eq!(sse_res.header("content-type"), Some("text/event-stream"));
        assert_eq!(
            sse_res.header("cache-control"),
            Some("no-cache, no-transform")
        );
        assert_eq!(sse_res.header("cdn-cache-control"), None);
        assert_eq!(sse_res.header("vary"), Some("Accept-Language"));
        assert!(sse_res.header("x-rspc-trace-id").is_some());
    }

    #[tokio::test]
    async fn res_04_scoped_freshness_override_and_observer_304_status() {
        use rspc_procedure::{CallEvent, CallObserver, CallOutcome};
        use std::sync::Mutex;

        struct RecordingObserver(Mutex<Vec<(Option<u16>, CallOutcome)>>);
        impl CallObserver for RecordingObserver {
            fn on_call(&self, event: CallEvent) {
                self.0
                    .lock()
                    .unwrap()
                    .push((event.http_status, event.outcome));
            }
        }

        #[derive(rspc::Tag)]
        enum ScopedTag {
            Feed,
        }

        let (procedures, _) = Router::new()
            .freshness(rspc::freshness::Freshness::stateless())
            .freshness_scope(|_: &ResponseMeta| {
                rspc::freshness::FreshnessScope::new("tenant:public").ok()
            })
            .procedure(
                "scoped_default",
                rspc::query(|_: ResponseMeta, deps: rspc::Deps| async move {
                    deps.read(ScopedTag::Feed);
                    Ok::<_, String>("a")
                }),
            )
            .procedure(
                "scoped_cached",
                rspc::query(|reply: ResponseMeta, deps: rspc::Deps| async move {
                    deps.read(ScopedTag::Feed);
                    reply
                        .set("Cache-Control", "public, max-age=0, s-maxage=60")
                        .unwrap();
                    Ok::<_, String>("b")
                }),
            )
            .build()
            .unwrap();

        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let addr = serve(
            Endpoint::new(procedures, |()| ResponseMeta::default())
                .response_meta(|ctx, reply| *ctx = reply)
                .observer(observer.clone())
                .mount("/rpc"),
        )
        .await;

        // Scoped query defaults to private, no-store without ETag.
        let def = request(addr, "GET /rpc/scoped_default").await;
        assert_eq!(def.status, 200);
        assert_eq!(def.header("cache-control"), Some("private, no-store"));
        assert_eq!(def.header("etag"), None);

        // Explicit Cache-Control overrides scoped default and records 304 on observer.
        let ok = request(addr, "GET /rpc/scoped_cached").await;
        assert_eq!(ok.status, 200);
        assert_eq!(
            ok.header("cache-control"),
            Some("public, max-age=0, s-maxage=60")
        );
        let etag = ok.header("etag").expect("weak ETag").to_owned();
        let r304 = send_raw(
            addr,
            &format!(
                "GET /rpc/scoped_cached HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(r304.status, 304);

        let recorded = observer.0.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (Some(200), CallOutcome::Ok),
                (Some(200), CallOutcome::Ok),
                (Some(304), CallOutcome::Ok),
            ]
        );
    }
}

#[path = "protocol/auth_scope.rs"]
mod auth_scope;
