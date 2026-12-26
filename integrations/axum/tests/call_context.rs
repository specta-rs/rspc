//! `CallContext` over a mounted endpoint: status codes, `Bearer` framing, cache headers, check
//! order and observed outcomes (`PROTOCOL.md` CTX-03..CTX-05, ORD-01).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
};

use axum::{
    Router as AxumRouter,
    body::Body,
    http::{Method, Request, Response, StatusCode, header},
};
use futures_util::stream;
use http_body_util::BodyExt;
use rspc::{
    CallContext, CallEvent, CallObserver, CallOutcome, LastEventId, Procedure, Router, Tracked,
    middleware::Layer,
};
use rspc_axum::{Endpoint, HttpContext};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Accepts anything, so only the transport can reject a doubled `Bearer` prefix.
struct Session(String);
impl CallContext for Session {
    const KEY: &'static str = "session";
    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

struct PartnerKey;
impl CallContext for PartnerKey {
    const KEY: &'static str = "partnerKey";
    fn parse(raw: &str) -> Result<Self, &'static str> {
        (raw == "key").then_some(Self).ok_or("unknown partner key")
    }
}

/// Sensitive, but not a credential: sent as an ordinary header.
struct Coupon;
impl CallContext for Coupon {
    const KEY: &'static str = "coupon";
    fn parse(raw: &str) -> Result<Self, &'static str> {
        (raw == "SAVE").then_some(Self).ok_or("malformed coupon")
    }
}

#[derive(Default)]
struct Outcomes(Mutex<Vec<CallOutcome>>);
impl CallObserver for Outcomes {
    fn on_call(&self, event: CallEvent) {
        self.0.lock().unwrap().push(event.outcome);
    }
}

fn takes<C: CallContext>() -> Layer<(), (), C, Infallible> {
    Layer::map(|(), _: C| async { Ok(()) })
}

fn app() -> (AxumRouter, Arc<Outcomes>) {
    let (procedures, _) = Router::<()>::new()
        .procedure(
            "session",
            Procedure::builder::<String>()
                .with(Layer::map(|(), session: Session| async move {
                    Ok::<_, Infallible>(session.0)
                }))
                .query(|session, _: ()| async move { Ok(session) }),
        )
        .procedure(
            "partner",
            Procedure::builder::<String>()
                .with(takes::<PartnerKey>())
                .query(|(), _: ()| async { Ok("ok") }),
        )
        .procedure(
            "coupon",
            Procedure::builder::<String>()
                .with(takes::<Coupon>())
                .query(|(), _: ()| async { Ok("ok") }),
        )
        .procedure(
            "live",
            Procedure::builder::<String>()
                .with(takes::<Session>())
                .subscription(|(), _: ()| async { Ok(stream::iter([Ok(1)])) }),
        )
        .procedure(
            "feed",
            Procedure::builder::<String>()
                .with(takes::<Session>())
                .subscription_with_last_event_id(|(), _: (), _: LastEventId| async {
                    Ok(stream::iter([Ok(Tracked::new("1", 1))]))
                }),
        )
        .query("mimic", |_: ()| async {
            Err::<(), _>(json!({ "code": "BadContext" }).to_string())
        })
        .build()
        .unwrap();
    let outcomes = Arc::new(Outcomes::default());
    let routes = HttpContext::new()
        .bearer::<Session>()
        .api_key::<PartnerKey>("x-api-key")
        .header::<Coupon>("x-coupon")
        .bind(procedures)
        .unwrap();
    let app = Endpoint::new(routes, |()| ())
        .observer(outcomes.clone())
        .mount("/rspc");
    (app, outcomes)
}

async fn send(
    app: &AxumRouter,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
) -> Response<Body> {
    let post = method == Method::POST;
    let mut req = Request::builder()
        .method(method)
        .uri(format!("/rspc/{path}"));
    if post {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let body = if post {
        Body::from(r#"{"input":null}"#)
    } else {
        Body::empty()
    };
    app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
}

async fn json(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn scheme_not_sensitivity_selects_401_and_bearer_is_framed_exactly_once() {
    let (app, _) = app();
    let get = |path, headers| {
        let app = app.clone();
        async move { json(send(&app, Method::GET, path, headers).await).await }
    };

    let (status, body) = get("session", &[("authorization", "bearer tok")]).await;
    assert_eq!((status, &body["data"]), (StatusCode::OK, &json!("tok")));

    for (path, header, bad, key) in [
        ("session", "authorization", "Basic abc", "session"),
        ("session", "authorization", "tok", "session"),
        ("session", "authorization", "Bearer", "session"),
        ("session", "authorization", "Bearer  tok", "session"),
        ("session", "authorization", "Bearer Bearer tok", "session"),
        ("session", "authorization", "Bearer bearer tok", "session"),
        ("partner", "x-api-key", "nope", "partnerKey"),
        ("coupon", "x-coupon", "nope", "coupon"),
    ] {
        // Coupon is SENSITIVE like the others, yet only auth schemes answer 401.
        let expected = if path == "coupon" {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        };
        for (headers, reason) in [(vec![(header, bad)], "invalid"), (Vec::new(), "missing")] {
            let (status, body) = json(send(&app, Method::GET, path, &headers).await).await;
            assert_eq!(status, expected, "{path} {headers:?}");
            assert_eq!(body["code"], "BadContext", "{path} {headers:?}");
            assert_eq!(body["reason"], reason, "{path} {headers:?}");
            assert_eq!(body["key"], key, "{path} {headers:?}");
        }
    }
}

#[tokio::test]
async fn contextual_sse_is_private_and_varies_on_get_only() {
    let (app, _) = app();
    let auth = [("authorization", "Bearer tok")];
    for (path, vary) in [
        ("live", "authorization"),
        ("feed", "authorization, Last-Event-ID"),
    ] {
        for method in [Method::GET, Method::POST] {
            let response = send(&app, method.clone(), path, &auth).await;
            assert_eq!(response.status(), StatusCode::OK);
            let headers = response.headers();
            assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
            assert_eq!(
                headers[header::CACHE_CONTROL],
                "private, no-store, no-transform"
            );
            assert_eq!(
                headers.get(header::VARY).map(|v| v.to_str().unwrap()),
                (method == Method::GET).then_some(vary),
                "{method} {path}"
            );
        }
    }

    // A rejected setup is JSON, but no more cacheable than the stream.
    let rejected = send(&app, Method::GET, "live", &[]).await;
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        rejected.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    assert_eq!(rejected.headers()[header::VARY], "authorization");
}

#[tokio::test]
async fn resume_position_is_checked_before_context() {
    let (app, _) = app();
    // `live` is not resumable and the token is missing: ORD-01 step 5a answers first.
    let response = send(&app, Method::GET, "live", &[("last-event-id", "1")]).await;
    let (status, body) = json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "BadInput");
}

#[tokio::test]
async fn observers_tell_bad_context_from_domain_errors_that_look_like_it() {
    let (app, outcomes) = app();
    for path in ["session", "coupon", "mimic"] {
        send(&app, Method::GET, path, &[])
            .await
            .into_body()
            .collect()
            .await
            .unwrap();
    }
    assert_eq!(
        *outcomes.0.lock().unwrap(),
        [
            CallOutcome::BadContext,
            CallOutcome::BadContext,
            CallOutcome::DomainError
        ]
    );
}
