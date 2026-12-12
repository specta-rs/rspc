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
use rspc_axum::Endpoint;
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
            "stream.empty",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Ok(rspc::Stream(stream::empty::<Result<u32, AppError>>()))
            }),
        )
        .procedure(
            "stream.two",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Ok(rspc::Stream(stream::iter(vec![
                    Ok::<_, AppError>(1u32),
                    Ok(2u32),
                ])))
            }),
        )
        .procedure(
            "query.droppanic.err",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Ok(rspc::Stream(PanicDropStream::new([Err::<u32, _>(
                    AppError::Boom {
                        reason: "drop-err".into(),
                    },
                )])))
            }),
        )
        .procedure(
            "query.droppanic.two",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Ok(rspc::Stream(PanicDropStream::new([
                    Ok::<u32, AppError>(1),
                    Ok(2),
                ])))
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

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
    let res = send_raw(
        srv.addr,
        "GET /rspc/space%20key HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "spaced" }));

    // HTTP-01: case-sensitive
    let res = send_raw(
        srv.addr,
        "GET /rspc/Users.get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let res = send_raw(
        srv.addr,
        "GET /rspc/users.create HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 405);
    assert_eq!(res.header("allow"), Some("POST"));
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "MethodNotAllowed", "message": "method not allowed" })
    );

    // HTTP-04: PUT/OPTIONS on query -> 405 Allow: GET, POST
    for method in ["PUT", "DELETE", "PATCH", "OPTIONS"] {
        let req = format!(
            "{method} /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        let res = send_raw(srv.addr, &req).await;
        assert_eq!(res.status, 405, "method {method}");
        assert_eq!(res.header("allow"), Some("GET, POST"));
        assert_eq!(res.json()["code"], "MethodNotAllowed");
    }

    // HTTP-05: HEAD on existing procedure -> 405, Allow header, empty body, procedure NOT called!
    let res = send_raw(
        srv.addr,
        "HEAD /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 405);
    assert_eq!(res.header("allow"), Some("GET, POST"));
    assert!(res.body.is_empty());
    assert_eq!(srv.app_calls.load(Ordering::SeqCst), 0);

    // HTTP-05: HEAD on missing procedure -> 404, empty body
    let res = send_raw(
        srv.addr,
        "HEAD /rspc/missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let res = send_raw(
        srv.addr,
        "GET /rspc/users.get?foo=bar&input= HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": null }));

    // IN-02: duplicate input param -> 400 BadInput
    let res = send_raw(
        srv.addr,
        "GET /rspc/users.get?input=null&input=null HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "BadInput");

    // IN-02: valid percent-encoded JSON on GET
    let res = send_raw(
        srv.addr,
        "GET /rspc/users.get?input=%7B%22msg%22%3A%22hi%22%7D HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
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

    // IN-03 / IN-04: POST with uppercase Content-Type + charset and empty body = null
    let res = send_raw(
        srv.addr,
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: APPLICATION/JSON; charset=utf-8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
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
        let req = format!(
            "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_body}",
            bad_body.len()
        );
        let res = send_raw(srv.addr, &req).await;
        assert_eq!(res.status, 400, "body: {bad_body:?}");
        assert_eq!(res.json()["code"], "BadInput");
    }

    // IN-07: typed deserialization mismatch on subscription is 400 application/json PRE-STREAM!
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.ticks?input=%22not-a-u32%22 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let req = format!(
        "POST /rspc/users.create HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let res = send_raw(srv.addr, &req).await;
    assert_eq!(res.status, 422);
    assert_eq!(res.header("cache-control"), Some("no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "NameEmpty" } })
    );

    // RES-03: an immediate domain error for a query uses the RES-01/422 JSON envelope.
    let res = send_raw(
        srv.addr,
        "GET /rspc/immediate.domain HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 422);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("cache-control"), Some("no-store"));
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "Boom", "detail": { "reason": "immediate" } } })
    );

    // RES-03: the same applies to a subscription before its SSE stream starts.
    let res = send_raw(
        srv.addr,
        "GET /rspc/immediate.sub.domain HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let res = send_raw(
        srv.addr,
        "GET /rspc/panic.async HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));

    // ENV-06: serialization error -> 500 Internal, secret NOT leaked
    let res = send_raw(
        srv.addr,
        "GET /rspc/ser.fail HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(&res.body).contains("secret"));

    // RES-02: query yielding 0 items or 2 items -> 500 Internal
    for path in ["stream.empty", "stream.two"] {
        let req =
            format!("GET /rspc/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let res = send_raw(srv.addr, &req).await;
        assert_eq!(res.status, 500, "path {path}");
        assert_eq!(res.json()["code"], "Internal");
    }
}

#[tokio::test]
async fn sse_01_to_09_subscription_frames_headers_keepalive_and_terminal_errors() {
    let srv = spawn_test_server(1024, Duration::from_millis(80)).await;

    // SSE-01..04, SSE-07: clean subscription over GET and POST
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.ticks?input=2 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.error HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"ok\",\"data\":1}\n\ndata: {\"type\":\"error\",\"error\":{\"code\":\"Boom\",\"detail\":{\"reason\":\"midstream\"}}}\n\n"
    );

    // SSE-06: mid-stream panic is terminal Internal failure (no secret leaked, no done!)
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.panic HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    let body_str = std::str::from_utf8(&res.body).unwrap();
    assert!(!body_str.contains("TOP_SECRET"));
    assert_eq!(
        body_str,
        "data: {\"type\":\"ok\",\"data\":10}\n\ndata: {\"type\":\"failure\",\"code\":\"Internal\",\"message\":\"internal server error\"}\n\n"
    );

    // SSE-06: serialization failure in stream -> terminal Internal failure
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.serfail HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
            b"POST /rspc/mutation.slow HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnull",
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
        let req =
            format!("GET /rspc/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let res = send_raw(srv.addr, &req).await;
        assert_eq!(res.status, 500, "path {path}");
        assert_eq!(
            res.json(),
            json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
        );
        assert!(!String::from_utf8_lossy(&res.body).contains("TOP_SECRET"));
    }

    // B1: Serialize panic in SSE item or error -> terminal Internal failure, no done, no leak
    for path in ["sub.serpanic", "sub.errpanic"] {
        let req =
            format!("GET /rspc/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let res = send_raw(srv.addr, &req).await;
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
    let req = format!(
        "POST /rspc/users.create HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{dup}",
        dup.len()
    );
    let res = send_raw(srv.addr, &req).await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["code"], "BadInput");

    // I4: invalid UTF-8 percent-encoding in GET input -> 400 BadInput (not U+FFFD replacement)
    for query in ["input=%22%FF%22", "input=%22%GG%22", "input=%2"] {
        let req = format!(
            "GET /rspc/users.get?{query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        let res = send_raw(srv.addr, &req).await;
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
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.ticks?input=%22not-a-u32%22 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
        "POST /rspc/sub.ticks HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json ; charset=utf-8\r\nContent-Length: 1\r\nConnection: close\r\n\r\n2",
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
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnull",
    )
    .await;
    assert_eq!(res.status, 415);
    assert_eq!(res.json()["code"], "UnsupportedMediaType");

    // Body limit boundary: exactly 32 bytes passes, 33 bytes fails with 413
    let exact_32 = format!(r#"{{"msg":"{}"}}"#, "a".repeat(22));
    assert_eq!(exact_32.len(), 32);
    let req_32 = format!(
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{exact_32}"
    );
    let res = send_raw(srv.addr, &req_32).await;
    assert_eq!(res.status, 200);

    let exact_33 = format!(r#"{{"msg":"{}"}}"#, "a".repeat(23));
    assert_eq!(exact_33.len(), 33);
    let req_33 = format!(
        "POST /rspc/users.get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 33\r\nConnection: close\r\n\r\n{exact_33}"
    );
    let res = send_raw(srv.addr, &req_33).await;
    assert_eq!(res.status, 413);
    assert_eq!(res.json()["code"], "PayloadTooLarge");

    // SSE domain error before first item: 200 SSE with error frame and no done
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.errfirst HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let root_app = rspc_axum::endpoint("/", root_procs, || {});
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, root_app).await.unwrap();
    });

    let res = send_raw(
        root_addr,
        "GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({ "type": "ok", "data": "pong" }));

    for bad in ["/", "//ping", "/ping/extra"] {
        let req = format!("GET {bad} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let res = send_raw(root_addr, &req).await;
        assert_eq!(res.status, 404, "root path {bad}");
        assert_eq!(res.json()["code"], "NotFound");
    }
}

#[tokio::test]
async fn ord_03_panicking_drop_does_not_close_connection_or_lose_terminal_frame() {
    let srv = spawn_test_server(1024, Duration::from_secs(15)).await;

    // RES-02 / ORD-03: a domain error decided while the procedure stream holds a value whose
    // `Drop` panics must still send the 422 error envelope.
    let res = send_raw(
        srv.addr,
        "GET /rspc/query.droppanic.err HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 422);
    assert_eq!(
        res.json(),
        json!({ "type": "error", "error": { "code": "Boom", "detail": { "reason": "drop-err" } } })
    );

    // RES-02 / ORD-03: the second-item path is decided before the stream is dropped; the
    // panicking `Drop` must not eat the 500 Internal response.
    let res = send_raw(
        srv.addr,
        "GET /rspc/query.droppanic.two HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 500);
    assert_eq!(
        res.json(),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );

    // SSE-05 / ORD-03: the terminal `error` frame must be delivered in full even when dropping
    // the procedure stream panics.
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.droppanic.err HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        std::str::from_utf8(&res.body).unwrap(),
        "data: {\"type\":\"error\",\"error\":{\"code\":\"Boom\",\"detail\":{\"reason\":\"drop-sub\"}}}\n\n"
    );

    // SSE-06 / ENV-06: when the panicking `Drop` runs while the procedure layer finishes the
    // stream (EOF), that layer's own `catch_unwind` makes it a terminal `failure` frame. It must
    // still be delivered in full and must not leak the panic payload.
    let res = send_raw(
        srv.addr,
        "GET /rspc/sub.droppanic.done HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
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
    let _ = Endpoint::<(), _, _, ()>::new(procedures, || {}).keep_alive(Duration::ZERO);
}
