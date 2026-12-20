#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    future::ready,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_executor::block_on;
use futures_util::{Stream, StreamExt, stream};
use rspc::{
    Error, LastEventId, Procedure, ProcedureError, ResolverError, Router, TestCaller, TestError,
    Tracked, middleware::Layer, query, subscription,
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code")]
enum FeedError {
    CursorExpired,
    MidStream,
}

impl Error for FeedError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
enum FeedEvent {
    Msg(u32),
    Typing,
}

#[derive(Clone, Default)]
struct Ctx {
    seen_in_middleware: Arc<Mutex<Vec<Option<String>>>>,
    guard_dropped: Arc<AtomicBool>,
    stream_dropped: Arc<AtomicBool>,
}

/// Sets its flag when dropped.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

type Feed<T> = Result<stream::Iter<std::vec::IntoIter<Result<Tracked<T>, FeedError>>>, FeedError>;

/// Three tracked messages, with one untracked item after the first.
async fn unit_resumable(_ctx: Ctx, last: LastEventId) -> Feed<FeedEvent> {
    let start = match last.parse::<u32>() {
        Ok(None) => 0,
        Ok(Some(n)) if n <= 10 => n,
        _ => return Err(FeedError::CursorExpired),
    };
    let mut items = Vec::new();
    for seq in start + 1..=3 {
        items.push(Ok(Tracked::new(seq, FeedEvent::Msg(seq))));
        if seq == 1 {
            items.push(Ok(Tracked::untracked(FeedEvent::Typing)));
        }
    }
    Ok(stream::iter(items))
}

/// Opaque IDs may repeat or go backwards (`a`, `a`, none, `b`, `a`).
async fn room_feed(_ctx: Ctx, base: u32, last: LastEventId) -> Feed<u32> {
    assert_eq!(last.get(), None);
    Ok(stream::iter(vec![
        Ok(Tracked::new("a", base)),
        Ok(Tracked::new("a", base + 1)),
        Ok(Tracked::untracked(base + 2)),
        Ok(Tracked::new("b", base + 3)),
        Ok(Tracked::new("a", base + 4)),
    ]))
}

async fn mid_err_sub(_ctx: Ctx, _last: LastEventId) -> Feed<u32> {
    Ok(stream::iter(vec![
        Ok(Tracked::new("1", 10)),
        Err(FeedError::MidStream),
        Ok(Tracked::new("2", 20)),
    ]))
}

async fn ordinary_sub(_ctx: Ctx) -> Result<impl Stream<Item = Result<u32, FeedError>>, FeedError> {
    Ok(stream::iter([Ok(1), Ok(2)]))
}

async fn ordinary_query(_ctx: Ctx) -> Result<u32, FeedError> {
    Ok(42)
}

#[test]
fn tracked_and_last_event_id_api_ergonomics() {
    let t = Tracked::new(42u64, "hello");
    assert_eq!(t.id(), Some("42"));
    assert_eq!(t.data(), &"hello");
    let mapped = t.clone().map(|s| s.len());
    assert_eq!(mapped.id(), Some("42"));
    assert_eq!(mapped.into_data(), 5);

    let u = Tracked::untracked(99u32);
    assert_eq!(u.id(), None);
    assert_eq!(u.data(), &99);
    assert_eq!(u.map(|n| n + 1), Tracked::untracked(100));
}

#[test]
fn resumable_handlers_middleware_and_test_caller_semantics() {
    let router = Router::<Ctx>::new()
        .subscription("unit", unit_resumable)
        .subscription("room", room_feed)
        .subscription("ordinary", ordinary_sub)
        .subscription("midErr", mid_err_sub)
        .query("q", ordinary_query)
        .procedure(
            "builder",
            Procedure::builder::<FeedError>()
                .with(Layer::<Ctx>::around(
                    |ctx: Ctx, _input, meta, next| async move {
                        let seen = meta.last_event_id().map(ToOwned::to_owned);
                        ctx.seen_in_middleware.lock().unwrap().push(seen);
                        let guard = DropFlag(Arc::clone(&ctx.guard_dropped));
                        Ok(next.exec(ctx).await?.hold(guard))
                    },
                ))
                .subscription_with_last_event_id(|_ctx, count: u32, last| async move {
                    let start = last.parse::<u32>().unwrap_or(None).unwrap_or(0);
                    Ok(stream::iter(
                        (start..count).map(|i| Ok(Tracked::new(i + 1, i))),
                    ))
                }),
        )
        .procedure(
            "badId",
            Procedure::builder::<FeedError>().subscription_with_last_event_id(
                |ctx: Ctx, _: (), _last| async move {
                    let guard = DropFlag(Arc::clone(&ctx.stream_dropped));
                    let items = [
                        Tracked::new("bad\nid", 1u32),
                        Tracked::new("never-reached", 2),
                    ];
                    // The stream owns the guard, so dropping the producer sets the flag.
                    Ok(stream::iter(items.map(Ok)).scan(guard, |_, item| ready(Some(item))))
                },
            ),
        );
    let caller = TestCaller::new(router).unwrap();
    let ctx = Ctx::default();
    let headers = [("Last-Event-ID", "1")];
    let bad_input =
        |result: Result<(), TestError<FeedError>>| matches!(result, Err(TestError::BadInput(_)));

    block_on(async {
        let unit = || subscription(unit_resumable).at(());
        let collect = async |call| caller.collect(ctx.clone(), call).await;
        let msg = |seq: u32| Tracked::new(seq, FeedEvent::Msg(seq));

        // Fresh stream, resume after `1`, and resume from the tail (clean empty completion).
        let typing = Tracked::untracked(FeedEvent::Typing);
        assert_eq!(
            collect(unit()).await.unwrap(),
            vec![msg(1), typing, msg(2), msg(3)]
        );
        assert_eq!(
            collect(unit().last_event_id(1u64)).await.unwrap(),
            vec![msg(2), msg(3)]
        );
        assert_eq!(collect(unit().last_event_id("3")).await.unwrap(), vec![]);

        // An expired cursor fails with the typed domain error during setup.
        assert!(matches!(
            collect(unit().last_event_id("999")).await,
            Err(TestError::Domain(FeedError::CursorExpired))
        ));

        // A wire-invalid Last-Event-ID is BadInput before the handler runs.
        for bad in ["", "has space", "has,comma", "bad\nid"] {
            let result = collect(unit().last_event_id(bad)).await.map(drop);
            assert!(bad_input(result), "bad id {bad:?}");
        }

        // Duplicate and replayed opaque IDs are delivered in arrival order.
        let room = caller.collect(ctx.clone(), subscription(room_feed).at(10));
        assert_eq!(
            room.await.unwrap(),
            vec![
                Tracked::new("a", 10),
                Tracked::new("a", 11),
                Tracked::untracked(12),
                Tracked::new("b", 13),
                Tracked::new("a", 14),
            ]
        );

        // The builder route exposes `ProcedureMeta::last_event_id` to middleware, drops the held
        // guard at stream end, and decodes as either `Tracked<T>` or plain `T` via `TestItem`.
        let built = caller
            .subscription_with_headers::<_, Tracked<u32>, FeedError>(
                ctx.clone(),
                "builder",
                &4u32,
                &[("Last-Event-ID", "2")],
            )
            .await;
        assert_eq!(
            built.unwrap(),
            vec![Tracked::new("3", 2), Tracked::new("4", 3)]
        );
        assert_eq!(
            *ctx.seen_in_middleware.lock().unwrap(),
            vec![Some("2".to_owned())]
        );
        assert!(ctx.guard_dropped.load(Ordering::SeqCst));
        let plain = caller
            .subscription_with_headers::<_, u32, FeedError>(ctx.clone(), "builder", &3u32, &headers)
            .await;
        assert_eq!(plain.unwrap(), vec![1, 2]);

        // `.last_event_id(..)` plus an explicit header is a duplicate; the header is also
        // rejected on a non-resumable subscription and on a query.
        let duplicate = unit().last_event_id("1");
        let duplicate = caller.subscribe_with_headers(ctx.clone(), duplicate, &headers);
        assert!(bad_input(duplicate.map(drop)));
        let ordinary = subscription(ordinary_sub).at(());
        let ordinary = caller.subscribe_with_headers(ctx.clone(), ordinary, &headers);
        assert!(bad_input(ordinary.map(drop)));
        let on_query = caller
            .call_with_headers(ctx.clone(), query(ordinary_query).at(()), &headers)
            .await;
        assert!(bad_input(on_query.map(drop)));

        // A mid-stream domain error is delivered after the prior tracked item and ends the stream.
        let mut mid = caller
            .subscribe(ctx.clone(), subscription(mid_err_sub).at(()))
            .unwrap();
        assert_eq!(mid.next().await.unwrap().unwrap(), Tracked::new("1", 10));
        assert!(matches!(
            mid.next().await.unwrap().unwrap_err(),
            TestError::Domain(FeedError::MidStream)
        ));
        assert!(mid.next().await.is_none());

        // An invalid emitted event ID fails with Internal and drops the producer stream.
        let bad_id = caller
            .subscription_by_key::<_, Tracked<u32>, FeedError>(ctx.clone(), "badId", &())
            .await;
        assert!(matches!(bad_id, Err(TestError::Internal(_))));
        assert!(ctx.stream_dropped.load(Ordering::SeqCst));
    });
}

#[cfg(feature = "typescript")]
#[test]
fn typescript_bindings_manifest_and_contract_hash_reflect_resumable_flag() {
    fn export<C: 'static>(router: Router<C>) -> (String, rspc::OperationManifest) {
        let (_, types) = router.build().unwrap();
        let ts = rspc::Typescript::default().export(&types).unwrap();
        (ts, types.operation_manifest().unwrap())
    }

    // A router without resumable subscriptions never mentions the flag.
    let (ts, manifest) = export(Router::<Ctx>::new().subscription("feed", ordinary_sub));
    assert!(!ts.contains("resumable"));
    assert!(!manifest.operations()[0].resumable);
    assert!(!manifest.runtime().to_string().contains("resumable"));

    // A resumable leaf exports `output: FeedEvent` (not `Tracked`) and `resumable: true`.
    let (ts, manifest) = export(
        Router::<Ctx>::new()
            .subscription("feed", unit_resumable)
            .subscription("plain", ordinary_sub),
    );
    assert!(!ts.contains("Tracked"));
    for leaf in [
        r#"feed: { kind: "subscription", input: null, output: FeedEvent, error: FeedError, resumable: true }"#,
        r#"plain: { kind: "subscription", input: null, output: number, error: FeedError }"#,
    ] {
        assert!(ts.contains(leaf), "unexpected bindings:\n{ts}");
    }
    let runtime = manifest.runtime();
    for (path, resumable) in [("feed", true), ("plain", false)] {
        let ops = manifest.operations();
        let op = ops.iter().find(|op| op.path == [path]).unwrap();
        assert_eq!(op.resumable, resumable);
        let descriptor = runtime["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["path"] == serde_json::json!([path]))
            .unwrap();
        assert_eq!(
            descriptor.get("resumable"),
            resumable.then_some(&true.into())
        );
    }

    // Flipping a subscription with identical item and error types between ordinary and resumable
    // MUST change `contractHash`.
    let (_, plain) = export(Router::<()>::new().subscription("ticks", |_: ()| async {
        Ok::<_, FeedError>(stream::iter([Ok(1u32)]))
    }));
    let (_, resumable) = export(Router::<()>::new().subscription(
        "ticks",
        |_: (), _last: LastEventId| async {
            Ok::<_, FeedError>(stream::iter([Ok(Tracked::new("1", 1u32))]))
        },
    ));
    assert_ne!(plain.contract_hash(), resumable.contract_hash());
}
