use futures_util::stream;
use rspc::{
    Procedure, ProcedureError, ProcedureKind, ResolverError, Router, TestCaller, TestError,
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    EmptyName,
    Failed(String),
}

impl rspc::Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
struct CreateUser {
    name: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
struct User {
    id: u32,
    name: String,
}

#[test]
fn test_caller_covers_queries_mutations_subscriptions_and_all_error_variants() {
    let users = Router::<u32>::new()
        .procedure(
            "get",
            Procedure::builder::<AppError>().query(|tenant_id: u32, id: u32| async move {
                Ok(User {
                    id: id + tenant_id,
                    name: "Ada".into(),
                })
            }),
        )
        .procedure(
            "create",
            Procedure::builder::<AppError>().mutation(|_, input: CreateUser| async move {
                if input.name.is_empty() {
                    return Err(AppError::EmptyName);
                }
                Ok(User {
                    id: 7,
                    name: input.name,
                })
            }),
        );

    let router = Router::<u32>::new()
        .nest("users", users)
        .procedure(
            "events.ticks",
            Procedure::builder::<AppError>().subscription(|_, count: u32| async move {
                Ok(stream::iter((0..count).map(Ok::<_, AppError>)))
            }),
        )
        .procedure(
            "panic.boom",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                panic!("test_panic_detail");
                #[allow(unreachable_code)]
                Ok(())
            }),
        )
        .procedure(
            "stream.two",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Ok(rspc::Stream(stream::iter(vec![
                    Ok::<_, AppError>(1u32),
                    Ok(2u32),
                ])))
            }),
        );

    let (procs, types) = router.build().unwrap();

    // Verify public `Types::procedures()` introspection metadata including source locations.
    let infos = types.procedures();
    let keys: Vec<&str> = infos.iter().map(|p| p.key.as_ref()).collect();
    assert_eq!(
        keys,
        vec![
            "events.ticks",
            "panic.boom",
            "stream.two",
            "users.create",
            "users.get"
        ]
    );
    assert!(infos
        .iter()
        .all(|p| p.location.file().ends_with("testing.rs")));

    let caller = TestCaller::from_procedures(procs);

    futures_executor::block_on(async {
        let user: User = caller
            .query::<_, User, AppError>(100, "users.get", &42u32)
            .await
            .unwrap();
        assert_eq!(
            user,
            User {
                id: 142,
                name: "Ada".into()
            }
        );

        let created: User = caller
            .mutation::<_, User, AppError>(
                0,
                "users.create",
                &CreateUser {
                    name: "Grace".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(created.name, "Grace");

        let domain_err = caller
            .mutation::<_, User, AppError>(0, "users.create", &CreateUser { name: "".into() })
            .await
            .unwrap_err();
        assert!(matches!(domain_err, TestError::Domain(AppError::EmptyName)));

        let not_found = caller
            .query::<_, (), AppError>(0, "missing", &())
            .await
            .unwrap_err();
        assert!(matches!(not_found, TestError::NotFound(_)));

        let wrong_kind = caller
            .query::<_, User, AppError>(0, "users.create", &CreateUser { name: "x".into() })
            .await
            .unwrap_err();
        assert!(matches!(
            wrong_kind,
            TestError::WrongKind {
                expected: ProcedureKind::Query,
                actual: ProcedureKind::Mutation,
                ..
            }
        ));

        let bad_input = caller
            .query::<_, User, AppError>(0, "users.get", &"not-a-number")
            .await
            .unwrap_err();
        assert!(matches!(bad_input, TestError::BadInput(_)));

        let panic_err = caller
            .query::<_, (), AppError>(0, "panic.boom", &())
            .await
            .unwrap_err();
        match panic_err {
            TestError::Internal(msg) => assert!(msg.contains("test_panic_detail"), "{msg}"),
            other => panic!("expected Internal, got {other:?}"),
        }

        let res02_err = caller
            .query::<_, u32, AppError>(0, "stream.two", &())
            .await
            .unwrap_err();
        assert!(matches!(res02_err, TestError::Internal(_)));

        let ticks: Vec<u32> = caller
            .subscription::<_, u32, AppError>(0, "events.ticks", &4u32)
            .await
            .unwrap();
        assert_eq!(ticks, vec![0, 1, 2, 3]);
    });
}

#[test]
fn test_caller_enforces_limits_and_releases_permits_on_cancellation() {
    use futures_util::FutureExt;
    use std::{future::pending, time::Duration};
    let caller = TestCaller::new(
        Router::<()>::new()
            .procedure(
                "timeout",
                Procedure::<(), (), ()>::builder::<String>()
                    .query(|_, _| pending())
                    .timeout(Some(Duration::from_millis(5))),
            )
            .procedure(
                "big",
                Procedure::builder::<String>()
                    .query(|_, _: ()| async { Ok("too big") })
                    .response_limit(Some(4)),
            )
            .procedure(
                "write",
                Procedure::builder::<String>()
                    .mutation(|_, wait: bool| async move {
                        if wait {
                            pending::<()>().await
                        }
                        Ok(())
                    })
                    .max_concurrent_mutations(Some(1)),
            ),
    )
    .unwrap();
    futures_executor::block_on(async {
        assert!(matches!(
            caller.query::<_, (), String>((), "timeout", &()).await,
            Err(TestError::Timeout)
        ));
        assert!(matches!(
            caller.query::<_, String, String>((), "big", &()).await,
            Err(TestError::Internal(_))
        ));
        let mut first = Box::pin(caller.mutation::<_, (), String>((), "write", &true));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(matches!(
            caller.mutation::<_, (), String>((), "write", &false).await,
            Err(TestError::Unavailable)
        ));
        drop(first);
        caller
            .mutation::<_, (), String>((), "write", &false)
            .await
            .unwrap();
    });
}

#[test]
fn subscription_guards_survive_setup_and_drop_once_on_end_error_or_cancel() {
    use rspc::middleware::Layer;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct Guard(Arc<AtomicUsize>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let drops = Arc::new(AtomicUsize::new(0));
    let guard = drops.clone();
    let (procedures, _) = Router::<()>::new()
        .procedure(
            "events",
            Procedure::builder::<String>().subscription(|_, fail: bool| async move {
                let mut items = vec![Ok(1)];
                if fail {
                    items.push(Err("closed".to_owned()))
                }
                Ok(stream::iter(items))
            }),
        )
        .with(|| {
            let guard = guard.clone();
            Layer::<()>::around(move |ctx, _, _, next| {
                let guard = Guard(guard.clone());
                async move { Ok(next.exec(ctx).await?.hold(guard)) }
            })
        })
        .build()
        .unwrap();
    futures_executor::block_on(async {
        for (i, end) in [
            Some(rspc_protocol::Outcome::Done),
            Some(rspc_protocol::Outcome::Domain),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let stream = procedures
                .get("events")
                .unwrap()
                .exec_with_deserializer((), serde_json::json!(i == 1));
            let mut call = rspc_protocol::Call::new(stream, ProcedureKind::Subscription, None);
            assert_eq!(
                call.next_frame().await.unwrap().outcome,
                rspc_protocol::Outcome::Ok
            );
            assert_eq!(drops.load(Ordering::SeqCst), i);
            if let Some(outcome) = end {
                assert_eq!(call.next_frame().await.unwrap().outcome, outcome);
                assert!(call.next_frame().await.is_none());
            }
            drop(call);
            assert_eq!(drops.load(Ordering::SeqCst), i + 1);
        }
    });
}
