#![allow(clippy::unwrap_used)]

use futures_executor::block_on;
use rspc::{
    middleware::Layer, mutation, query, Affected, InvalidationError, Invalidator, Procedure,
    ProcedureKind, Query, Router, TestCaller,
};
use serde_json::{json, Value};

type Bucket = (u32, bool);

struct TodoChanged {
    id: u32,
    before: Option<Bucket>,
    after: Option<Bucket>,
}

struct AuthorRenamed;

async fn get(_: (), id: u32) -> Result<u32, String> {
    Ok(id)
}

fn count() -> Query<(), Bucket, u32, String> {
    // The resolver only sees the project. Hints must use the full public input.
    Procedure::builder::<String>()
        .with(Layer::transform(|(), bucket: Bucket, next| async move {
            next.exec(bucket.1, bucket.0).await
        }))
        .query(|_: bool, _: u32| async { Ok(0) })
        .invalidated_by(|e: &TodoChanged| {
            Affected::Many(e.before.into_iter().chain(e.after).collect())
        })
}

#[derive(serde::Deserialize, specta::Type)]
struct Page {
    bucket: Bucket,
    cursor: Option<u32>,
}

async fn list(_: (), page: Page) -> Result<Vec<u32>, String> {
    let _ = (page.bucket, page.cursor);
    Ok(vec![])
}

async fn change(
    _: (),
    (before, after): (Option<Bucket>, Option<Bucket>),
    changes: Invalidator,
) -> Result<(), String> {
    changes
        .emit(TodoChanged {
            id: 7,
            before,
            after,
        })
        .map_err(|e| e.to_string())
}

async fn rename(_: (), changes: Invalidator) -> Result<(), String> {
    changes.emit(AuthorRenamed).map_err(|e| e.to_string())
}

fn todos() -> Router<()> {
    let reads = Router::new()
        .procedure(
            "by.id",
            query(get)
                .invalidated_by(|e: &TodoChanged| Affected::One(e.id))
                .invalidated_by(|_: &AuthorRenamed| Affected::All)
                .with(Layer::validate(|_: &u32| Ok::<_, String>(()))),
        )
        .register("count", count)
        .procedure(
            "list",
            query(list)
                .invalidated_by_all::<TodoChanged>()
                .invalidated_by_all::<AuthorRenamed>(),
        )
        .with(|| Layer::<()>::map(|(), ()| async { Ok(()) }));
    Router::new()
        .nest("api", Router::new().nest("todos", reads))
        .merge(
            Router::new()
                .mutation("change", change)
                .mutation("rename", rename),
        )
}

#[test]
fn moves_cover_both_counts_and_all_pages_including_empty_destinations() {
    let caller = TestCaller::new(todos()).unwrap();
    let hints = |before, after| {
        let (_, hints) =
            block_on(caller.call_with_invalidations((), mutation(change).at((before, after)), &[]))
                .unwrap();
        serde_json::to_value(hints).unwrap()
    };
    let old = Some((1, false));
    let new = Some((2, true));
    let detail = json!({"path":["api","todos","by.id"], "input":7});
    let source = json!({"path":["api","todos","count"], "input":[1,false]});
    let destination = json!({"path":["api","todos","count"], "input":[2,true]});
    let pages = json!({"path":["api","todos","list"]});

    assert_eq!(hints(old, new), json!([detail, source, destination, pages]));
    assert_eq!(hints(None, new), json!([detail, destination, pages]));
    assert_eq!(hints(old, None), json!([detail, source, pages]));
    assert_eq!(hints(old, old), json!([detail, source, pages]));
    assert_eq!(hints(None, None), json!([detail, pages]));

    // A joined author's name appears in details and lists, but not counts.
    let (_, hints) =
        block_on(caller.call_with_invalidations((), mutation(rename).at(()), &[])).unwrap();
    assert_eq!(
        serde_json::to_value(hints).unwrap(),
        json!([
            {"path":["api","todos","by.id"]}, pages
        ])
    );
}

#[test]
fn missing_subscribers_are_diagnosed_in_the_emitting_router() {
    async fn emit(_: (), changes: Invalidator) -> Result<(), String> {
        assert!(matches!(
            changes.emit(AuthorRenamed),
            Err(InvalidationError::UnregisteredEvent(name)) if name.ends_with("::AuthorRenamed")
        ));
        Ok(())
    }
    let _other = TestCaller::new(todos()).unwrap();
    let caller = TestCaller::new(Router::new().mutation("emit", emit)).unwrap();
    let (_, hints) =
        block_on(caller.call_with_invalidations((), mutation(emit).at(()), &[])).unwrap();
    assert!(hints.is_empty());
}

#[test]
fn failed_write_releases_neither_wire_hints_nor_refresh_targets() {
    async fn fail(_: (), changes: Invalidator) -> Result<(), String> {
        changes.emit(AuthorRenamed).unwrap();
        Err("rollback".into())
    }
    let (procedures, _) = todos().mutation("fail", fail).build().unwrap();
    let stream = procedures["fail"].exec_with_deserializer((), Value::Null);
    let mut call = rspc_protocol::Call::new(stream, ProcedureKind::Mutation, None);
    let frame = block_on(call.next_frame()).unwrap();
    assert_eq!(frame.outcome, rspc_protocol::Outcome::Domain);
    assert_eq!(
        serde_json::from_str::<Value>(&frame.json).unwrap(),
        json!({"type":"error","error":"rollback"})
    );
    assert!(frame.invalidations.is_empty());
}

#[test]
fn exact_budget_deduplicates_before_widening_across_many_and_repeated_events() {
    struct Batch(Vec<u32>);
    async fn edit(
        _: (),
        (size, separate): (u32, bool),
        changes: Invalidator,
    ) -> Result<(), String> {
        changes.invalidate(get, 0).unwrap();
        if separate {
            for id in 0..size {
                changes.emit(Batch(vec![id])).unwrap();
            }
        } else {
            changes.emit(Batch((0..size).collect())).unwrap();
        }
        changes.emit(Batch(vec![0; 100])).unwrap();
        Ok(())
    }
    let caller = TestCaller::new(
        Router::new()
            .procedure(
                "get",
                query(get).invalidated_by(|batch: &Batch| Affected::Many(batch.0.clone())),
            )
            .procedure("list", query(list).invalidated_by_all::<Batch>())
            .procedure("edit", mutation(edit).invalidates_all(list)),
    )
    .unwrap();
    for separate in [false, true] {
        let hints = |n| {
            block_on(caller.call_with_invalidations((), mutation(edit).at((n, separate)), &[]))
                .unwrap()
                .1
        };
        let precise = hints(64);
        assert_eq!(precise.len(), 65);
        assert_eq!(precise[64].input, Some(json!(63)));
        assert_eq!(
            serde_json::to_value(hints(100)).unwrap(),
            json!([
                {"path":["list"]}, {"path":["get"]}
            ])
        );
        assert_eq!(hints(1).len(), 2);
    }
}

#[test]
fn overflow_widens_only_the_affected_path_and_keeps_later_subscribers() {
    struct Bulk;
    async fn edit(_: (), changes: Invalidator) -> Result<(), String> {
        changes.emit(Bulk).map_err(|e| e.to_string())
    }
    let caller = TestCaller::new(
        Router::new()
            .procedure("a", query(get).invalidated_by(|_: &Bulk| Affected::One(42)))
            .procedure(
                "b",
                Procedure::builder::<String>()
                    .query(get)
                    .invalidated_by(|_: &Bulk| Affected::Many((0..64).collect())),
            )
            .procedure(
                "c",
                Procedure::builder::<String>()
                    .query(|(), (): ()| async { Ok(()) })
                    .invalidated_by(|_: &Bulk| Affected::One(())),
            )
            .mutation("edit", edit),
    )
    .unwrap();
    let (_, hints) =
        block_on(caller.call_with_invalidations((), mutation(edit).at(()), &[])).unwrap();
    assert_eq!(
        serde_json::to_value(hints).unwrap(),
        json!([
            {"path":["a"], "input":42}, {"path":["b"]}, {"path":["c"], "input":null}
        ])
    );
}

#[test]
fn serialization_errors_do_not_publish_part_of_an_event() {
    #[derive(serde::Deserialize, specta::Type)]
    struct Broken;
    impl serde::Serialize for Broken {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("cannot encode"))
        }
    }
    async fn edit(_: (), changes: Invalidator) -> Result<(), String> {
        changes.invalidate(get, 1).unwrap();
        assert!(matches!(changes.emit(()), Err(InvalidationError::Input(_))));
        Ok(())
    }
    let caller = TestCaller::new(
        Router::new()
            .procedure("a", query(get).invalidated_by(|_: &()| Affected::One(2)))
            .procedure(
                "b",
                Procedure::builder::<String>()
                    .query(|(), _: Broken| async { Ok(()) })
                    .invalidated_by(|_: &()| Affected::One(Broken)),
            )
            .mutation("edit", edit),
    )
    .unwrap();
    let (_, hints) =
        block_on(caller.call_with_invalidations((), mutation(edit).at(()), &[])).unwrap();
    assert_eq!(
        serde_json::to_value(hints).unwrap(),
        json!([{"path":["a"], "input":1}])
    );
}
