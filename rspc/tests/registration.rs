#![allow(clippy::unwrap_used)]

use rspc::{mutation, query, Invalidator, Router, RouterBuildError, TestCaller, TestError};

#[derive(Clone, Copy)]
struct Db(u32);

impl Db {
    async fn find(self, id: u32) -> Result<u32, String> {
        Ok(self.0 + id)
    }
}

async fn echo(_: Db, n: u32) -> Result<u32, String> {
    Ok(n)
}

async fn touch(_: Db, n: u32, h: Invalidator) -> Result<(), String> {
    h.invalidate(echo, n).map_err(|e| e.to_string())
}

#[test]
fn invalidation_only_targets_the_query_when_one_function_has_both_roles() {
    let caller = TestCaller::new(
        Router::new()
            .query("read", echo)
            .mutation("write", echo)
            .mutation("touch", touch),
    )
    .unwrap();
    futures_executor::block_on(async {
        let db = Db(0);
        assert_eq!(caller.call(db, query(echo).at(5)).await.unwrap(), 5);
        assert_eq!(caller.mutation(db, echo, 6).await.unwrap(), 6);
        let (_, hints) = caller
            .call_with_invalidations(db, mutation(touch).at(4), &[])
            .await
            .unwrap();
        assert_eq!(hints[0].path, ["read"]);
    });
}

#[test]
fn a_mutation_alone_cannot_satisfy_a_query_reference() {
    let caller = TestCaller::new(
        Router::new()
            .mutation("write", echo)
            .mutation("touch", touch),
    )
    .unwrap();
    futures_executor::block_on(async {
        assert!(matches!(
            caller.call(Db(0), query(echo).at(5)).await,
            Err(TestError::NotFound(_))
        ));
        let result = caller
            .call_with_invalidations(Db(0), mutation(touch).at(4), &[])
            .await;
        assert!(
            matches!(result, Err(TestError::Domain(message)) if message.contains("unregistered query registration::echo"))
        );
    });
    let result = Router::new()
        .mutation("write", echo)
        .procedure("create", mutation(touch).created_detail(echo, |_| 1))
        .build();
    assert!(matches!(
        result.unwrap_err().as_slice(),
        [RouterBuildError::UnregisteredInvalidationTarget { .. }]
    ));
    let result = Router::new()
        .mutation("write", echo)
        .procedure("touch", mutation(touch).invalidates_all(echo))
        .build();
    assert!(matches!(
        result.unwrap_err().as_slice(),
        [RouterBuildError::UnregisteredInvalidationTarget { .. }]
    ));
}

#[test]
fn duplicate_query_identities_are_ambiguous() {
    let result = Router::new()
        .query("read", echo)
        .query("other", echo)
        .build();
    assert!(matches!(
        result.unwrap_err().as_slice(),
        [RouterBuildError::DuplicateFactory { .. }]
    ));
}

#[test]
fn context_only_handlers_have_unit_input() {
    async fn list(db: Db) -> Result<Vec<u32>, String> {
        Ok(vec![db.0])
    }
    async fn clear(_: Db) -> Result<(), String> {
        Ok(())
    }
    async fn reset(_: Db, h: Invalidator) -> Result<(), String> {
        h.invalidate_all(list).map_err(|e| e.to_string())
    }
    async fn changes(
        db: Db,
    ) -> Result<impl futures_util::Stream<Item = Result<u32, String>>, String> {
        Ok(futures_util::stream::iter([Ok(db.0)]))
    }
    let router = Router::new()
        .query("list", list)
        .mutation("reset", reset)
        .mutation("clear", clear)
        .subscription("changes", changes);
    let caller = TestCaller::new(router).unwrap();
    futures_executor::block_on(async {
        let db = Db(5);
        assert_eq!(caller.call(db, query(list).at(())).await.unwrap(), vec![5]);
        assert_eq!(caller.subscription(db, changes, ()).await.unwrap(), vec![5]);
        assert!(caller
            .call_with_invalidations(db, mutation(clear).at(()), &[])
            .await
            .unwrap()
            .1
            .is_empty());
        assert_eq!(
            caller
                .call_with_invalidations(db, mutation(reset).at(()), &[])
                .await
                .unwrap()
                .1[0]
                .path,
            ["list"]
        );
    });
}

#[test]
fn captured_closures_mount_anonymously() {
    fn offset(x: u32) -> impl Fn(Db, u32) -> std::future::Ready<Result<u32, String>> + Clone {
        let n = std::sync::Arc::new(x);
        move |db: Db, i: u32| std::future::ready(Ok(*n + db.0 + i))
    }
    let router = Router::new()
        .query("one", offset(1))
        .query("two", offset(2))
        .procedure("three", query(offset(3)).timeout(None))
        .query("echo", echo);
    let caller = TestCaller::new(router).unwrap();
    futures_executor::block_on(async {
        let db = Db(5);
        for (key, expected) in [("one", 8), ("two", 9), ("three", 10)] {
            let actual = caller
                .query_by_key::<_, u32, String>(db, key, &2)
                .await
                .unwrap();
            assert_eq!(actual, expected);
        }
        assert_eq!(caller.query(db, echo, 2).await.unwrap(), 2);
    });
}

#[test]
fn registration_records_the_call_site() {
    let line = line!() + 1;
    let (_, t) = Router::new().query("echo", echo).build().unwrap();
    let p = t.procedures();
    assert_eq!(p[0].location.file(), file!());
    assert_eq!(p[0].location.line(), line);
}

#[test]
fn configured_handlers_keep_their_identity_through_layers_and_nesting() {
    use rspc::middleware::Layer;

    async fn save(_: u32, id: u32, changes: Invalidator) -> Result<(), String> {
        changes.invalidate(Db::find, id).map_err(|e| e.to_string())
    }

    let positive = Layer::validate(|id: &u32| {
        if *id > 0 {
            Ok(())
        } else {
            Err("invalid id".to_owned())
        }
    });
    let find = query(Db::find)
        .timeout(None)
        .with(positive)
        .with(Layer::<u32, Db, (), String>::map(|n, ()| async move {
            if n == 0 {
                Err("denied".into())
            } else {
                Ok(Db(n))
            }
        }))
        .setup(|_, meta| assert_eq!(meta.name(), "items.find"))
        .response_limit(Some(256));
    let call = find.at(3);
    let reads = Router::new().procedure("find", find);
    let caller =
        TestCaller::new(Router::new().nest("items", reads).mutation("save", save)).unwrap();
    futures_executor::block_on(async {
        assert_eq!(caller.call(4, call).await.unwrap(), 7);
        assert_eq!(caller.query(4, Db::find, 3).await.unwrap(), 7);
        // The outer context check must run before input validation.
        assert!(
            matches!(caller.query(0, Db::find, 0).await, Err(TestError::Middleware { error, .. }) if error == "denied")
        );
        assert!(
            matches!(caller.query(4, Db::find, 0).await, Err(TestError::Middleware { error, .. }) if error == "invalid id")
        );
        let (_, hints) = caller
            .call_with_invalidations(4, mutation(save).at(3), &[])
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(hints).unwrap(),
            serde_json::json!([{"path":["items","find"],"input":3}])
        );
    });
}

#[test]
fn generic_instances_and_static_hints_resolve_independently() {
    async fn first<T>(_: (), n: T) -> Result<T, String> {
        Ok(n)
    }
    async fn save(_: ()) -> Result<(), String> {
        Ok(())
    }
    let caller = TestCaller::new(
        Router::new()
            .query("number", first::<u32>)
            .query("text", first::<String>)
            .procedure(
                "save",
                mutation(save)
                    .invalidates_all(first::<u32>)
                    .single_flight(true)
                    .max_concurrent_mutations(Some(2)),
            ),
    )
    .unwrap();
    futures_executor::block_on(async {
        let (_, hints) = caller
            .call_with_invalidations((), mutation(save).at(()), &[])
            .await
            .unwrap();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].path, ["number"]);
        assert!(hints[0].input.is_none());
    });
}

#[test]
fn references_do_not_require_proving_the_current_future_is_send() {
    async fn one(_: Db, n: u32) -> Result<u32, String> {
        Ok(query(two).at(n).input)
    }
    async fn two(_: Db, n: u32) -> Result<u32, String> {
        Ok(query(one).at(n).input)
    }
    Router::new()
        .query("one", one)
        .query("two", two)
        .build()
        .unwrap();
}

#[cfg(feature = "typescript")]
#[test]
fn handler_bindings_match_the_builder() {
    use rspc::{Procedure, Typescript};
    async fn events(
        _: Db,
    ) -> Result<impl futures_util::Stream<Item = Result<u32, String>>, String> {
        Ok(futures_util::stream::empty())
    }
    let (_, plain) = Router::new()
        .query("echo", echo)
        .mutation("touch", touch)
        .subscription("events", events)
        .build()
        .unwrap();
    let (_, built) = Router::new()
        .procedure("echo", Procedure::builder::<String>().query(echo))
        .procedure(
            "touch",
            Procedure::builder::<String>().mutation_with_invalidation(touch),
        )
        .procedure(
            "events",
            Procedure::builder::<String>().subscription(|db, ()| events(db)),
        )
        .build()
        .unwrap();
    let ts = Typescript::default();
    assert_eq!(ts.export(&plain).unwrap(), ts.export(&built).unwrap());
}

#[test]
fn collection_hints_deduplicate_and_widen_only_their_own_path() {
    #[derive(serde::Serialize, serde::Deserialize, specta::Type)]
    struct Project {
        project: u64,
    }
    impl rspc::CollectionInput for Project {
        type Key = Project;
    }
    async fn list(_: Db, _: Project) -> Result<(), String> {
        Ok(())
    }
    async fn write(_: Db, projects: Vec<u64>, changes: Invalidator) -> Result<(), String> {
        changes.invalidate(echo, 7).unwrap();
        for project in projects {
            changes
                .invalidate_collection(list, Project { project })
                .unwrap();
        }
        Ok(())
    }

    let caller = TestCaller::new(Router::new().query("echo", echo).nest(
        "a",
        Router::new().query("b.c", list).mutation("write", write),
    ))
    .unwrap();
    let hints = |ids| {
        let (_, hints) = futures_executor::block_on(caller.call_with_invalidations(
            Db(0),
            mutation(write).at(ids),
            &[],
        ))
        .unwrap();
        serde_json::to_value(hints).unwrap()
    };
    assert_eq!(
        hints(vec![1, 1, 2]),
        serde_json::json!([
            {"path":["echo"],"input":7},
            {"path":["a","b.c"],"collectionV1":{"project":1}},
            {"path":["a","b.c"],"collectionV1":{"project":2}}
        ])
    );
    assert_eq!(hints((0..32).collect()).as_array().unwrap().len(), 33);
    for ids in [(0..34).collect(), vec![1, 1 << 53, 2]] {
        assert_eq!(
            hints(ids),
            serde_json::json!([
                {"path":["echo"],"input":7}, {"path":["a","b.c"]}
            ])
        );
    }
}
