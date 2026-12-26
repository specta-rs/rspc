//! Inline reads of mutations that replace the caller's credentials, and sharing work between a
//! mutation and its inline reads without coupling the two.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

use axum::{Router as AxumRouter, body::Body, http::Request};
use http_body_util::BodyExt;
use rspc::{Deps, Router, Tag, middleware::Layer, mutation, query};
use rspc_axum::{Endpoint, ResponseMeta};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Tag)]
enum AccountTag {
    Me,
}

async fn send(app: &AxumRouter, path: &str, input: Value, refresh: Value) -> Value {
    let request = Request::post(format!("/rpc/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"input": input, "refresh": refresh}).to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn offer_me() -> Value {
    json!([{"path": ["me"], "input": null}])
}

/// Three ways to replace credentials, and one write that does not. The first is known when the
/// procedure is registered, the second only to the handler, and the third is visible to Axum.
#[tokio::test]
async fn a_write_that_replaces_credentials_answers_no_reads() {
    #[derive(Clone, Default)]
    struct Session(ResponseMeta);
    async fn read_me(_: Session) -> Result<&'static str, String> {
        Ok("previous user")
    }
    async fn sign_out(_: Session) -> Result<(), String> {
        Ok(())
    }
    async fn exchange(_: Session, rotate: bool, deps: Deps) -> Result<Option<String>, String> {
        if rotate {
            deps.skip_single_flight();
        }
        Ok(rotate.then(|| "new token".into()))
    }
    async fn sign_in(ctx: Session) -> Result<(), String> {
        ctx.0.append_cookie("session=next; HttpOnly").unwrap();
        Ok(())
    }
    let (procedures, _) = Router::<Session>::new()
        .single_flight(true)
        .procedure("me", query(read_me).reads([AccountTag::Me]))
        .procedure(
            "signOut",
            mutation(sign_out)
                .writes([AccountTag::Me])
                .single_flight(false),
        )
        .procedure("exchange", mutation(exchange).writes([AccountTag::Me]))
        .procedure("signIn", mutation(sign_in).writes([AccountTag::Me]))
        .build()
        .unwrap();
    let app = Endpoint::new(procedures, |()| Session::default())
        .response_meta(|ctx: &mut Session, reply| ctx.0 = reply)
        .mount("/rpc");
    for (path, input, answered) in [
        ("signOut", json!(null), false),
        ("exchange", json!(true), false),
        ("exchange", json!(false), true),
        ("signIn", json!(null), false),
    ] {
        let reply = send(&app, path, input, offer_me()).await;
        assert_eq!(reply["type"], "ok", "{reply}");
        // The receipt always arrives, so the client refetches with its new credentials.
        assert_eq!(reply["change"]["tags"], json!(["AccountTag/Me"]));
        assert_eq!(
            reply.get("refreshed").is_some(),
            answered,
            "{path}: {reply}"
        );
    }
}

/// A mutation and its inline reads often load the same row. The router's root context is cloned for
/// each of them, so a cell inside it is shared by one request and by nothing else. The query keeps
/// its resolver, its middleware and its tags, and never learns that a mutation ran before it.
#[tokio::test]
async fn a_request_local_cell_saves_the_second_load_without_naming_the_query() {
    #[derive(Clone)]
    struct Ctx {
        loads: Arc<AtomicUsize>,
        name: Arc<OnceLock<String>>,
        checks: Arc<AtomicUsize>,
    }
    impl Ctx {
        /// Read through the request's cell.
        fn name(&self) -> String {
            let load = || {
                self.loads.fetch_add(1, SeqCst);
                "from the database".to_owned()
            };
            self.name.get_or_init(load).clone()
        }
    }
    async fn me(ctx: Ctx) -> Result<String, String> {
        Ok(ctx.name())
    }
    async fn rename(ctx: Ctx, name: String) -> Result<(), String> {
        // Set only after the write, with what it stored.
        ctx.name.set(name).map_err(|_| "already loaded".to_owned())
    }
    let (procedures, _) = Router::<Ctx>::new()
        .single_flight(true)
        .procedure(
            "me",
            query(me)
                .with(Layer::map(|ctx: Ctx, ()| async move {
                    ctx.checks.fetch_add(1, SeqCst);
                    Ok::<_, String>(ctx)
                }))
                .reads([AccountTag::Me]),
        )
        .procedure("rename", mutation(rename).writes([AccountTag::Me]))
        .build()
        .unwrap();
    let (loads, checks) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (l, c) = (loads.clone(), checks.clone());
    let app = Endpoint::new(procedures, move |()| Ctx {
        loads: l.clone(),
        checks: c.clone(),
        // Built once per HTTP request.
        name: Arc::default(),
    })
    .mount("/rpc");

    let reply = send(&app, "rename", json!("ada"), offer_me()).await;
    assert_eq!(reply["refreshed"][0]["data"], "ada");
    assert_eq!((loads.load(SeqCst), checks.load(SeqCst)), (0, 1));

    // The next request starts with an empty cell.
    let request = Request::get("/rpc/me").body(Body::empty()).unwrap();
    let bytes = app
        .oneshot(request)
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap();
    let reply: Value = serde_json::from_slice(&bytes.to_bytes()).unwrap();
    assert_eq!(reply["data"], "from the database");
    assert_eq!((loads.load(SeqCst), checks.load(SeqCst)), (1, 2));
}
