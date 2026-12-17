#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use futures_executor::block_on;
use rspc::{
    Deps, Freshness, Invalidator, Router, Tag, TestCaller,
    freshness::{ChangeEvent, ChangeLog, ChangeLogError, InMemoryChangeLog, ReplayResult},
    mutation, query,
    testing::QueryFreshResult,
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Tag)]
enum TodoTag {
    #[tag(all)]
    All,
    Id(u32),
    Bucket(bool),
    #[tag(name = "custom-label")]
    Label(String),
}

#[derive(Tag)]
enum AppTag<'a> {
    Todos(TodoTag),
    Profile(&'a str),
    Item(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
struct Todo {
    id: u32,
    done: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
struct PageInput {
    done: bool,
    cursor: Option<u32>,
    limit: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
struct TodoPage {
    items: Vec<Todo>,
    next_cursor: Option<u32>,
}

#[test]
fn derive_tag_hierarchy_escaping_and_nested_enums() {
    assert_eq!(TodoTag::All.canonical_key(), "TodoTag");
    assert_eq!(TodoTag::Id(42).canonical_key(), "TodoTag/Id/42");
    assert_eq!(
        TodoTag::Label("a/b%c".into()).canonical_key(),
        "TodoTag/custom-label/a%2Fb%25c"
    );
    assert_eq!(AppTag::Todos(TodoTag::All).canonical_key(), "AppTag/Todos");
    assert_eq!(
        AppTag::Todos(TodoTag::Id(7)).canonical_key(),
        "AppTag/Todos/Id/7"
    );
    assert_eq!(
        AppTag::Profile("ada/lovelace").canonical_key(),
        "AppTag/Profile/ada%2Flovelace"
    );
    assert!(rspc_procedure::freshness::tag_matches(
        &AppTag::Todos(TodoTag::All).canonical_key(),
        &AppTag::Todos(TodoTag::Id(7)).canonical_key(),
    ));
    assert!(!rspc_procedure::freshness::tag_matches(
        &AppTag::Todos(TodoTag::Id(7)).canonical_key(),
        &AppTag::Profile("ada").canonical_key(),
    ));
    assert!(!rspc_procedure::freshness::tag_matches(
        &AppTag::Profile("ada/lovelace").canonical_key(),
        &AppTag::Profile("ada").canonical_key(),
    ));
}

#[test]
fn stateless_and_stateful_freshness_tags_etag_and_unversioned() {
    #[derive(Clone)]
    struct Ctx {
        org: String,
        todos: Arc<Mutex<Vec<Todo>>>,
    }

    let log = Arc::new(InMemoryChangeLog::new());
    let router = Router::<Ctx>::new()
        .freshness(
            Freshness::with_changelog(Arc::clone(&log) as Arc<dyn ChangeLog>)
                .scope(|ctx: &Ctx| Some(format!("org:{}", ctx.org))),
        )
        .single_flight(true)
        .query("todos.get", |ctx: Ctx, id: u32, deps: Deps| async move {
            deps.read(AppTag::Todos(TodoTag::Id(id)));
            ctx.todos
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id)
                .cloned()
                .ok_or_else(|| "not found".to_owned())
        })
        .query("todos.count", |ctx: Ctx, deps: Deps| async move {
            deps.read(AppTag::Todos(TodoTag::All));
            Ok::<_, String>(ctx.todos.lock().unwrap().len())
        })
        .procedure(
            "todos.replicaCount",
            query(|ctx: Ctx| async move { Ok::<_, String>(ctx.todos.lock().unwrap().len()) })
                .reads([AppTag::Todos(TodoTag::All)])
                .unversioned(),
        )
        .mutation("todos.toggle", |ctx: Ctx, id: u32, deps: Deps| async move {
            let mut list = ctx.todos.lock().unwrap();
            let item = list
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| "not found".to_owned())?;
            item.done = !item.done;
            deps.write_all([
                AppTag::Todos(TodoTag::Id(id)),
                AppTag::Todos(TodoTag::Bucket(item.done)),
                AppTag::Todos(TodoTag::Bucket(!item.done)),
            ]);
            Ok::<_, String>(item.clone())
        })
        .procedure(
            "todos.delete",
            mutation(|_: Ctx, id: u32, deps: Deps| async move {
                deps.evict(AppTag::Item(id));
                Ok::<_, String>(())
            }),
        );

    let caller = TestCaller::new(router).unwrap();
    let ctx = Ctx {
        org: "acme".into(),
        todos: Arc::new(Mutex::new(vec![
            Todo { id: 1, done: false },
            Todo { id: 2, done: false },
        ])),
    };

    block_on(async {
        let first = caller
            .query_by_key_fresh::<_, Todo, String>(ctx.clone(), "todos.get", &1u32, None, &[])
            .await
            .unwrap();
        assert!(!first.is_unchanged());
        assert_eq!(first.data(), Some(&Todo { id: 1, done: false }));
        let fresh = first.fresh().expect("freshness metadata").clone();
        assert_eq!(fresh.scope.as_deref(), Some("org:acme"));
        assert!(fresh.rev.as_deref().unwrap().ends_with(":0"));
        assert_eq!(fresh.tags, vec!["AppTag/Todos/Id/1"]);

        // Conditional query with matching ETag returns Unchanged variant.
        let cached = caller
            .query_by_key_fresh::<_, Todo, String>(
                ctx.clone(),
                "todos.get",
                &1u32,
                Some(&fresh.etag),
                &[],
            )
            .await
            .unwrap();
        assert!(matches!(cached, QueryFreshResult::Unchanged { .. }));
        assert_eq!(cached.fresh().unwrap().etag, fresh.etag);

        // Unversioned query omits rev while keeping etag & tags.
        let replica = caller
            .query_by_key_fresh::<_, usize, String>(
                ctx.clone(),
                "todos.replicaCount",
                &(),
                None,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(replica.data(), Some(&2));
        assert!(replica.fresh().unwrap().rev.is_none());
        assert_eq!(replica.fresh().unwrap().tags, vec!["AppTag/Todos"]);

        // Failed mutation must NOT advance the revision or emit change tags.
        assert!(
            caller
                .mutation_by_key_fresh::<_, Todo, String>(ctx.clone(), "todos.toggle", &999u32, &[])
                .await
                .is_err()
        );
        assert!(log.head_sync("org:acme").ends_with(":0"));

        // Successful mutation advances revision 0 -> 1 and emits change tags.
        let mut_res = caller
            .mutation_by_key_fresh::<_, Todo, String>(ctx.clone(), "todos.toggle", &1u32, &[])
            .await
            .unwrap();
        assert_eq!(mut_res.data, Todo { id: 1, done: true });
        let change = mut_res.change.expect("committed change event");
        assert_eq!(change.scope.as_deref(), Some("org:acme"));
        assert!(change.from.as_deref().unwrap().ends_with(":0"));
        assert!(change.rev.as_deref().unwrap().ends_with(":1"));
        assert!(change.tags.contains(&"AppTag/Todos/Id/1".to_owned()));
        assert!(change.evict.is_empty());

        // Count query using imperative `Deps` sees new rev `:1` and unchanged total count `2`.
        let cnt = caller
            .query_by_key_fresh::<_, usize, String>(ctx.clone(), "todos.count", &(), None, &[])
            .await
            .unwrap();
        assert_eq!(cnt.data(), Some(&2));
        let cnt_fresh = cnt.fresh().unwrap();
        assert!(cnt_fresh.rev.as_deref().unwrap().ends_with(":1"));
        assert_eq!(cnt_fresh.tags, vec!["AppTag/Todos"]);

        // Eviction mutation advances revision 1 -> 2 and emits `evict` tags.
        let ev_change = caller
            .mutation_by_key_fresh::<_, (), String>(ctx.clone(), "todos.delete", &9u32, &[])
            .await
            .unwrap()
            .change
            .expect("eviction change event");
        assert!(ev_change.rev.as_deref().unwrap().ends_with(":2"));
        assert_eq!(ev_change.evict, vec!["AppTag/Item/9"]);

        // Out-of-band publish advances revision 2 -> 3.
        let oob = log
            .publish("org:acme", [AppTag::Todos(TodoTag::Id(2))])
            .expect("oob publish");
        assert!(oob.rev.as_deref().unwrap().ends_with(":3"));
    });
}

#[test]
fn test_caller_verify_invalidation_catches_missed_excess_and_honors_explicit_hints() {
    #[derive(Clone)]
    struct Store {
        value: Arc<AtomicU32>,
    }

    async fn read_val(s: Store) -> Result<u32, String> {
        Ok(s.value.load(Ordering::SeqCst))
    }
    async fn buggy_write(s: Store, v: u32) -> Result<(), String> {
        s.value.store(v, Ordering::SeqCst);
        Ok(())
    }
    async fn tagged_write(s: Store, v: u32) -> Result<(), String> {
        s.value.store(v, Ordering::SeqCst);
        Ok(())
    }
    async fn hinted_write(s: Store, v: u32, inv: Invalidator) -> Result<(), String> {
        s.value.store(v, Ordering::SeqCst);
        inv.invalidate_all(read_val).unwrap();
        Ok(())
    }

    let router = Router::<Store>::new()
        .freshness(Freshness::in_memory())
        .procedure("val", query(read_val).reads([AppTag::Todos(TodoTag::All)]))
        .mutation("buggyWrite", buggy_write)
        .procedure(
            "taggedWrite",
            mutation(tagged_write).writes([AppTag::Todos(TodoTag::All)]),
        )
        .mutation("hintedWrite", hinted_write);

    let caller = TestCaller::new(router).unwrap();
    let store = Store {
        value: Arc::new(AtomicU32::new(1)),
    };

    block_on(async {
        // Missed invalidation: output changed (1 -> 2), no tag or hint emitted.
        let report = caller
            .verify_invalidation(
                store.clone(),
                query(read_val).at(()),
                mutation(buggy_write).at(2),
            )
            .await
            .unwrap();
        assert!(report.is_missed());
        assert!(!report.is_excess());

        // Covered by freshness tag: output changed (2 -> 3), tag matched.
        let ok = caller
            .verify_invalidation(
                store.clone(),
                query(read_val).at(()),
                mutation(tagged_write).at(3),
            )
            .await
            .unwrap();
        assert!(ok.changed && ok.invalidated && !ok.is_missed() && !ok.is_excess());

        // Excess invalidation: output unchanged (3 -> 3), tag still emitted.
        let excess = caller
            .verify_invalidation(
                store.clone(),
                query(read_val).at(()),
                mutation(tagged_write).at(3),
            )
            .await
            .unwrap();
        assert!(excess.is_excess() && !excess.is_missed());

        // Covered by explicit `Invalidator` hint: output changed (3 -> 4), hint matched.
        let hinted = caller
            .verify_invalidation(
                store.clone(),
                query(read_val).at(()),
                mutation(hinted_write).at(4),
            )
            .await
            .unwrap();
        assert!(hinted.changed && hinted.invalidated && !hinted.is_missed());
    });
}

#[cfg(feature = "typescript")]
#[test]
fn typescript_freshness_metadata_exports_query_descriptors_without_mutation_tags() {
    let (procedures, types) = Router::<()>::new()
        .freshness(Freshness::stateless())
        .single_flight(true)
        .procedure(
            "todos.list",
            query(|_: (), _: PageInput| async {
                Ok::<_, String>(TodoPage {
                    items: vec![],
                    next_cursor: None,
                })
            })
            .reads([AppTag::Todos(TodoTag::All)])
            .max_age(Duration::from_secs(30))
            .next_page(|input: &PageInput, page: &TodoPage| {
                page.next_cursor.map(|c| PageInput {
                    cursor: Some(c),
                    ..input.clone()
                })
            }),
        )
        .procedure(
            "todos.create",
            mutation(|_: ()| async { Ok::<_, String>(()) })
                .writes([AppTag::Todos(TodoTag::Id(1))])
                .evicts([AppTag::Item(1)]),
        )
        .build()
        .unwrap();

    let list_reads = &procedures
        .get("todos.list")
        .unwrap()
        .freshness()
        .static_reads;
    assert_eq!(list_reads.as_ref(), ["AppTag/Todos"]);

    let ts = rspc::Typescript::default().export(&types).unwrap();
    assert!(ts.contains("freshness: { queries:"), "got:\n{ts}");
    assert!(ts.contains("\"paginated\":true") && ts.contains("\"maxAgeMs\":30000"));
    assert!(
        !ts.contains("\"writes\"") && !ts.contains("\"evicts\"") && !ts.contains("AppTag/Item/1"),
        "mutation tags should not ship to client bindings:\n{ts}"
    );
}

#[test]
fn nested_merged_and_wrapped_router_freshness_fails_to_compile() {
    let sub = || {
        Router::<()>::new()
            .freshness(Freshness::stateless())
            .query("ping", |_: ()| async { Ok::<_, String>(1u32) })
    };
    let errs = Router::<()>::new()
        .nest("sub", sub())
        .compile()
        .unwrap_err();
    assert!(matches!(
        &errs[..],
        [rspc::RouterBuildError::NestedFreshness { path, .. }] if path == &["sub"]
    ));
    let errs = Router::<()>::new().merge(sub()).compile().unwrap_err();
    assert!(matches!(
        &errs[..],
        [rspc::RouterBuildError::NestedFreshness { .. }]
    ));
    let errs = sub()
        .with(|| rspc::middleware::Layer::<()>::map(|ctx, _| async move { Ok(ctx) }))
        .compile()
        .unwrap_err();
    assert!(matches!(
        &errs[..],
        [rspc::RouterBuildError::NestedFreshness { .. }]
    ));
}

#[test]
fn mutation_response_limit_does_not_advance_changelog_and_timeout_and_errors_are_handled() {
    struct PendingChangeLog;
    impl ChangeLog for PendingChangeLog {
        fn head<'a>(
            &'a self,
            _: &'a str,
        ) -> rspc_procedure::freshness::BoxFuture<'a, Result<String, ChangeLogError>> {
            Box::pin(std::future::ready(Ok("e1:0".to_owned())))
        }
        fn record<'a>(
            &'a self,
            _: &'a str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> rspc_procedure::freshness::BoxFuture<'a, Result<Option<ChangeEvent>, ChangeLogError>>
        {
            Box::pin(std::future::pending())
        }
        fn since<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> rspc_procedure::freshness::BoxFuture<'a, Result<ReplayResult, ChangeLogError>>
        {
            Box::pin(std::future::ready(Ok(ReplayResult::Events(Vec::new()))))
        }
        fn subscribe(
            &self,
            _: &str,
            _: rspc_procedure::freshness::ChangeListener,
        ) -> rspc_procedure::freshness::SubscriptionGuard {
            rspc_procedure::freshness::SubscriptionGuard::noop()
        }
    }

    struct FailingChangeLog;
    impl ChangeLog for FailingChangeLog {
        fn head<'a>(
            &'a self,
            _: &'a str,
        ) -> rspc_procedure::freshness::BoxFuture<'a, Result<String, ChangeLogError>> {
            Box::pin(std::future::ready(Err(ChangeLogError::new("db down"))))
        }
        fn record<'a>(
            &'a self,
            _: &'a str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> rspc_procedure::freshness::BoxFuture<'a, Result<Option<ChangeEvent>, ChangeLogError>>
        {
            Box::pin(std::future::ready(Err(ChangeLogError::new("write failed"))))
        }
        fn since<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> rspc_procedure::freshness::BoxFuture<'a, Result<ReplayResult, ChangeLogError>>
        {
            Box::pin(std::future::ready(Err(ChangeLogError::new(
                "replay failed",
            ))))
        }
        fn subscribe(
            &self,
            _: &str,
            _: rspc_procedure::freshness::ChangeListener,
        ) -> rspc_procedure::freshness::SubscriptionGuard {
            rspc_procedure::freshness::SubscriptionGuard::noop()
        }
    }

    struct FireAfterPolls(u8);
    impl std::future::Future for FireAfterPolls {
        type Output = ();
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            if self.0 == 0 {
                return std::task::Poll::Ready(());
            }
            self.0 -= 1;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }

    let write_ok = || mutation(|_: ()| async { Ok::<_, String>(1u32) });

    // 1. P1 regression: Response limit failure BEFORE changelog.record must NOT advance revision
    // or notify live subscribers.
    let log = Arc::new(InMemoryChangeLog::new());
    let notified = Arc::new(AtomicU32::new(0));
    let n_cb = Arc::clone(&notified);
    let _sub = log.subscribe(
        "default",
        Arc::new(move |_| {
            n_cb.fetch_add(1, Ordering::SeqCst);
            true
        }),
    );
    let head_before = log.head_sync("default");
    let limit_caller = TestCaller::new(
        Router::<()>::new()
            .freshness(Freshness::with_changelog(
                Arc::clone(&log) as Arc<dyn ChangeLog>
            ))
            .procedure(
                "smallWrite",
                write_ok()
                    .writes([AppTag::Todos(TodoTag::Id(12345))])
                    .response_limit(Some(40)),
            ),
    )
    .unwrap();
    block_on(async {
        let res = limit_caller
            .mutation_by_key_fresh::<_, u32, String>((), "smallWrite", &(), &[])
            .await;
        assert!(
            matches!(res, Err(rspc::TestError::Internal(_))),
            "got: {res:?}"
        );
        assert_eq!(
            log.head_sync("default"),
            head_before,
            "oversized mutation MUST NOT advance changelog revision"
        );
        assert_eq!(
            notified.load(Ordering::SeqCst),
            0,
            "oversized mutation MUST NOT notify subscribers"
        );
    });

    // 2. Fallible ChangeLog errors surface as Internal failures rather than silently dropping revs.
    let fail_caller = TestCaller::new(
        Router::<()>::new()
            .freshness(Freshness::with_changelog(Arc::new(FailingChangeLog)))
            .procedure("q", query(|_: ()| async { Ok::<_, String>(1u32) }))
            .procedure("m", write_ok().writes([AppTag::Todos(TodoTag::Id(1))])),
    )
    .unwrap();
    block_on(async {
        assert!(matches!(
            fail_caller
                .query_by_key_fresh::<_, u32, String>((), "q", &(), None, &[])
                .await,
            Err(rspc::TestError::Internal(_))
        ));
        assert!(matches!(
            fail_caller
                .mutation_by_key_fresh::<_, u32, String>((), "m", &(), &[])
                .await,
            Err(rspc::TestError::Internal(_))
        ));
    });

    // 3. Unary timeout deadline must cover `changelog.record(...)` as well!
    block_on(async {
        let (procs, _) = Router::<()>::new()
            .freshness(Freshness::with_changelog(Arc::new(PendingChangeLog)))
            .procedure(
                "slowRecord",
                write_ok().writes([AppTag::Todos(TodoTag::Id(1))]),
            )
            .build()
            .unwrap();
        let mut stream = procs
            .get("slowRecord")
            .unwrap()
            .exec_with_deserializer((), serde_json::Value::Null);
        stream.set_freshness_context(Some("default".into()), None);
        let frame = rspc_protocol::Call::new(stream, rspc_procedure::ProcedureKind::Mutation, None)
            .unary(Some(FireAfterPolls(1)))
            .await;
        assert_eq!(frame.outcome, rspc_protocol::Outcome::Timeout);
    });
}
