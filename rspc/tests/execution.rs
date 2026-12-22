#![allow(clippy::unwrap_used, clippy::panic)]

use futures_executor::block_on;
use futures_util::stream;
use rspc::{
    DynInput, Error, Procedure, ProcedureError, ProcedureKind, ResolverError, Router,
    middleware::Layer,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;

#[allow(dead_code)]
#[derive(Debug, Serialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    Forbidden,
    InvalidInput(String),
}

impl Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

#[derive(Deserialize, Type)]
struct AddInput {
    a: i32,
    b: i32,
}

#[test]
fn invalid_input_returns_deserialize_error_not_panic() {
    block_on(async {
        let (procedures, _) = Router::<()>::new()
            .procedure(
                "add",
                Procedure::builder::<AppError>()
                    .query(|_, input: AddInput| async move { Ok(input.a + input.b) }),
            )
            .build()
            .unwrap();

        let proc = procedures.get("add").unwrap();

        // Valid input succeeds
        let mut s = proc.exec_with_deserializer((), json!({ "a": 2, "b": 3 }));
        let val = s.next().await.unwrap().unwrap();
        let serialized = serde_json::to_value(val.as_serialize().unwrap()).unwrap();
        assert_eq!(serialized, json!(5));
        assert!(s.next().await.is_none());

        // Wrong field type returns Deserialize error (not Unwind / panic)
        let mut s = proc.exec_with_deserializer((), json!({ "a": "not-a-number", "b": 3 }));
        let err = s.next().await.unwrap().unwrap_err();
        assert!(
            matches!(err, ProcedureError::Deserialize(_)),
            "expected Deserialize error, got {err:?}"
        );
        assert!(s.next().await.is_none());

        // Missing field returns Deserialize error
        let mut s = proc.exec_with_deserializer((), json!({ "a": 1 }));
        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Deserialize(_)));
        assert!(s.next().await.is_none());

        // Passing a DynInput::new_value to a serde-deserialized procedure returns Deserialize error
        let mut s = proc.exec((), DynInput::new_value(99u32));
        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Deserialize(_)));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn domain_error_and_middleware_and_subscription_execution() {
    block_on(async {
        let auth = Layer::<bool, String, (), AppError>::try_transform(
            |is_authed, input: i32, next| async move {
                if !is_authed {
                    return Err(AppError::Forbidden.into());
                }
                next.exec("alice".to_string(), input * 2).await
            },
        );

        let (procedures, _) = Router::<bool>::new()
            .procedure(
                "double",
                Procedure::builder::<AppError>().with(auth).query(
                    |user: String, n: i32| async move {
                        assert_eq!(user, "alice");
                        Ok(n)
                    },
                ),
            )
            .procedure(
                "ticks",
                Procedure::builder::<AppError>().subscription(|_, count: u32| async move {
                    Ok(stream::iter((0..count).map(Ok::<_, AppError>)))
                }),
            )
            .procedure(
                "panicky",
                Procedure::builder::<AppError>().query(|_, _: ()| async move {
                    panic!("unexpected resolver panic");
                    #[allow(unreachable_code)]
                    Ok(())
                }),
            )
            .build()
            .unwrap();

        // Middleware allows authorized request and transforms input
        let mut s = procedures
            .get("double")
            .unwrap()
            .exec_with_deserializer(true, json!(21));
        let out =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        assert_eq!(out, json!(42));

        // Middleware rejects unauthorized request with its own typed error
        let mut s = procedures
            .get("double")
            .unwrap()
            .exec_with_deserializer(false, json!(21));
        let err = s.next().await.unwrap().unwrap_err();
        match err {
            ProcedureError::Middleware(r) => {
                assert_eq!(
                    serde_json::to_value(r.value()).unwrap(),
                    json!({ "code": "Forbidden" })
                );
            }
            other => panic!("expected Middleware error, got {other:?}"),
        }

        // Subscription yields all items in order then terminates
        let mut s = procedures
            .get("ticks")
            .unwrap()
            .exec_with_deserializer(true, json!(3));
        let mut collected = Vec::new();
        while let Some(item) = s.next().await {
            let v = serde_json::to_value(item.unwrap().as_serialize().unwrap()).unwrap();
            collected.push(v);
        }
        assert_eq!(collected, vec![json!(0), json!(1), json!(2)]);

        // Panic inside resolver yields ProcedureError::Unwind cleanly
        let mut s = procedures
            .get("panicky")
            .unwrap()
            .exec_with_deserializer(true, Value::Null);
        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Unwind(_)));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn procedure_meta_key_kind_and_immediate_error_work_across_nesting() {
    use std::sync::{Arc, Mutex};

    let setup_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let mw_seen = Arc::new(Mutex::new(Vec::<String>::new()));

    let setup_seen_clone = setup_seen.clone();
    let mw_seen_clone = mw_seen.clone();

    let mw = Layer::<()>::transform(move |ctx, input: AddInput, next| {
        let mw_seen = mw_seen_clone.clone();
        async move {
            mw_seen.lock().unwrap().push(next.meta().name().to_string());
            next.exec(ctx, input).await
        }
    })
    .setup(move |_state, meta| {
        setup_seen_clone
            .lock()
            .unwrap()
            .push(meta.name().to_string());
    });

    let users = Router::<()>::new()
        .procedure(
            "add",
            Procedure::builder::<AppError>()
                .with(mw)
                .query(|_, input: AddInput| async move { Ok(input.a + input.b) }),
        )
        .procedure(
            "create",
            Procedure::builder::<AppError>().mutation(|_, _: ()| async move { Ok(()) }),
        )
        .procedure(
            "stream",
            Procedure::builder::<AppError>().subscription(|_, _: AddInput| async move {
                Ok(stream::empty::<Result<i32, AppError>>())
            }),
        );

    let (procedures, _) = Router::new().nest("users", users).build().unwrap();

    assert_eq!(*setup_seen.lock().unwrap(), vec!["users.add".to_string()]);
    assert_eq!(
        procedures.get("users.add").unwrap().kind(),
        ProcedureKind::Query
    );
    assert_eq!(
        procedures.get("users.create").unwrap().kind(),
        ProcedureKind::Mutation
    );
    assert_eq!(
        procedures.get("users.stream").unwrap().kind(),
        ProcedureKind::Subscription
    );

    // Invalid input on subscription produces a setup-phase Deserialize error on first poll
    let mut bad_sub = procedures
        .get("users.stream")
        .unwrap()
        .exec_with_deserializer((), json!({ "a": "oops" }));
    assert!(bad_sub.take_immediate_error().is_none());
    block_on(async {
        assert!(matches!(
            bad_sub.next().await,
            Some(Err(ProcedureError::Deserialize(_)))
        ));
    });

    // Valid call records final nested key in middleware meta
    block_on(async {
        let mut s = procedures
            .get("users.add")
            .unwrap()
            .exec_with_deserializer((), json!({ "a": 4, "b": 6 }));
        let v =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        assert_eq!(v, json!(10));
    });
    assert_eq!(*mw_seen.lock().unwrap(), vec!["users.add".to_string()]);
}

#[test]
fn context_layers_reject_before_deserializing_and_forward_bad_input() {
    use rspc::{TestCaller, TestError, middleware::DownstreamErrorKind};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DECODES: AtomicUsize = AtomicUsize::new(0);
    #[derive(Type, Deserialize)]
    struct Fields {
        offset: usize,
    }
    #[derive(Type)]
    struct Search(Fields);
    impl<'de> Deserialize<'de> for Search {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            DECODES.fetch_add(1, Ordering::SeqCst);
            Fields::deserialize(de).map(Self)
        }
    }

    #[derive(Serialize, Type)]
    struct Denied;
    impl Error for Denied {
        fn http_status(&self) -> u16 {
            401
        }
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::from_value("sign in").into()
        }
    }
    async fn auth(allowed: bool) -> Result<(), Denied> {
        allowed.then_some(()).ok_or(Denied)
    }
    async fn search(_: (), Search(input): Search) -> Result<usize, String> {
        Ok(input.offset)
    }
    fn observe() -> Layer<bool> {
        Layer::around(|ctx, _, _, next| async move {
            let result = next.exec(ctx).await;
            if let Err(error) = &result {
                let expected = if ctx {
                    (DownstreamErrorKind::BadInput, 400)
                } else {
                    (DownstreamErrorKind::Middleware, 401)
                };
                assert_eq!((error.kind(), error.status()), expected);
            }
            Ok(result?)
        })
    }

    let auth_layer = || Layer::map(|ctx, ()| auth(ctx));
    let around = Layer::<bool, (), (), Denied>::around(|ctx, _, _, next| async move {
        auth(ctx).await?;
        Ok(next.exec(()).await?)
    });
    let local = Procedure::builder::<String>()
        .with(around)
        .with(Layer::validate(|_: &Search| Ok::<_, String>(())))
        .query(search);
    let events = Procedure::builder::<String>()
        .with(auth_layer())
        .subscription(|(), _: Search| async { Ok(stream::empty::<Result<usize, String>>()) });
    let group = Router::new()
        .query("read", |(), s: Search| search((), s))
        .with(auth);
    let caller = TestCaller::new(
        Router::new()
            .then(observe)
            .nest(
                "internal.users",
                Router::new().then(auth).query("search-v0", search),
            )
            .nest("group", group)
            .procedure(
                "route",
                rspc::query(|(), s: Search| search((), s)).with(auth_layer()),
            )
            .procedure("local", local)
            .procedure("stream", events),
    )
    .unwrap();

    let missing = json!({"query":"test","limit":5});
    let keys = ["internal.users.search-v0", "group.read", "route", "local"];
    let read = |allowed, key, input: &Value| {
        block_on(caller.query_by_key::<_, usize, String>(allowed, key, input))
    };
    let subscribe = |allowed| {
        block_on(caller.subscription_by_key::<_, usize, String>(allowed, "stream", &missing))
    };
    for key in keys {
        for input in [&missing, &json!({"offset":false}), &json!({"offset":1})] {
            assert!(matches!(
                read(false, key, input),
                Err(TestError::Middleware { status: 401, .. })
            ));
        }
    }
    assert!(matches!(
        subscribe(false),
        Err(TestError::Middleware { status: 401, .. })
    ));
    assert_eq!(DECODES.load(Ordering::SeqCst), 0);
    for key in keys {
        assert!(matches!(read(true, key, &missing),
            Err(TestError::BadInput(message)) if message.contains("missing field `offset`")
        ));
    }
    assert!(matches!(subscribe(true), Err(TestError::BadInput(_))));
    assert_eq!(DECODES.load(Ordering::SeqCst), keys.len() + 1);
}

#[test]
fn rejects_context_checks_inside_typed_transforms_and_refines_nested_scopes() {
    use rspc::{FreshnessScope, TestCaller};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let bad_order = Router::new().procedure(
        "read",
        Procedure::builder::<String>()
            .with(Layer::validate(|_: &u32| Ok::<_, String>(())))
            .with(Layer::<()>::map(|(), ()| async { Ok(()) }))
            .query(|(), id: u32| async move { Ok(id) }),
    );
    assert!(matches!(
        bad_order.build().unwrap_err().as_slice(),
        [rspc::RouterBuildError::InvalidMiddleware { .. }]
    ));

    let outer_calls = Arc::new(AtomicUsize::new(0));
    let outer_seen = Arc::clone(&outer_calls);
    let refined = TestCaller::new(
        Router::<()>::new()
            .freshness(rspc::Freshness::stateless())
            .freshness_scope(move |_| {
                outer_seen.fetch_add(1, Ordering::SeqCst);
                Some(FreshnessScope::new("outer").unwrap())
            })
            .nest(
                "inner",
                Router::new()
                    .freshness_scope(|_| None)
                    .query("read", |()| async { Ok::<_, String>(()) }),
            ),
    )
    .unwrap();
    let res =
        block_on(refined.query_by_key_fresh::<_, (), String>((), "inner.read", &(), None, &[]))
            .unwrap();
    let rspc::testing::QueryFreshResult::Data { fresh, .. } = res else {
        panic!("expected data");
    };
    assert_eq!(fresh.unwrap().scope, None);
    assert_eq!(outer_calls.load(Ordering::SeqCst), 0);
}
