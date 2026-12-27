//! An rspc endpoint served without Axum, Tokio or any other server.
#![allow(clippy::unwrap_used, clippy::panic)]

use futures_executor::block_on;
use futures_util::stream;
use http::{HeaderMap, Method, Request, StatusCode, header};
use rspc::{CallContext, Router};
use rspc_http::{HostDecision, HttpContext, HttpHost};
use rspc_procedure::ProcedureKind;
use serde_json::{Value, json};

struct Org(String);
impl CallContext for Org {
    const KEY: &'static str = "org";
    const SENSITIVE: bool = false;
    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

struct Session(String);
impl CallContext for Session {
    const KEY: &'static str = "session";
    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

fn host() -> HttpHost<u32> {
    let (procedures, _) = Router::<u32>::new()
        .query("add", |base: u32, n: u32| async move {
            Ok::<_, String>(base + n)
        })
        .mutation("fail", |_: u32| async { Err::<(), _>("no".to_owned()) })
        .subscription("count", |base: u32, open: bool| async move {
            if open {
                Ok(stream::iter((0..2).map(move |n| Ok::<_, String>(base + n))))
            } else {
                Err("closed".to_owned())
            }
        })
        .merge(
            Router::<u32>::new()
                .then(|_: u32, (org, session): (Org, Session)| async move {
                    Ok::<_, String>(format!("{}:{}", org.0, session.0))
                })
                .query("whoami", |who: String| async move { Ok::<_, String>(who) }),
        )
        .build()
        .unwrap();
    let routes = HttpContext::new()
        .bearer::<Session>()
        .header::<Org>("x-org")
        .bind(procedures)
        .unwrap();
    HttpHost::new(routes, "/rpc").body_limit(64)
}

/// All a host has to write.
fn serve(host: &HttpHost<u32>, request: Request<&str>) -> (StatusCode, HeaderMap, String) {
    let (parts, bytes) = request.into_parts();
    let reply = |response: http::Response<Vec<u8>>| {
        let (parts, body) = response.into_parts();
        (
            parts.status,
            parts.headers,
            String::from_utf8(body).unwrap(),
        )
    };
    let ready = match host.route(&parts) {
        HostDecision::Respond(rejection) => return reply(rejection.response),
        HostDecision::Ready(ready) => ready,
        HostDecision::ReadBody(mut body) => {
            for chunk in bytes.as_bytes().chunks(7) {
                if let Err(rejection) = body.push(chunk) {
                    return reply(rejection.response);
                }
            }
            match body.finish(&parts.headers) {
                Ok(ready) => ready,
                Err(rejection) => return reply(rejection.response),
            }
        }
    };
    let procedure = ready.procedure;
    block_on(async {
        match host.open(ready, 40).await {
            Err(frame) => reply(host.respond(*frame, &parts.method, procedure)),
            Ok(call) if procedure.kind() != ProcedureKind::Subscription => {
                let frame = call.unary(None::<std::future::Pending<()>>).await;
                reply(host.respond(frame, &parts.method, procedure))
            }
            Ok(mut call) => {
                let mut headers = HeaderMap::new();
                host.sse_headers(&mut headers, &parts.method, procedure);
                let mut body = Vec::new();
                while let Some(frame) = call.next_frame().await {
                    body.extend(HttpHost::<u32>::sse_event(frame));
                }
                (StatusCode::OK, headers, String::from_utf8(body).unwrap())
            }
        }
    })
}

fn get(uri: &str) -> Request<&'static str> {
    Request::get(uri).body("").unwrap()
}

fn post(uri: &str, body: &'static str) -> Request<&'static str> {
    Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap()
}

#[test]
fn serves_unary_calls_and_streams() {
    let host = host();
    let envelope = |request| {
        let (status, _, body) = serve(&host, request);
        (
            status.as_u16(),
            serde_json::from_str::<Value>(&body).unwrap(),
        )
    };
    let sum = json!({"type": "ok", "data": 42});
    assert_eq!(envelope(get("/rpc/add?input=2")), (200, sum.clone()));
    assert_eq!(envelope(post("/rpc/add", r#"{"input":2}"#)), (200, sum));
    assert_eq!(
        envelope(post("/rpc/fail", r#"{"input":null}"#)),
        (422, json!({"type": "error", "error": "no"}))
    );

    let (status, headers, body) = serve(&host, get("/rpc/count?input=true"));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
    assert_eq!(
        body,
        "data: {\"type\":\"ok\",\"data\":40}\n\n\
         data: {\"type\":\"ok\",\"data\":41}\n\n\
         data: {\"type\":\"done\"}\n\n"
    );
    // A subscription that never starts has an ordinary status and body.
    assert_eq!(
        envelope(get("/rpc/count?input=false")),
        (422, json!({"type": "error", "error": "closed"}))
    );
}

#[test]
fn rejects_what_the_protocol_rejects_and_keeps_context_private() {
    let host = host();
    let status = |request| serve(&host, request).0.as_u16();
    assert_eq!(status(get("/rpc/missing")), 404);
    assert_eq!(status(get("/elsewhere/add")), 404);
    assert_eq!(status(get("/rpc/fail")), 405);
    assert_eq!(status(get("/rpc/add?input=nope")), 400);
    assert_eq!(status(post("/rpc/add", "nope")), 400);
    let long = r#"{"input":2                                                       }"#;
    assert_eq!(status(post("/rpc/add", long)), 413);

    let anonymous = Request::get("/rpc/whoami").header("x-org", "acme");
    let (code, headers, body) = serve(&host, anonymous.body("").unwrap());
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert!(body.contains(r#""key":"session""#));
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    let signed_in = Request::builder()
        .method(Method::GET)
        .uri("/rpc/whoami")
        .header("x-org", "acme")
        .header("authorization", "Bearer t0k")
        .body("")
        .unwrap();
    let (code, headers, body) = serve(&host, signed_in);
    assert_eq!(
        (code.as_u16(), &*body),
        (200, r#"{"type":"ok","data":"acme:t0k"}"#)
    );
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    let vary: Vec<_> = headers.get_all(header::VARY).iter().collect();
    let vary = format!("{vary:?}");
    assert!(vary.contains("authorization") && vary.contains("x-org"));

    // Streaming body overflow and I/O failures on contextual routes still carry CTX-05 headers.
    let (code, headers, _) = serve(&host, post("/rpc/whoami", long));
    assert_eq!(code, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");

    let (parts, _) = post("/rpc/whoami", r#"{"input":null}"#).into_parts();
    let HostDecision::ReadBody(body) = host.route(&parts) else {
        panic!("expected ReadBody");
    };
    let io_rej = body.fail_io();
    assert_eq!(io_rej.response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        io_rej.response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );

    // Context-preparation errors respect the configured response limit, matching Axum.
    let tight = host.response_limit(Some(8));
    let (parts, _) = Request::get("/rpc/whoami")
        .header("x-org", "acme")
        .body("")
        .unwrap()
        .into_parts();
    let HostDecision::Respond(rej) = tight.route(&parts) else {
        panic!("expected preparation rejection");
    };
    assert_eq!(rej.response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        rej.response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    assert!(
        rej.log_error
            .as_deref()
            .is_some_and(|msg| msg.contains("exceeded response limit"))
    );
}
