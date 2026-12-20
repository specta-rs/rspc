#![allow(clippy::unwrap_used)]

use rspc::{Deps, Router, RouterBuildError, Tag, TestCaller, TestError, mutation, query};

#[derive(Tag)]
enum RegTag {
    Echo(u32),
    List,
    Find(u32),
    Number,
}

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

async fn touch(_: Db, n: u32, deps: Deps) -> Result<(), String> {
    deps.write(RegTag::Echo(n));
    Ok(())
}

#[test]
fn query_and_mutation_refs_stay_distinct_when_one_function_has_both_roles() {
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
        let res = caller.mutation_fresh(db, touch, 4).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["RegTag/Echo/4"]);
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
    });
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
    async fn reset(_: Db, deps: Deps) -> Result<(), String> {
        deps.write(RegTag::List);
        Ok(())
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
        assert!(
            caller
                .mutation_fresh(db, clear, ())
                .await
                .unwrap()
                .change
                .is_none()
        );
        assert_eq!(
            caller
                .mutation_fresh(db, reset, ())
                .await
                .unwrap()
                .change
                .unwrap()
                .tags,
            ["RegTag/List"]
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

    async fn save(_: u32, id: u32, deps: Deps) -> Result<(), String> {
        deps.write(RegTag::Find(id));
        Ok(())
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
        let res = caller.mutation_fresh(4, save, 3).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["RegTag/Find/3"]);
    });
}

#[test]
fn generic_instances_and_static_writes_resolve_independently() {
    async fn first<T>(_: (), n: T) -> Result<T, String> {
        Ok(n)
    }
    async fn save(_: ()) -> Result<(), String> {
        Ok(())
    }
    let caller = TestCaller::new(
        Router::new()
            .procedure("number", query(first::<u32>).reads([RegTag::Number]))
            .query("text", first::<String>)
            .procedure(
                "save",
                mutation(save)
                    .writes([RegTag::Number])
                    .single_flight(true)
                    .max_concurrent_mutations(Some(2)),
            ),
    )
    .unwrap();
    futures_executor::block_on(async {
        assert_eq!(caller.query((), first::<u32>, 9).await.unwrap(), 9);
        assert_eq!(
            caller
                .query((), first::<String>, "hi".into())
                .await
                .unwrap(),
            "hi"
        );
        let res = caller.mutation_fresh((), save, ()).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["RegTag/Number"]);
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
            Procedure::builder::<String>().mutation_with_deps(touch),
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
