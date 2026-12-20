use futures_util::stream;
use rspc::{
    Mutation, Procedure, ProcedureExt, Query, Router, RouterBuildError, Subscription, Tag,
    TestCaller, TestError,
};

#[derive(Tag)]
enum RefTag {
    Item(u32),
    Other,
    Scoped(u32, String),
}

fn get() -> Query<u32, u32, u32, String> {
    Procedure::builder::<String>().query_with_deps(|ctx: u32, id: u32, deps| async move {
        deps.read(RefTag::Item(id));
        Ok(ctx + id)
    })
}
fn other() -> Query<u32, u32, u32, String> {
    Procedure::builder::<String>()
        .query(|ctx: u32, id: u32| async move { Ok(ctx * id) })
        .reads([RefTag::Other])
}
fn ticks() -> Subscription<u32, u32, u32, String> {
    Procedure::builder::<String>().subscription(|_, count: u32| async move {
        Ok(stream::iter((0..count).map(Ok::<_, String>)))
    })
}

fn edit() -> Mutation<u32, u32, u32, String> {
    Procedure::builder::<String>().mutation_with_deps(|_, id: u32, deps| async move {
        deps.write(RefTag::Item(id));
        deps.write(RefTag::Item(id));
        deps.write(RefTag::Other);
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
fn deps_are_typed_deduplicated_and_isolated_between_calls() {
    let caller = TestCaller::new(
        Router::new()
            .register("edit", edit)
            .register("literal.dot", other)
            .nest("posts", Router::new().register("read", get)),
    )
    .unwrap();
    let caller = &caller;
    let invoke = |id: u32| async move {
        let res = caller.mutation_fresh(0, edit, id).await.unwrap();
        assert_eq!(res.data, id);
        let mut tags = res.change.unwrap().tags;
        tags.sort();
        assert_eq!(
            tags,
            vec![format!("RefTag/Item/{id}"), "RefTag/Other".into()]
        );
    };
    futures_executor::block_on(futures_util::future::join(invoke(1), invoke(2)));
}

#[test]
fn different_middleware_contexts_share_typed_tags() {
    use rspc::middleware::Layer;

    struct Viewer(u32);
    struct Editor(u32);

    fn read() -> Query<u32, (u32, String), u32, String> {
        Procedure::builder::<String>()
            .with(Layer::transform(
                |ctx: u32, input: (u32, String), next| async move {
                    next.exec(Viewer(ctx), input.0).await
                },
            ))
            .query(|viewer: Viewer, id: u32| async move { Ok(viewer.0 + id) })
    }

    fn write() -> Mutation<u32, u32, (), String> {
        Procedure::builder::<String>()
            .with(Layer::transform(|ctx: u32, id: u32, next| async move {
                next.exec(Editor(ctx), id).await
            }))
            .mutation_with_deps(|editor: Editor, id, deps| async move {
                deps.write(RefTag::Scoped(id, editor.0.to_string()));
                Ok(())
            })
    }

    let caller = TestCaller::new(
        Router::new()
            .register("read", read)
            .register("write", write),
    )
    .unwrap();
    futures_executor::block_on(async {
        let res = caller.mutation_fresh(3, write, 42).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["RefTag/Scoped/42/3"]);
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
fn successful_mutations_emit_declared_tags_once_per_call() {
    fn save() -> Mutation<u32, (), (), String> {
        Procedure::builder::<String>()
            .mutation(|_, ()| async { Ok(()) })
            .writes([RefTag::Other, RefTag::Item(1), RefTag::Other])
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
            let res = caller.mutation_fresh(3, save, ()).await.unwrap();
            let mut tags = res.change.unwrap().tags;
            tags.sort();
            assert_eq!(tags, ["RefTag/Item/1", "RefTag/Other"]);
        }
    });
}
