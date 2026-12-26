#![cfg(feature = "download")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::{
    body::{Body, Bytes},
    http::{Request, Response},
    routing::MethodRouter,
};
use futures_util::{StreamExt, stream};
use rspc_axum::download::{Download, Limits, route};
use serde::Serialize;
use specta::Type;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tower::ServiceExt;

#[derive(Serialize, Type)]
struct Denied;
impl rspc::Error for Denied {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }
    fn http_status(&self) -> u16 {
        403
    }
}

struct Guard(Arc<AtomicUsize>);
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

fn operation(active: Arc<AtomicUsize>, polls: Arc<AtomicUsize>) -> MethodRouter {
    route(
        Limits {
            max_bytes: 4,
            concurrency: 1.try_into().unwrap(),
            timeout: Duration::from_millis(100),
            allowed_origin: Some("https://app.test".parse().unwrap()),
        },
        move |(), headers| async move {
            if !headers.contains_key("authorization") {
                return Err(Denied);
            }
            active.fetch_add(1, SeqCst);
            Ok(Guard(active))
        },
        move |_, id: String| async move {
            let good = || Ok(Bytes::from_static(&[0xff, 0x00]));
            let error = || Err(io::Error::other("private storage details"));
            let mut download = Download {
                filename: "test file.bin".into(),
                content_type: "application/octet-stream".into(),
                content_length: None,
                stream: stream::empty().boxed(),
            };
            let chunks = match id.as_str() {
                "missing" => return Err("NotFound".to_string()),
                "largeError" => return Err("x".repeat(65536)),
                "name" => {
                    download.filename = "../foo".into();
                    vec![]
                }
                "header" => {
                    download.filename = "x\"\r\nX-Test: yes".into();
                    vec![]
                }
                "type" => {
                    download.content_type = "image/png;evil".into();
                    vec![]
                }
                "json" => {
                    download.content_type = "application/JSON".into();
                    vec![]
                }
                "declared" => {
                    download.content_length = Some(5);
                    vec![]
                }
                "zero" => {
                    download.content_length = Some(0);
                    vec![good()]
                }
                "short" => {
                    download.content_length = Some(4);
                    vec![good()]
                }
                "extra" => {
                    download.content_length = Some(4);
                    vec![good(), good(), good()]
                }
                "late" => {
                    download.content_length = Some(4);
                    vec![good(), good(), error()]
                }
                "large" => vec![good(), good(), good()],
                "error" => vec![good(), error(), good()],
                "idle" => {
                    download.stream = stream::pending().boxed();
                    return Ok(download);
                }
                _ => vec![good(), good()],
            };
            download.stream = stream::iter(chunks)
                .inspect(move |_| {
                    polls.fetch_add(1, SeqCst);
                })
                .boxed();
            Ok(download)
        },
    )
}

fn request(id: &str) -> Request<Body> {
    Request::post("/")
        .header("content-type", "application/json")
        .header("authorization", "test")
        .header("origin", "https://app.test")
        .body(Body::from(format!(r#"{{"input":"{id}"}}"#)))
        .unwrap()
}

async fn get(app: &MethodRouter, id: &str) -> Response<Body> {
    app.clone().oneshot(request(id)).await.unwrap()
}

#[tokio::test]
async fn demand_drives_reads_and_guards_cover_eof_or_drop() {
    let active = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(AtomicUsize::new(0));
    let app = operation(active.clone(), polls.clone());
    for cancel in [true, false] {
        polls.store(0, SeqCst);
        let mut body = get(&app, "ok").await.into_body().into_data_stream();
        assert_eq!(polls.load(SeqCst), 0);
        assert!(body.next().await.unwrap().is_ok());
        assert_eq!(get(&app, "busy").await.status(), 503);
        assert_eq!(active.load(SeqCst), 1);
        assert_eq!(polls.load(SeqCst), 1);
        if !cancel {
            assert!(body.next().await.unwrap().is_ok());
            assert!(body.next().await.is_none());
            assert_eq!(active.load(SeqCst), 0);
        }
        drop(body);
        assert_eq!(active.load(SeqCst), 0);
    }
}

#[tokio::test]
async fn failure_is_terminal_and_releases_the_slot_without_waiting_for_drop() {
    let active = Arc::new(AtomicUsize::new(0));
    let app = operation(active.clone(), Arc::default());
    for id in ["short", "extra", "late", "large", "error", "idle"] {
        let response = get(&app, id).await;
        assert_eq!(response.status(), 200);
        let mut body = response.into_body().into_data_stream();
        for _ in 0..match id {
            "idle" => 0,
            "large" => 2,
            _ => 1,
        } {
            assert_eq!(body.next().await.unwrap().unwrap().as_ref(), &[0xff, 0]);
        }
        assert!(body.next().await.unwrap().is_err(), "{id}");
        assert_eq!(active.load(SeqCst), 0);
        assert!(body.next().await.is_none());
    }
}

#[tokio::test]
async fn rejects_before_streaming() {
    let active = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(AtomicUsize::new(0));
    let app = operation(active.clone(), polls.clone());
    for id in [
        "name",
        "header",
        "type",
        "json",
        "declared",
        "zero",
        "largeError",
    ] {
        let res = get(&app, id).await;
        assert_eq!(res.status(), 500, "{id}");
        assert_eq!(res.headers()["content-type"], "application/json");
        assert_eq!(res.headers()["cache-control"], "private, no-store");
        assert_eq!(active.load(SeqCst), 0);
    }
    assert_eq!(polls.load(SeqCst), 1); // only the zero-length claim needs an EOF check
    let mut req = request("ok");
    *req.method_mut() = axum::http::Method::GET;
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 405);
    assert_eq!(res.headers()["allow"], "POST");
    let mut req = request("ok");
    req.headers_mut().remove("authorization");
    *req.body_mut() = Body::from_stream(stream::pending::<io::Result<Bytes>>());
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 403);
    let mut req = request("ok");
    req.headers_mut()
        .insert("origin", "https://other.test".parse().unwrap());
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 403);
    let mut req = request("ok");
    req.headers_mut()
        .insert("content-type", "text/plain".parse().unwrap());
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 415);
    for (input, status) in [
        (r#"{"input":"ok","refresh":[]}"#.to_string(), 400),
        ("x".repeat(65537), 413),
    ] {
        let mut req = request("ok");
        *req.body_mut() = Body::from(input);
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), status);
    }
    assert_eq!(get(&app, "missing").await.status(), 422);
    assert_eq!(active.load(SeqCst), 0);
}
