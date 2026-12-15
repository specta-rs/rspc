use futures_util::stream;
use rspc::{
    InvalidationError, Mutation, Procedure, ProcedureExt, Query, Router, RouterBuildError,
    Subscription, TestCaller, TestError,
};
use serde::Deserialize;

fn get() -> Query<u32, u32, u32, String> {
    Procedure::builder::<String>().query(|ctx: u32, id: u32| async move { Ok(ctx + id) })
}
fn other() -> Query<u32, u32, u32, String> {
    Procedure::builder::<String>().query(|ctx: u32, id: u32| async move { Ok(ctx * id) })
}
fn ticks() -> Subscription<u32, u32, u32, String> {
    Procedure::builder::<String>().subscription(|_, count: u32| async move {
        Ok(stream::iter((0..count).map(Ok::<_, String>)))
    })
}

fn edit() -> Mutation<u32, u32, u32, String> {
    Procedure::builder::<String>().mutation_with_invalidation(|_, id: u32, changes| async move {
        changes.invalidate(get.at(id)).unwrap();
        changes.invalidate(get.at(id)).unwrap();
        changes.invalidate(other.at(id)).unwrap();
        changes.invalidate_all(other.reference()).unwrap();
        changes.invalidate(other.at(id + 1)).unwrap();
        Ok(id)
    })
}

#[test]
fn named_factories_resolve_per_router_and_only_run_at_registration() {
    fn never() -> Query<u32, u32, u32, String> {
        panic!("binding a call must not construct its procedure")
    }
    let router = Router::new()
        .nest(
            "posts",
            Router::new().register("get", get).register("edit", edit),
        )
        .merge(
            Router::new()
                .register("other", other)
                .register("ticks", ticks),
        );
    let caller = TestCaller::new(router).unwrap();
    let second = TestCaller::new(Router::new().register("alias", get)).unwrap();
    assert_eq!(
        get.reference().key(caller.procedures().state()),
        Some("posts.get")
    );
    assert_eq!(
        get.reference().key(second.procedures().state()),
        Some("alias")
    );
    futures_executor::block_on(async {
        assert_eq!(caller.call(3, get.at(4)).await.unwrap(), 7);
        assert_eq!(caller.call(3, other.at(4)).await.unwrap(), 12);
        assert_eq!(caller.call(3, edit.at(4)).await.unwrap(), 4);
        assert_eq!(caller.collect(3, ticks.at(3)).await.unwrap(), vec![0, 1, 2]);
        assert!(matches!(
            caller.call(3, never.at(4)).await,
            Err(TestError::NotFound(_))
        ));
    });
}

#[test]
fn ambiguous_mounts_fail_before_setup() {
    let child = || Router::new().register("get", get);
    let errors = Router::new()
        .nest("admin", child())
        .nest("public", child())
        .setup(|_| panic!("setup should not run"))
        .build()
        .unwrap_err();
    assert!(matches!(
        &errors[..],
        [RouterBuildError::DuplicateFactory { .. }]
    ));
    assert!(errors[0].to_string().contains("admin.get"));
    assert!(errors[0].to_string().contains("public.get"));
}

#[test]
fn hints_are_typed_deduplicated_and_isolated_between_calls() {
    let (procedures, _) = Router::new()
        .register("edit", edit)
        .register("literal.dot", other)
        .nest("posts", Router::new().register("read", get))
        .build()
        .unwrap();
    let procedures = &procedures;
    let invoke = |id: u32| async move {
        let mut stream = procedures["edit"].exec_with_deserializer(0, serde_json::Value::from(id));
        let queue = stream.take_invalidations().unwrap();
        assert!(queue.take().is_empty());
        assert!(stream.next().await.unwrap().is_ok());
        assert!(stream.next().await.is_none());
        assert_eq!(
            serde_json::to_value(queue.take()).unwrap(),
            serde_json::json!([
                {"path":["posts","read"],"input":id},
                {"path":["literal.dot"]}
            ])
        );
    };
    futures_executor::block_on(futures_util::future::join(invoke(1), invoke(2)));
}

#[test]
fn missing_target_is_fallible_and_whole_query_does_not_require_serialize() {
    #[derive(Deserialize, specta::Type)]
    struct Input {
        id: u32,
    }
    fn read() -> Query<u32, Input, u32, String> {
        Procedure::builder::<String>().query(|_, input: Input| async move { Ok(input.id) })
    }
    let caller = TestCaller::new(Router::new().register("read", read).procedure(
        "write",
        Procedure::builder::<String>().mutation_with_invalidation(
            |_, (): (), changes| async move {
                changes.invalidate_all(read.reference()).unwrap();
                assert!(matches!(
                    changes.invalidate(get.at(1)),
                    Err(InvalidationError::Unregistered(_))
                ));
                Ok(())
            },
        ),
    ))
    .unwrap();
    futures_executor::block_on(caller.mutation::<_, (), String>(0, "write", &())).unwrap();
}

#[test]
fn different_middleware_contexts_use_the_public_query_input() {
    use rspc::middleware::Middleware;

    struct Viewer(u32);
    struct Editor(u32);

    fn read() -> Query<u32, (u32, String), u32, String> {
        Procedure::builder::<String>()
            .with(Middleware::new(
                |ctx: u32, input: (u32, String), next| async move {
                    next.exec(Viewer(ctx), input.0).await
                },
            ))
            .query(|viewer: Viewer, id: u32| async move { Ok(viewer.0 + id) })
    }

    fn write() -> Mutation<u32, u32, (), String> {
        Procedure::builder::<String>()
            .with(Middleware::new(|ctx: u32, id: u32, next| async move {
                next.exec(Editor(ctx), id).await
            }))
            .mutation_with_invalidation(|editor: Editor, id, changes| async move {
                changes
                    .invalidate(read.at((id, editor.0.to_string())))
                    .map_err(|e| e.to_string())
            })
    }

    let caller = TestCaller::new(
        Router::new()
            .register("read", read)
            .register("write", write),
    )
    .unwrap();
    futures_executor::block_on(async {
        let ((), hints) = caller
            .call_with_invalidations(3, write.at(42), &[])
            .await
            .unwrap();
        assert_eq!(hints[0].input, Some(serde_json::json!([42, "3"])));
        assert_eq!(caller.call(3, read.at((42, "3".into()))).await.unwrap(), 45);
    });
}

#[test]
fn registered_paths_cannot_be_overwritten_on_a_clone() {
    let (procedures, _) = Router::new()
        .register("read", get)
        .register("other", other)
        .build()
        .unwrap();
    let mut copy = procedures.clone();
    assert!(!copy.insert("read".into(), procedures["other"].clone()));
    let caller = TestCaller::from_procedures(copy);
    assert_eq!(
        futures_executor::block_on(caller.call(3, get.at(4))).unwrap(),
        7
    );
}

#[test]
fn declared_targets_are_checked_before_setup() {
    fn save() -> Mutation<u32, (), (), String> {
        Procedure::builder::<String>()
            .mutation(|_, ()| async { Ok(()) })
            .invalidates_all(get)
    }
    let errors = Router::new()
        .nest("admin", Router::new().register("save", save))
        .setup(|_| panic!("setup must not run"))
        .build()
        .unwrap_err();
    assert!(matches!(
        &errors[..],
        [RouterBuildError::UnregisteredInvalidationTarget { .. }]
    ));
    assert!(errors[0].to_string().contains("admin.save"));
    assert!(errors[0].to_string().contains("::get"));
}

#[test]
fn successful_mutations_emit_declared_families_once_per_call() {
    fn save() -> Mutation<u32, (), (), String> {
        Procedure::builder::<String>()
            .mutation(|_, ()| async { Ok(()) })
            .invalidates_all(get)
            .invalidates_all(other)
            .invalidates_all(get)
    }
    let caller = TestCaller::new(
        Router::new()
            .register("save", save)
            .nest("items", Router::new().register("read", get))
            .merge(Router::new().register("literal.dot", other)),
    )
    .unwrap();
    futures_executor::block_on(async {
        for _ in 0..2 {
            let ((), hints) = caller
                .call_with_invalidations(3, save.at(()), &[])
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(hints).unwrap(),
                serde_json::json!([
                    {"path":["items","read"]}, {"path":["literal.dot"]}
                ])
            );
        }
    });
}
