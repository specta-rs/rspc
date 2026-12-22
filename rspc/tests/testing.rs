use futures_util::stream::{self, FusedStream};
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
        );

    let (mut procs, types) = router.build().unwrap();
    // Only the low-level API can produce a malformed unary response.
    procs.insert(
        "stream.two".into(),
        rspc_procedure::Procedure::new(rspc::ProcedureKind::Query, |_, _| {
            rspc::ProcedureStream::from_stream(stream::iter([Ok(1u32), Ok(2)]))
        }),
    );

    // Verify public `Types::procedures()` introspection metadata including source locations.
    let infos = types.procedures();
    let keys: Vec<&str> = infos.iter().map(|p| p.key.as_ref()).collect();
    assert_eq!(
        keys,
        vec!["events.ticks", "panic.boom", "users.create", "users.get"]
    );
    assert!(
        infos
            .iter()
            .all(|p| p.location.file().ends_with("testing.rs"))
    );

    let caller = TestCaller::from_procedures(procs);

    futures_executor::block_on(async {
        let user: User = caller
            .query_by_key::<_, User, AppError>(100, "users.get", &42u32)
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
            .mutation_by_key::<_, User, AppError>(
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
            .mutation_by_key::<_, User, AppError>(
                0,
                "users.create",
                &CreateUser { name: "".into() },
            )
            .await
            .unwrap_err();
        assert!(matches!(domain_err, TestError::Domain(AppError::EmptyName)));

        let not_found = caller
            .query_by_key::<_, (), AppError>(0, "missing", &())
            .await
            .unwrap_err();
        assert!(matches!(not_found, TestError::NotFound(_)));

        let wrong_kind = caller
            .query_by_key::<_, User, AppError>(0, "users.create", &CreateUser { name: "x".into() })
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
            .query_by_key::<_, User, AppError>(0, "users.get", &"not-a-number")
            .await
            .unwrap_err();
        assert!(matches!(bad_input, TestError::BadInput(_)));

        let panic_err = caller
            .query_by_key::<_, (), AppError>(0, "panic.boom", &())
            .await
            .unwrap_err();
        match panic_err {
            TestError::Internal(msg) => assert!(msg.contains("test_panic_detail"), "{msg}"),
            other => panic!("expected Internal, got {other:?}"),
        }

        let res02_err = caller
            .query_by_key::<_, u32, AppError>(0, "stream.two", &())
            .await
            .unwrap_err();
        assert!(matches!(res02_err, TestError::Internal(_)));

        let ticks: Vec<u32> = caller
            .subscription_by_key::<_, u32, AppError>(0, "events.ticks", &4u32)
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
            caller
                .query_by_key::<_, (), String>((), "timeout", &())
                .await,
            Err(TestError::Timeout)
        ));
        assert!(matches!(
            caller
                .query_by_key::<_, String, String>((), "big", &())
                .await,
            Err(TestError::Internal(_))
        ));
        let mut first = Box::pin(caller.mutation_by_key::<_, (), String>((), "write", &true));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(matches!(
            caller
                .mutation_by_key::<_, (), String>((), "write", &false)
                .await,
            Err(TestError::Unavailable)
        ));
        drop(first);
        caller
            .mutation_by_key::<_, (), String>((), "write", &false)
            .await
            .unwrap();
    });
}

#[test]
fn subscription_guards_survive_setup_and_drop_once_on_end_error_or_cancel() {
    use rspc::middleware::Layer;
    use rspc_protocol::{Call, Outcome};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Guard(Arc<AtomicUsize>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let drops = Arc::new(AtomicUsize::new(0));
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
            let guard = drops.clone();
            Layer::<()>::around(move |ctx, _, _, next| {
                let guard = Guard(guard.clone());
                async move { Ok(next.exec(ctx).await?.hold(guard)) }
            })
        })
        .build()
        .unwrap();
    futures_executor::block_on(async {
        let endings = [Some(Outcome::Done), Some(Outcome::Domain), None];
        let events = procedures.get("events").unwrap();
        for (i, end) in endings.into_iter().enumerate() {
            let stream = events.exec_with_deserializer((), serde_json::json!(i == 1));
            let mut call = Call::new(stream, ProcedureKind::Subscription, None);
            assert_eq!(call.next_frame().await.unwrap().outcome, Outcome::Ok);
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

#[test]
fn stream_observers_nest_and_report_one_outcome_per_call() {
    use rspc::{
        CallOutcome,
        middleware::{Layer, StreamObserver},
    };
    use std::{
        sync::{Arc, Mutex},
        task::Poll,
    };
    type Log = Arc<Mutex<Vec<String>>>;
    struct Held(Log);
    impl Drop for Held {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("released".into());
        }
    }
    struct Watch(&'static str, Log);
    struct Guard<'a>(&'a Watch);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            let Watch(name, log) = self.0;
            log.lock().unwrap().push(format!("-{name}"));
        }
    }
    impl StreamObserver for Watch {
        fn enter(&self) -> impl Sized + '_ {
            self.1.lock().unwrap().push(format!("+{}", self.0));
            Guard(self)
        }
        fn on_item(&mut self) {
            self.1.lock().unwrap().push(format!("{}:item", self.0));
        }
        fn on_finish(&mut self, outcome: CallOutcome) {
            self.1
                .lock()
                .unwrap()
                .push(format!("{}:{}", self.0, outcome.as_str()));
        }
    }

    let log = Log::default();
    let observe = |name| {
        let log = log.clone();
        Layer::<()>::around(move |ctx, _, _, next| {
            let watch = Watch(name, log.clone());
            let held = Held(log.clone());
            async move { Ok(next.exec(ctx).await?.hold(held).observe_stream(watch)) }
        })
    };
    async fn events(
        _: (),
        mode: u32,
    ) -> Result<impl stream::Stream<Item = Result<u32, AppError>>, AppError> {
        let mut count = 0;
        Ok(stream::poll_fn(move |_| {
            count += 1;
            if count == 1 {
                return Poll::Ready(Some(Ok(count)));
            }
            match mode {
                0 => Poll::Ready(None),
                1 => Poll::Ready(Some(Err(AppError::EmptyName))),
                2 => panic!("panic while polling"),
                3 => Poll::Pending,
                _ => Poll::Ready(Some(Ok(count))),
            }
        }))
    }
    let caller = TestCaller::new(
        Router::new()
            .then(|()| async { Ok::<_, String>(1u32) })
            .procedure(
                "events",
                rspc::subscription(events)
                    .with(Layer::transform(|ctx, input, next| async move {
                        Ok(next.exec(ctx, input).await?.map(|v| v))
                    }))
                    .with(observe("inner"))
                    .with(Layer::<u32, ()>::map(|ctx, ()| async move {
                        assert_eq!(ctx, 1);
                        Ok(())
                    })),
            )
            .with(|| observe("outer")),
    )
    .unwrap();

    futures_executor::block_on(async {
        use futures_util::FutureExt;
        let mut stream =
            caller.procedures()["events"].exec_with_deserializer((), serde_json::json!(0));
        stream.setup().await.unwrap();
        assert!(log.lock().unwrap().is_empty(), "setup polled an item");
        drop(stream);
        assert_eq!(
            *log.lock().unwrap(),
            ["inner:cancelled", "outer:cancelled", "released", "released"]
        );
        log.lock().unwrap().clear();
        let open = |mode| {
            caller
                .subscribe((), rspc::subscription(events).at(mode))
                .unwrap()
        };
        for (mode, outcome) in ["ok", "domain_error", "internal", "cancelled"]
            .into_iter()
            .enumerate()
        {
            let mut sub = open(mode as u32);
            assert!(log.lock().unwrap().is_empty());
            assert!(matches!(sub.next().await, Some(Ok(1))));
            assert!(!sub.is_terminated());
            match mode {
                0 => assert!(sub.next().await.is_none()),
                1 => assert!(matches!(
                    sub.next().await,
                    Some(Err(TestError::Domain(AppError::EmptyName)))
                )),
                2 => assert!(
                    matches!(sub.next().await, Some(Err(TestError::Internal(msg))) if msg.contains("panic while polling"))
                ),
                _ => assert!(sub.next().now_or_never().is_none()),
            }
            assert_eq!(sub.is_terminated(), mode != 3);
            if mode == 3 {
                assert_eq!(log.lock().unwrap().len(), 10);
            } else {
                assert!(sub.next().await.is_none());
                assert_eq!(log.lock().unwrap().last().unwrap(), "released");
            }
            drop(sub);
            let events = std::mem::take(&mut *log.lock().unwrap());
            let poll = ["+outer", "+inner", "-inner", "-outer"];
            assert_eq!(events[..4], poll);
            assert_eq!(events[4..6], ["inner:item", "outer:item"]);
            assert_eq!(events[6..10], poll);
            assert_eq!(
                events[10..],
                [
                    format!("inner:{outcome}"),
                    format!("outer:{outcome}"),
                    "released".into(),
                    "released".into()
                ]
            );
        }

        assert_eq!(open(1).collect_up_to(1).await.unwrap(), [1]);
        assert!(matches!(
            open(1).collect_up_to(2).await,
            Err(TestError::Domain(AppError::EmptyName))
        ));
        log.lock().unwrap().clear();
        assert!(open(4).collect_up_to(0).await.unwrap().is_empty());
        assert!(log.lock().unwrap().is_empty());
        let mut infinite = open(4);
        assert!(matches!(infinite.next().await, Some(Ok(1))));
        assert_eq!(infinite.collect_up_to(2).await.unwrap(), [2, 3]);
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|e| *e == "inner:item").count(), 3);
        assert_eq!(
            &log[18..],
            ["inner:cancelled", "outer:cancelled", "released", "released"]
        );
    });
}

#[test]
fn subscription_resumes_after_a_cancelled_read_and_a_borrowed_prefix() {
    use futures_util::{FutureExt, StreamExt, TryStreamExt};

    async fn events(_: ()) -> Result<impl stream::Stream<Item = Result<u32, String>>, String> {
        let mut items = [Ok(1), Ok(2), Ok(3), Err("end".into())].into_iter();
        let mut first = true;
        Ok(stream::poll_fn(move |cx| {
            if std::mem::take(&mut first) {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(items.next())
        }))
    }

    let caller = TestCaller::new(Router::new().subscription("events", events)).unwrap();
    let mut sub = caller
        .subscribe((), rspc::subscription(events).at(()))
        .unwrap();
    assert!(sub.next().now_or_never().is_none());
    assert!(!sub.is_terminated());
    futures_executor::block_on(async {
        let prefix: Vec<_> = (&mut sub).take(2).try_collect().await.unwrap();
        assert_eq!(prefix, [1, 2]);
        let rest = (&mut sub).collect::<Vec<_>>().await;
        assert!(matches!(rest.as_slice(), [Ok(3), Err(TestError::Domain(e))] if e == "end"));
        assert!(sub.is_terminated());
        assert!(sub.next().await.is_none());
    });
}

#[test]
fn subscription_rejects_bad_input_at_open_and_bad_output_once() {
    #[derive(Serialize, Deserialize, Type)]
    struct Mismatch {
        #[serde(rename(serialize = "other"))]
        value: u32,
    }
    async fn echo(
        _: (),
        input: Option<Mismatch>,
    ) -> Result<impl stream::Stream<Item = Result<Mismatch, String>>, String> {
        Ok(stream::iter([
            Ok(input.unwrap_or(Mismatch { value: 1 })),
            Ok(Mismatch { value: 2 }),
        ]))
    }
    let caller = TestCaller::new(Router::new().subscription("echo", echo)).unwrap();
    let echo = rspc::subscription(echo);
    futures_executor::block_on(async {
        let mut bad = caller
            .subscribe((), echo.at(Some(Mismatch { value: 1 })))
            .unwrap();
        assert!(matches!(
            bad.next().await,
            Some(Err(TestError::BadInput(_)))
        ));
        assert!(bad.is_terminated());
        let mut sub = caller.subscribe((), echo.at(None)).unwrap();
        assert!(matches!(
            sub.next().await,
            Some(Err(TestError::Internal(_)))
        ));
        assert!(sub.is_terminated());
        assert!(sub.next().await.is_none());
    });
}
