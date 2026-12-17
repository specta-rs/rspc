#![allow(clippy::unwrap_used)]

use std::time::Duration;

use rspc::{Invalidator, Router, TestCaller, TestError, middleware::Layer, mutation, query};

struct Request(bool);
struct User(u32);

async fn authenticate(ctx: Request) -> Result<User, String> {
    ctx.0.then_some(User(3)).ok_or_else(|| "denied".to_owned())
}

fn double() -> Layer<User> {
    Layer::map(|user: User, ()| async move { Ok(User(user.0 * 2)) }).setup(|state, meta| {
        state
            .get_mut_or_init(Vec::<String>::new)
            .push(meta.name().to_owned());
    })
}

fn increment() -> Layer<User> {
    Layer::map(|user: User, ()| async move { Ok(User(user.0 + 1)) })
}

fn authed() -> Router<Request, User> {
    Router::new()
        .then(authenticate)
        .then(double)
        .timeout(Some(Duration::from_secs(3)))
}

fn incremented() -> Router<Request, User> {
    authed().then(increment)
}

async fn read(ctx: User, id: u32) -> Result<u32, String> {
    Ok(ctx.0 + id)
}

async fn update(ctx: User, id: u32, changes: Invalidator) -> Result<u32, String> {
    changes.invalidate(read, id).map_err(|e| e.to_string())?;
    Ok(ctx.0)
}

async fn events(
    ctx: User,
) -> Result<impl futures_util::Stream<Item = Result<u32, String>>, String> {
    Ok(futures_util::stream::once(async move { Ok(ctx.0) }))
}

#[test]
fn router_functions_keep_order_policies_and_typed_references() {
    async fn health(_: Request) -> Result<(), String> {
        Ok(())
    }
    let line = line!() + 1;
    let reads = authed().query("read", read).subscription("events", events);
    let writes = incremented()
        .mutation("update", update)
        .procedure("current", query(read_current).timeout(None));
    let (procedures, types) = Router::new()
        .query("health", health)
        .nest("items", reads)
        .merge(writes)
        .build()
        .unwrap();
    assert_eq!(
        procedures.state().get::<Vec<String>>().unwrap(),
        &["current", "items.events", "items.read", "update"]
    );
    let info = types
        .procedures()
        .into_iter()
        .find(|p| p.key == "items.read")
        .unwrap();
    assert_eq!(info.location.line(), line);
    assert_eq!(info.middleware_errors.len(), 1);
    assert_eq!(
        procedures["update"].policy().timeout,
        Some(Some(Duration::from_secs(3)))
    );
    assert_eq!(procedures["current"].policy().timeout, Some(None));
    assert_eq!(procedures["health"].policy().timeout, None);
    let caller = TestCaller::from_procedures(procedures);
    futures_executor::block_on(async {
        assert_eq!(caller.query(Request(true), read, 10).await.unwrap(), 16);
        assert!(matches!(
            caller.query(Request(false), read, 1).await,
            Err(TestError::Middleware { .. })
        ));
        assert_eq!(
            caller
                .subscription(Request(true), events, ())
                .await
                .unwrap(),
            [6]
        );
        let (value, hints) = caller
            .call_with_invalidations(Request(true), mutation(update).at(5), &[])
            .await
            .unwrap();
        assert_eq!(value, 7);
        assert_eq!(hints[0].path, ["items", "read"]);
        assert_eq!(
            caller.query(Request(true), read_current, ()).await.unwrap(),
            7
        );
    });
}

async fn read_current(ctx: User) -> Result<u32, String> {
    Ok(ctx.0)
}

#[test]
fn same_context_layer_wraps_every_registration_once() {
    fn counted() -> Layer<u32> {
        Layer::map(|ctx: u32, ()| async move { Ok(ctx + 1) })
    }
    fn named() -> rspc::Query<u32, (), u32, String> {
        rspc::Procedure::builder().query(|ctx, ()| async move { Ok(ctx) })
    }
    async fn echo(ctx: u32) -> Result<u32, String> {
        Ok(ctx)
    }

    let group = Router::new()
        .then(counted)
        .register("named", named)
        .query("echo", echo)
        .procedure("write", mutation(echo).invalidates_all(named));
    let caller = TestCaller::new(group).unwrap();
    futures_executor::block_on(async {
        assert_eq!(caller.query(1, named, ()).await.unwrap(), 2);
        assert_eq!(caller.query(1, echo, ()).await.unwrap(), 2);
        let (value, hints) = caller
            .call_with_invalidations(1, mutation(echo).at(()), &[])
            .await
            .unwrap();
        assert_eq!(value, 2);
        assert_eq!(hints[0].path, ["named"]);
    });
}

#[test]
fn nested_and_merged_routes_inherit_layers_and_keep_their_defaults() {
    let reads = Router::new().query("read", read).response_limit(Some(32));
    let current = Router::new().query("current", read_current);
    let group = Router::new()
        .then(authenticate)
        .then(double)
        .nest("items", reads)
        .merge(current)
        .response_limit(Some(64));
    let caller = TestCaller::new(group).unwrap();
    assert_eq!(
        caller.procedures()["items.read"].policy().response_limit,
        Some(Some(32))
    );
    assert_eq!(
        caller.procedures()["current"].policy().response_limit,
        Some(Some(64))
    );
    futures_executor::block_on(async {
        assert_eq!(caller.query(Request(true), read, 1).await.unwrap(), 7);
        assert!(matches!(
            caller.query(Request(false), read_current, ()).await,
            Err(TestError::Middleware { .. })
        ));
    });
}

#[test]
fn inline_chains_can_be_extended_and_reused() {
    let login = || Router::new().then(authenticate);
    let extended = login().then(double);
    let a = login().query("read", read);
    let b = extended.query("current", read_current);
    let caller = TestCaller::new(Router::new().merge(a).nest("more", b)).unwrap();
    futures_executor::block_on(async {
        assert_eq!(caller.query(Request(true), read, 1).await.unwrap(), 4);
        assert_eq!(
            caller.query(Request(true), read_current, ()).await.unwrap(),
            6
        );
    });
}

#[test]
fn subrouter_defaults_infer_the_inner_context() {
    let group: Router<Request, User> = authed()
        .merge(Default::default())
        .nest("empty", Default::default());
    let router = Router::new().merge(group).merge(Default::default());
    assert!(router.build().unwrap().0.is_empty());
}

#[test]
fn conditional_merges_keep_the_context_from_async_and_factory_layers() {
    fn user_id() -> Layer<User, u32> {
        Layer::map(|user: User, ()| async move { Ok(user.0) })
    }

    fn identified() -> Router<Request, u32> {
        authed().then(user_id)
    }

    async fn id(ctx: u32) -> Result<u32, String> {
        Ok(ctx)
    }

    fn routes(include_write: bool) -> Router<Request, u32> {
        let mut group = identified().procedure("id", query(id));
        if include_write {
            group = group.merge(Router::new().mutation("write", id));
        }
        group
    }

    for enabled in [false, true] {
        let caller = TestCaller::new(routes(enabled)).unwrap();
        futures_executor::block_on(async {
            assert_eq!(caller.query(Request(true), id, ()).await.unwrap(), 6);
            let write = caller.mutation(Request(true), id, ()).await;
            if enabled {
                assert_eq!(write.unwrap(), 6);
                assert!(matches!(
                    caller.mutation(Request(false), id, ()).await,
                    Err(TestError::Middleware { .. })
                ));
            } else {
                assert!(matches!(write, Err(TestError::NotFound(_))));
            }
        });
    }
}

#[test]
fn empty_group_can_set_policy_and_setup_before_optional_registration() {
    fn routes(enabled: bool) -> Router<Request, User> {
        let mut group = authed()
            .setup(|state| *state.get_mut_or_init(|| 0u32) += 1)
            .max_concurrent_mutations(Some(2))
            .merge(Router::new())
            .then(increment);
        if enabled {
            group = group.merge(Router::new().mutation("write", read_current));
        }
        group
    }

    let (empty, _) = routes(false).build().unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.state().get::<u32>(), Some(&1));

    let (mounted, _) = routes(true).build().unwrap();
    assert_eq!(mounted.state().get::<u32>(), Some(&1));
    assert!(matches!(
        &mounted["write"].policy().max_concurrent_mutations,
        rspc_procedure::ConcurrencyLimit::Limited(limit) if limit.limit() == 2
    ));
}

#[test]
fn local_factories_can_share_runtime_state_across_groups() {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    let counter = Arc::new(AtomicU32::new(0));
    let counted = || {
        let counter = counter.clone();
        authed().then(move |ctx: User| {
            let count = counter.fetch_add(1, Ordering::Relaxed);
            async move { Ok::<_, String>(User(ctx.0 + count)) }
        })
    };
    let group = counted().query("current", read_current);
    let caller = TestCaller::new(
        Router::new()
            .merge(group)
            .merge(counted().query("read", read)),
    )
    .unwrap();
    futures_executor::block_on(async {
        assert_eq!(
            caller.query(Request(true), read_current, ()).await.unwrap(),
            6
        );
        assert_eq!(caller.query(Request(true), read, 0).await.unwrap(), 7);
    });
}

#[test]
fn late_layers_fail_compilation_and_build_even_for_same_context_routes() {
    let registration = line!() + 1;
    let group = Router::new().query("read", read);
    let line = line!() + 1;
    let group = group.then(double);
    let errors = Router::new().nest("private", group).compile().unwrap_err();
    assert!(matches!(
        errors.as_slice(),
        [rspc::RouterBuildError::LateLayer { path, registered, location }]
            if path == &["private", "read"] && registered.line() == registration && location.line() == line
    ));

    let already_mounted = authed().merge(Router::new().query("read", read));
    let errors = already_mounted.then(increment).build().unwrap_err();
    assert!(matches!(
        errors.as_slice(),
        [rspc::RouterBuildError::LateLayer { .. }]
    ));
}

#[test]
fn with_wraps_an_existing_group_with_async_middleware() {
    let group = Router::new()
        .then(double)
        .query("read", read)
        .with(authenticate);
    let caller = TestCaller::new(group).unwrap();
    futures_executor::block_on(async {
        assert_eq!(caller.query(Request(true), read, 1).await.unwrap(), 7);
        assert!(matches!(
            caller.query(Request(false), read, 1).await,
            Err(TestError::Middleware { .. })
        ));
    });
}

#[test]
fn async_closures_share_non_clone_state_across_registrations() {
    use std::sync::atomic::{AtomicU32, Ordering};
    fn trace<C: Send + 'static>() -> Layer<C> {
        Layer::map(|ctx, ()| async move { Ok(ctx) })
    }

    let counter = AtomicU32::new(0);
    let group = Router::new()
        .then(trace)
        .then(move |ctx: User| {
            let count = counter.fetch_add(1, Ordering::Relaxed);
            async move { Ok::<_, String>(User(ctx.0 + count)) }
        })
        .query("current", read_current)
        .query("read", read);
    let caller = TestCaller::new(group).unwrap();
    futures_executor::block_on(async {
        assert_eq!(caller.query(User(3), read_current, ()).await.unwrap(), 3);
        assert_eq!(caller.query(User(3), read, 0).await.unwrap(), 4);
    });
}
