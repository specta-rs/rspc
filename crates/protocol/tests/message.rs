//! Single-flight reads and flow control for a transport that carries requests, call context and
//! frames as messages, as Tauri IPC does (`PROTOCOL.md` IPC-01 to IPC-04).
//!
//! The driver below is all that such a transport has to write. It is what `tauri-plugin-rspc` does
//! with a window and a channel. The rest is the code that the HTTP endpoint runs too.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::{
    cell::RefCell,
    future::{Future, Pending, pending},
    pin::pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use futures_executor::block_on;
use futures_util::{FutureExt, future::join};
use rspc::{
    CallContext, Deps, Freshness, FreshnessScope, Router, Tag, middleware::Layer, mutation, query,
};
use rspc_procedure::{DynInput, ProcedureKind, Procedures};
use rspc_protocol::{
    Call, Frame, Outcome,
    refresh::{Candidate, Epilogue, Read, ReadReply, RefreshBudget, RefreshLimits, is_versioned},
};
use serde_json::{Value, json};

#[path = "../../../integrations/tauri/src/flow.rs"]
mod flow;
use flow::{Credits, DEFAULT_WINDOW, MAX_WINDOW};

#[derive(Tag)]
enum TodoTag {
    List,
    Id(u32),
}

#[derive(Clone, Default)]
struct Ctx {
    db: Arc<Mutex<Vec<String>>>,
    user: String,
}

struct Session(String);
impl CallContext for Session {
    const KEY: &'static str = "session";
    fn parse(raw: &str) -> Result<Self, &'static str> {
        raw.strip_prefix("user:")
            .map(|user| Self(user.to_owned()))
            .ok_or("expected user:<name>")
    }
}

struct AdminKey;
impl CallContext for AdminKey {
    const KEY: &'static str = "adminKey";
    fn parse(_: &str) -> Result<Self, &'static str> {
        Ok(Self)
    }
}

async fn list(ctx: Ctx) -> Result<Vec<String>, String> {
    // The reader's name proves that a read parses the caller's context itself.
    let db = ctx.db.lock().unwrap();
    Ok(db.iter().map(|t| format!("{t} for {}", ctx.user)).collect())
}

async fn get(ctx: Ctx, id: u32, deps: Deps) -> Result<String, String> {
    deps.read(TodoTag::Id(id));
    let db = ctx.db.lock().unwrap();
    db.get(id as usize).cloned().ok_or("not found".into())
}

async fn page(ctx: Ctx, cursor: u32, deps: Deps) -> Result<Option<u32>, String> {
    deps.read(TodoTag::Id(cursor));
    let len = ctx.db.lock().unwrap().len() as u32;
    Ok((cursor + 1 < len).then_some(cursor + 1))
}

async fn create(ctx: Ctx, title: String, deps: Deps) -> Result<u32, String> {
    let mut db = ctx.db.lock().unwrap();
    db.push(title);
    let id = db.len() as u32 - 1;
    deps.write_all([TodoTag::List, TodoTag::Id(id)]);
    Ok(id)
}

async fn remove(ctx: Ctx, id: u32, deps: Deps) -> Result<(), String> {
    ctx.db.lock().unwrap()[id as usize] = "removed".into();
    deps.write(TodoTag::List);
    deps.evict(TodoTag::Id(id));
    Ok(())
}

/// Replaces the caller's credentials, which only the handler knows.
async fn refresh_session(_: Ctx, (): (), deps: Deps) -> Result<&'static str, String> {
    deps.write(TodoTag::List);
    deps.skip_single_flight();
    Ok("new token")
}

async fn sign_out(_: Ctx, (): (), deps: Deps) -> Result<(), String> {
    deps.write(TodoTag::List);
    Ok(())
}

fn procedures() -> Procedures<Ctx> {
    let signed_in = Router::<Ctx>::new()
        .then(|ctx: Ctx, session: Session| async move {
            Ok::<_, String>(Ctx {
                user: session.0,
                ..ctx
            })
        })
        .procedure("list", query(list).reads([TodoTag::List]))
        .procedure(
            "pages",
            query(page)
                .reads([TodoTag::List])
                .next_page(|_: &u32, next: &Option<u32>| *next),
        )
        .query("get", get)
        .mutation("create", create)
        .mutation("remove", remove)
        .mutation("refreshSession", refresh_session)
        .procedure("signOut", mutation(sign_out).single_flight(false));
    Router::<Ctx>::new()
        .freshness(Freshness::in_memory())
        .freshness_scope(|_: &Ctx| Some(FreshnessScope::shared()))
        .single_flight(true)
        .merge(signed_in)
        .procedure(
            "audit",
            query(|_: Ctx| async { Ok::<_, String>(1) })
                .with(Layer::map(|ctx: Ctx, _: AdminKey| async move {
                    Ok::<_, String>(ctx)
                }))
                .reads([TodoTag::List]),
        )
        .subscription("ticks", |_: Ctx, count: u32| async move {
            Ok::<_, String>(futures_util::stream::iter((0..count).map(Ok::<_, String>)))
        })
        .build()
        .unwrap()
        .0
}

const NEVER: Option<Pending<()>> = None;
type Log = RefCell<Vec<(Option<usize>, &'static str)>>;

/// One mutation over a message transport.
fn mutate(
    procedures: &Procedures<Ctx>,
    app: &Ctx,
    key: &str,
    input: Value,
    offers: Value,
    log: &Log,
) -> Value {
    let context = [("session", "user:ada")];
    let procedure = procedures.get(key).unwrap();
    let candidates = Candidate::parse_all(&offers.to_string()).unwrap();
    let limits = RefreshLimits::default();
    block_on(async {
        let prepared = procedure.prepare(context, None).unwrap();
        let stream = prepared.exec(app.clone(), DynInput::new_json(input.to_string()));
        let mut frame = Call::new(stream, ProcedureKind::Mutation, None)
            .unary(NEVER)
            .await;
        if frame.outcome == Outcome::Ok && procedure.policy().single_flight == Some(true) {
            let read = |read: Read<'_, Ctx>| {
                let declared = read.procedure.context();
                let pairs = context
                    .into_iter()
                    .filter(|(key, _)| declared.iter().any(|e| e.spec.key == *key));
                let call = read.procedure.prepare(pairs, None).ok().map(|call| {
                    let input = DynInput::new_json(read.input.into_owned());
                    let stream = call.exec(app.clone(), input);
                    Call::new_with_etag(stream, ProcedureKind::Query, Some(read.budget), read.etag)
                });
                async move {
                    match call {
                        Some(call) => call.unary(NEVER).await.into(),
                        None => ReadReply::default(),
                    }
                }
            };
            let reads = Epilogue {
                procedures,
                context: procedure.context(),
                versioned: is_versioned(procedure),
                change: frame.change.as_ref(),
                candidates: &candidates,
                skip: frame.skip_single_flight,
                limits,
            }
            .run(
                RefreshBudget::new(frame.json.len(), None, limits.response_limit),
                || Some(()),
                read,
                pending(),
                |index, reason, _| log.borrow_mut().push((index, reason)),
            )
            .await;
            frame.attach_refreshed(reads);
        }
        serde_json::from_str(&frame.json).unwrap()
    })
}

#[test]
fn a_reply_carries_the_offers_its_write_made_stale() {
    let (procedures, app, log) = (procedures(), Ctx::default(), Log::default());
    let offers = json!([
        {"path": ["list"], "input": null},
        {"path": ["audit"], "input": null},
        {"path": ["get"], "input": 5, "tags": ["TodoTag/Id/5"]},
        {"path": ["missing"], "input": null, "tags": ["TodoTag/List"]},
    ]);
    let reply = mutate(&procedures, &app, "create", json!("ship"), offers, &log);
    assert_eq!(reply["data"], 0);
    let [slot] = reply["refreshed"].as_array().unwrap().as_slice() else {
        panic!("expected one slot: {reply}");
    };
    assert_eq!(slot["index"], 0);
    assert_eq!(slot["data"], json!(["ship for ada"]));
    assert_eq!(slot["fresh"]["rev"], reply["change"]["rev"]);
    // The query needs a context value that this mutation's request does not carry.
    assert!(log.borrow().contains(&(Some(1), "context-mismatch")));
}

#[test]
fn an_evicted_read_is_never_returned_even_if_the_offer_did_not_know_its_tag() {
    let (procedures, app, log) = (procedures(), Ctx::default(), Log::default());
    app.db.lock().unwrap().push("a".into());
    // `get` records its tag at run time, and this client only knows the list's.
    let offers = json!([{"path": ["get"], "input": 0, "tags": ["TodoTag/List"]}]);
    let reply = mutate(&procedures, &app, "remove", json!(0), offers, &log);
    assert_eq!(reply["change"]["evict"], json!(["TodoTag/Id/0"]));
    assert!(reply.get("refreshed").is_none(), "{reply}");
    assert_eq!(*log.borrow(), [(Some(0), "evicted")]);
}

#[test]
fn an_evicted_infinite_read_is_never_returned_when_a_page_records_an_evicted_tag() {
    let (procedures, app, log) = (procedures(), Ctx::default(), Log::default());
    app.db.lock().unwrap().extend(["a".into(), "b".into()]);
    // Page 0 reads TodoTag/Id/0; page 1 dynamically reads TodoTag/Id/1, which `remove(1)` evicts.
    let offers = json!([{"path": ["pages"], "input": 0, "pages": 2}]);
    let reply = mutate(&procedures, &app, "remove", json!(1), offers, &log);
    assert_eq!(reply["change"]["evict"], json!(["TodoTag/Id/1"]));
    assert!(reply.get("refreshed").is_none(), "{reply}");
    assert_eq!(*log.borrow(), [(Some(0), "evicted")]);
}

#[test]
fn a_write_that_replaces_credentials_answers_no_reads() {
    let (procedures, app) = (procedures(), Ctx::default());
    let offers = json!([{"path": ["list"], "input": null}]);
    for (key, input, reason) in [
        // Decided by the handler, and decided at registration.
        ("refreshSession", json!(null), Some("skip-single-flight")),
        ("signOut", json!(null), None),
    ] {
        let log = Log::default();
        let reply = mutate(&procedures, &app, key, input, offers.clone(), &log);
        assert_eq!(reply["type"], "ok");
        // The receipt still tells the client what to refetch with its new credentials.
        assert_eq!(reply["change"]["tags"][0], "TodoTag/List", "{reply}");
        assert!(reply.get("refreshed").is_none(), "{reply}");
        assert_eq!(log.borrow().first().map(|(_, reason)| *reason), reason);
    }
}

#[test]
fn a_subscription_stays_within_its_window_and_always_ends() {
    let procedures = procedures();
    let prepared = procedures.get("ticks").unwrap().prepare([], None).unwrap();
    let stream = prepared.exec(Ctx::default(), DynInput::new_json("10".into()));
    let mut call = Call::new(stream, ProcedureKind::Subscription, None);
    let credits = Credits::new(3);
    let sent = RefCell::new(Vec::<Frame>::new());
    let mut task = pin!(async {
        while let Some(frame) = call.next_frame().await {
            if frame.outcome == Outcome::Ok {
                credits.acquire().await;
            }
            sent.borrow_mut().push(frame);
        }
    });
    let mut cx = Context::from_waker(Waker::noop());
    for (granted, total) in [(0, 3), (0, 3), (2, 5), (4, 8)] {
        // The last grant exceeds the window of three and is clamped to it.
        credits.grant(granted);
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(sent.borrow().len(), total);
    }
    credits.grant(2);
    // Exactly the credit for the two remaining items. The terminal frame needs none.
    assert_eq!(task.as_mut().poll(&mut cx), Poll::Ready(()));
    let sent = sent.borrow();
    assert_eq!(sent.len(), 11);
    assert_eq!(sent[10].json, r#"{"type":"done"}"#);
}

#[test]
fn credit_wakes_the_task_and_never_exceeds_the_window() {
    for (asked, size) in [(0, 1), (3, 3), (usize::MAX, MAX_WINDOW)] {
        let credits = Credits::new(asked);
        credits.grant(usize::MAX);
        let taken = std::iter::repeat_with(|| credits.acquire().now_or_never())
            .take_while(Option::is_some)
            .count();
        assert_eq!(taken, size);
        credits.grant(0);
        assert!(credits.acquire().now_or_never().is_none());
        block_on(join(credits.acquire(), async { credits.grant(1) }));
    }
    const { assert!(DEFAULT_WINDOW <= MAX_WINDOW) };
}
