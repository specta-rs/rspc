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
    Deps, Freshness, FreshnessScope, Procedure, Router, RouterBuildError, Tag, TestCaller,
    TestError,
    freshness::{
        ChangeEvent, ChangeLog, ChangeLogError, InMemoryChangeLog, InvalidFreshnessScope,
        ReplayResult,
    },
    middleware::{Layer, LayerOutput, Next},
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
        .freshness(Freshness::with_changelog(Arc::clone(&log)))
        .freshness_scope(|ctx: &Ctx| FreshnessScope::new(format!("org:{}", ctx.org)).ok())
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

    let router = Router::<Store>::new()
        .freshness(Freshness::in_memory())
        .freshness_scope(|_| Some(FreshnessScope::shared()))
        .procedure("val", query(read_val).reads([AppTag::Todos(TodoTag::All)]))
        .mutation("buggyWrite", buggy_write)
        .procedure(
            "taggedWrite",
            mutation(tagged_write).writes([AppTag::Todos(TodoTag::All)]),
        );

    let caller = TestCaller::new(router).unwrap();
    let store = Store {
        value: Arc::new(AtomicU32::new(1)),
    };

    block_on(async {
        // Missed invalidation: output changed (1 -> 2), no tag emitted.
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
fn nested_and_merged_routers_cannot_configure_the_change_log() {
    let sub = || {
        Router::<()>::new()
            .freshness(Freshness::stateless())
            .query("ping", |_: ()| async { Ok::<_, String>(1u32) })
    };
    for (router, expected) in [
        (Router::new().nest("sub", sub()), vec!["sub"]),
        (Router::new().merge(sub()), vec![]),
    ] {
        assert!(matches!(router.compile().unwrap_err().as_slice(),
            [RouterBuildError::NestedFreshness { path, .. }] if path == &expected
        ));
    }
}

#[test]
fn scope_bindings_require_a_runtime_and_every_stateful_unary_route_needs_one() {
    async fn read(_: ()) -> Result<(), String> {
        Ok(())
    }
    let scoped = || query(read).with(Layer::freshness_scope(|_| None));
    let plain = Router::new().query("read", read);
    assert!(plain.build().unwrap().0.freshness().is_none());

    for orphan in [
        Router::<()>::new().freshness_scope(|_| None),
        Router::new()
            .freshness_scope(|_| None)
            .query("read", |(), _: Deps| async { Ok::<_, String>(()) }),
        Router::new().procedure("read", scoped()),
    ] {
        let errors = orphan.compile().unwrap_err();
        assert!(matches!(
            &errors[..],
            [RouterBuildError::MissingFreshness { .. }]
        ));
        assert!(format!("{errors:?}").contains(".freshness(...)"));
    }
    // Innermost freshness_scope wins (outer scope extractor does not run).
    let outer_calls = Arc::new(AtomicU32::new(0));
    let outer_seen = Arc::clone(&outer_calls);
    let refined = TestCaller::new(
        Router::<()>::new()
            .freshness(Freshness::in_memory())
            .freshness_scope(move |_| {
                outer_seen.fetch_add(1, Ordering::SeqCst);
                Some(FreshnessScope::shared())
            })
            .procedure("read", scoped()),
    )
    .unwrap();
    let ((), fresh) = read_fresh(&refined, (), "read");
    assert_eq!((fresh.scope, fresh.rev), (None, None));
    assert_eq!(outer_calls.load(Ordering::SeqCst), 0);

    // Empty and whitespace-only scope names are rejected by FreshnessScope::new.
    for bad in ["", " ", "\t\n"] {
        assert_eq!(FreshnessScope::new(bad), Err(InvalidFreshnessScope));
    }

    let todos = Router::new()
        .procedure("read", query(read).unversioned())
        .mutation("write", |()| async { Ok::<_, String>(()) })
        .subscription("updates", |()| async {
            Ok::<_, String>(futures_util::stream::empty::<Result<(), String>>())
        });
    let missing = Router::new()
        .freshness(Freshness::in_memory())
        .nest("todos", todos)
        .build()
        .unwrap_err();
    assert_eq!(missing.len(), 2);
    for (error, name) in missing.iter().zip(["read", "write"]) {
        assert!(matches!(error,
            RouterBuildError::MissingFreshnessScope { path, .. } if path == &["todos", name]));
        let message = format!("{error:?}");
        assert!(message.contains(&format!("todos.{name}")));
        assert!(message.contains(".freshness_scope(|ctx| ...)"));
        assert!(message.contains(".freshness_scope(|_| Some(FreshnessScope::shared()))"));
        assert!(message.contains(".freshness_scope(|_| None)"));
    }
}

fn read_fresh<C, O: serde::de::DeserializeOwned>(
    caller: &TestCaller<C>,
    ctx: C,
    key: &str,
) -> (O, rspc::freshness::QueryFreshness) {
    let result = block_on(caller.query_by_key_fresh::<_, O, String>(ctx, key, &(), None, &[]));
    match result.unwrap() {
        QueryFreshResult::Data { data, fresh } => (data, fresh.unwrap()),
        QueryFreshResult::Unchanged { .. } => panic!("unexpected conditional response for {key}"),
    }
}

fn user_scope(id: &u32) -> Option<FreshnessScope> {
    FreshnessScope::new(format!("user:{id}")).ok()
}

#[test]
fn unary_freshness_includes_finish_observers_and_held_guards() {
    use rspc::{CallOutcome, ProcedureKind, middleware::StreamObserver};

    struct Finish(Deps, ProcedureKind);
    impl StreamObserver for Finish {
        fn on_finish(&mut self, outcome: CallOutcome) {
            if outcome == CallOutcome::Ok {
                match self.1 {
                    ProcedureKind::Query => self.0.read(AppTag::Item(2)),
                    ProcedureKind::Mutation => self.0.write(AppTag::Item(2)),
                    ProcedureKind::Subscription => unreachable!(),
                }
            }
        }
    }

    struct Held(Deps, ProcedureKind);
    impl Drop for Held {
        fn drop(&mut self) {
            match self.1 {
                ProcedureKind::Query => self.0.unversioned(),
                ProcedureKind::Mutation => self.0.evict(AppTag::Item(3)),
                ProcedureKind::Subscription => unreachable!(),
            }
        }
    }

    let log = Arc::new(InMemoryChangeLog::new());
    let caller = TestCaller::new(
        Router::new()
            .freshness(Freshness::with_changelog(log.clone()))
            .freshness_scope(|_| Some(FreshnessScope::shared()))
            .then(|| {
                Layer::<()>::around(|ctx, _, meta, next| async move {
                    let deps = meta.deps().unwrap();
                    Ok(next
                        .exec(ctx)
                        .await?
                        .observe_stream(Finish(deps.clone(), meta.kind()))
                        .hold(Held(deps, meta.kind())))
                })
            })
            .query("read", |(), deps: Deps| async move {
                deps.read(AppTag::Item(1));
                Ok::<_, String>(())
            })
            .mutation("write", |(), deps: Deps| async move {
                deps.write(AppTag::Item(1));
                Ok::<_, String>(())
            }),
    )
    .unwrap();

    let ((), fresh) = read_fresh(&caller, (), "read");
    assert_eq!(fresh.tags, ["AppTag/Item/1", "AppTag/Item/2"]);
    assert_eq!(fresh.rev, None);

    // Even when the data alone exceeds LIM-02, the receipt must include finish-time tags.
    for (limit, outcome) in [
        (None, rspc_protocol::Outcome::Ok),
        (Some(1), rspc_protocol::Outcome::Internal),
    ] {
        let before = log.head_sync("default");
        let stream =
            caller.procedures()["write"].exec_with_deserializer((), serde_json::Value::Null);
        let call = rspc_protocol::Call::new(stream, ProcedureKind::Mutation, limit);
        let frame = block_on(call.unary(None::<std::future::Pending<()>>));
        assert_eq!(frame.outcome, outcome);
        let change = frame.change.unwrap();
        assert_eq!(change.tags, ["AppTag/Item/1", "AppTag/Item/2"]);
        assert_eq!(change.evict, ["AppTag/Item/3"]);
        assert_eq!(
            log.since_sync("default", &before),
            ReplayResult::Events(vec![change])
        );
    }
}

#[test]
fn stateless_partition_is_optional_and_wrapping_a_root_keeps_its_change_log() {
    let scoped = || {
        Router::new()
            .freshness_scope(user_scope)
            .query("read", |_: u32| async { Ok::<_, String>(()) })
    };
    let stateless = TestCaller::new(
        Router::new()
            .freshness(Freshness::stateless())
            .query("public", |_: u32| async { Ok::<_, String>(()) })
            .nest("private", scoped()),
    )
    .unwrap();
    for (key, scope) in [("public", None), ("private.read", Some("user:7"))] {
        let ((), fresh) = read_fresh(&stateless, 7, key);
        assert_eq!(fresh.scope.as_deref(), scope);
        assert!(fresh.rev.is_none());
    }

    let wrapped = TestCaller::new(
        scoped()
            .freshness(Freshness::in_memory().max_tags(7))
            .with(|user: Option<u32>| async move { user.ok_or("denied".to_owned()) }),
    )
    .unwrap();
    assert_eq!(wrapped.procedures().freshness().unwrap().max_tags, 7);
    let ((), fresh) = read_fresh(&wrapped, Some(7), "read");
    assert_eq!(fresh.scope.as_deref(), Some("user:7"));
    assert!(fresh.rev.as_deref().unwrap().ends_with(":0"));
}

#[test]
fn unscoped_commit_cannot_supply_a_partition_or_revision() {
    let log = Arc::new(InMemoryChangeLog::new());
    let caller = TestCaller::new(
        Router::new()
            .freshness(Freshness::with_changelog(log.clone()))
            .freshness_scope(|_| None)
            .mutation("write", |(), deps: Deps| async move {
                assert!(deps.scope().is_none());
                deps.mark_committed(ChangeEvent {
                    scope: Some("other".into()),
                    from: Some("epoch:3".into()),
                    rev: Some("epoch:4".into()),
                    tags: vec!["Item".into()],
                    evict: vec!["Secret".into()],
                });
                Ok::<_, String>(())
            }),
    )
    .unwrap();

    let response =
        block_on(caller.mutation_by_key_fresh::<_, (), String>((), "write", &(), &[])).unwrap();
    let change = response.change.unwrap();
    assert_eq!((change.scope, change.from, change.rev), (None, None, None));
    assert_eq!(change.tags, ["*"]);
    assert_eq!(change.evict, ["Secret"]);
    assert_eq!(log.active_scope_count(), 0);
}

#[test]
fn mutation_response_limit_still_publishes_committed_change_and_timeout_and_errors_are_handled() {
    use rspc::freshness::{ChangeListener, SubscriptionGuard};
    enum FaultyLog {
        Pending,
        Failing,
    }
    impl ChangeLog for FaultyLog {
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            match self {
                Self::Pending => Ok("e1:0".to_owned()),
                Self::Failing => Err(ChangeLogError::new("db down")),
            }
        }
        async fn record(
            &self,
            _: &str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            match self {
                Self::Pending => std::future::pending().await,
                Self::Failing => Err(ChangeLogError::new("write failed")),
            }
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            match self {
                Self::Pending => Ok(ReplayResult::Events(Vec::new())),
                Self::Failing => Err(ChangeLogError::new("replay failed")),
            }
        }
        fn subscribe(&self, _: &str, _: ChangeListener) -> SubscriptionGuard {
            SubscriptionGuard::noop()
        }
    }

    fn shared(log: impl ChangeLog) -> Router<()> {
        Router::new()
            .freshness(Freshness::with_changelog(log))
            .freshness_scope(|_| FreshnessScope::new("shared").ok())
    }
    let write = || {
        mutation(|_: ()| async { Ok::<_, String>(1u32) }).writes([AppTag::Todos(TodoTag::Id(1))])
    };

    // 1. Self-healing LIM-02: once a mutation commits, an oversized response body returns
    // `Internal` AND STILL publishes + attaches the committed `change` event so clients converge.
    let log = Arc::new(InMemoryChangeLog::new());
    let notified = Arc::new(AtomicU32::new(0));
    let n_cb = Arc::clone(&notified);
    let _sub = log.subscribe(
        "shared",
        Arc::new(move |_| {
            n_cb.fetch_add(1, Ordering::SeqCst);
            true
        }),
    );
    let (limit_procs, _) = shared(log.clone())
        .procedure(
            "bigWrite",
            mutation(|_: ()| async { Ok::<_, String>("x".repeat(256)) })
                .writes([AppTag::Todos(TodoTag::Id(12345))])
                .response_limit(Some(40)),
        )
        .build()
        .unwrap();
    block_on(async {
        let stream = limit_procs
            .get("bigWrite")
            .unwrap()
            .exec_with_deserializer((), serde_json::Value::Null);
        let frame =
            rspc_protocol::Call::new(stream, rspc_procedure::ProcedureKind::Mutation, Some(40))
                .unary(None::<std::future::Pending<()>>)
                .await;
        assert_eq!(frame.outcome, rspc_protocol::Outcome::Internal);
        let change = frame
            .change
            .as_ref()
            .expect("committed change must still be attached on LIM-02 failure");
        assert!(change.rev.as_deref().unwrap().ends_with(":1"));
        assert!(frame.json.contains("\"change\""));
        assert!(log.head_sync("shared").ends_with(":1"));
        assert_eq!(
            notified.load(Ordering::SeqCst),
            1,
            "committed write must still notify subscribers even if response data exceeded LIM-02"
        );
    });

    // 2. Fallible ChangeLog errors surface as Internal failures rather than silently dropping revs.
    let fail_caller = TestCaller::new(
        shared(Arc::new(FaultyLog::Failing))
            .procedure("q", query(|_: ()| async { Ok::<_, String>(1u32) }))
            .procedure("m", write()),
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
        let (procs, _) = shared(Arc::new(FaultyLog::Pending))
            .procedure("slowRecord", write())
            .build()
            .unwrap();
        let stream = procs
            .get("slowRecord")
            .unwrap()
            .exec_with_deserializer((), serde_json::Value::Null);
        // Allow one pending poll before expiring the deadline.
        let mut polled = false;
        let deadline = std::future::poll_fn(|cx| {
            if std::mem::replace(&mut polled, true) {
                return std::task::Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        });
        let frame = rspc_protocol::Call::new(stream, rspc_procedure::ProcedureKind::Mutation, None)
            .unary(Some(deadline))
            .await;
        assert_eq!(frame.outcome, rspc_protocol::Outcome::Timeout);
    });
}

#[test]
fn in_memory_changelog_passes_conformance_suite() {
    use rspc::freshness::conformance::{ConformanceConfig, verify_changelog};

    let log = InMemoryChangeLog::new().max_events_per_scope(8);
    block_on(verify_changelog(
        &log,
        ConformanceConfig::new().retained_capacity(8),
    ))
    .expect("InMemoryChangeLog must pass ChangeLog conformance suite");
}

#[test]
fn transactional_mvcc_changelog_passes_conformance_and_broken_bigserial_is_caught() {
    use rspc::freshness::{
        ChangeListener, Revision, SubscriptionGuard,
        conformance::{ConformanceConfig, TransactionalFixture, verify_transactional_changelog},
    };
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    /// In-process transactional MVCC ChangeLog with per-scope commit serialization locks.
    struct MvccScopeState {
        epoch: String,
        seq: u64,
        events: Vec<ChangeEvent>,
        locked: bool,
        waiters: Vec<std::task::Waker>,
    }

    struct MvccChangeLog {
        scopes: Arc<Mutex<HashMap<String, MvccScopeState>>>,
        subs: Arc<Mutex<HashMap<String, Vec<(u64, ChangeListener)>>>>,
        next_sub_id: AtomicU32,
        record_calls: AtomicU32,
        on_committed_calls: AtomicU32,
        fail_record: AtomicBool,
    }

    impl MvccChangeLog {
        fn new() -> Self {
            Self {
                scopes: Arc::new(Mutex::new(HashMap::new())),
                subs: Arc::new(Mutex::new(HashMap::new())),
                next_sub_id: AtomicU32::new(1),
                record_calls: AtomicU32::new(0),
                on_committed_calls: AtomicU32::new(0),
                fail_record: AtomicBool::new(false),
            }
        }

        fn ensure_scope<'a>(
            map: &'a mut HashMap<String, MvccScopeState>,
            scope: &str,
        ) -> &'a mut MvccScopeState {
            map.entry(scope.to_owned())
                .or_insert_with(|| MvccScopeState {
                    epoch: "mvcc1".to_owned(),
                    seq: 0,
                    events: Vec::new(),
                    locked: false,
                    waiters: Vec::new(),
                })
        }

        async fn acquire_scope_lock(&self, scope: &str) {
            struct LockFut<'a> {
                log: &'a MvccChangeLog,
                scope: String,
            }
            impl std::future::Future for LockFut<'_> {
                type Output = ();
                fn poll(
                    self: std::pin::Pin<&mut Self>,
                    cx: &mut std::task::Context<'_>,
                ) -> std::task::Poll<()> {
                    let mut map = self.log.scopes.lock().unwrap();
                    let st = MvccChangeLog::ensure_scope(&mut map, &self.scope);
                    if !st.locked {
                        st.locked = true;
                        return std::task::Poll::Ready(());
                    }
                    st.waiters.push(cx.waker().clone());
                    std::task::Poll::Pending
                }
            }
            LockFut {
                log: self,
                scope: scope.to_owned(),
            }
            .await;
        }

        fn release_scope_lock(&self, scope: &str) {
            let waiters = {
                let mut map = self.scopes.lock().unwrap();
                let st = Self::ensure_scope(&mut map, scope);
                st.locked = false;
                std::mem::take(&mut st.waiters)
            };
            for w in waiters {
                w.wake();
            }
        }

        fn notify(&self, event: &ChangeEvent) {
            let Some(scope) = event.scope.as_deref() else {
                return;
            };
            let listeners: Vec<ChangeListener> = {
                let subs = self.subs.lock().unwrap();
                subs.get(scope)
                    .map(|list| list.iter().map(|(_, cb)| Arc::clone(cb)).collect())
                    .unwrap_or_default()
            };
            for l in listeners {
                let _ = l(event.clone());
            }
        }
    }

    impl ChangeLog for MvccChangeLog {
        fn transactional(&self) -> bool {
            true
        }

        async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
            let mut map = self.scopes.lock().unwrap();
            let st = Self::ensure_scope(&mut map, scope);
            Ok(Revision::format(&st.epoch, st.seq))
        }

        async fn record(
            &self,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            self.record_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_record.load(Ordering::SeqCst) {
                return Err(ChangeLogError::new("injected record failure"));
            }
            if tags.is_empty() && evict.is_empty() {
                return Ok(None);
            }
            self.acquire_scope_lock(scope).await;
            let ev = {
                let mut map = self.scopes.lock().unwrap();
                let st = Self::ensure_scope(&mut map, scope);
                let from = Revision::format(&st.epoch, st.seq);
                st.seq += 1;
                let rev = Revision::format(&st.epoch, st.seq);
                let ev = ChangeEvent {
                    scope: Some(scope.to_owned()),
                    from: Some(from),
                    rev: Some(rev),
                    tags,
                    evict,
                };
                st.events.push(ev.clone());
                ev
            };
            self.release_scope_lock(scope);
            self.notify(&ev);
            Ok(Some(ev))
        }

        async fn since(
            &self,
            scope: &str,
            after_rev: &str,
        ) -> Result<ReplayResult, ChangeLogError> {
            let mut map = self.scopes.lock().unwrap();
            let st = Self::ensure_scope(&mut map, scope);
            let head = Revision::format(&st.epoch, st.seq);
            let Some(parsed) = Revision::parse(after_rev) else {
                return Ok(ReplayResult::Resync { rev: head });
            };
            if parsed.epoch != st.epoch || parsed.seq > st.seq {
                return Ok(ReplayResult::Resync { rev: head });
            }
            let missed = st
                .events
                .iter()
                .filter(|e| {
                    e.rev
                        .as_deref()
                        .and_then(Revision::parse)
                        .is_some_and(|r| r.seq > parsed.seq)
                })
                .cloned()
                .collect();
            Ok(ReplayResult::Events(missed))
        }

        fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
            let id = u64::from(self.next_sub_id.fetch_add(1, Ordering::SeqCst));
            let scope_owned = scope.to_owned();
            self.subs
                .lock()
                .unwrap()
                .entry(scope_owned.clone())
                .or_default()
                .push((id, listener));
            let subs = Arc::clone(&self.subs);
            SubscriptionGuard::new(move || {
                if let Some(list) = subs.lock().unwrap().get_mut(&scope_owned) {
                    list.retain(|(entry_id, _)| *entry_id != id);
                }
            })
        }

        fn on_committed(&self, event: &ChangeEvent) {
            self.on_committed_calls.fetch_add(1, Ordering::SeqCst);
            self.notify(event);
        }
    }

    struct MvccTx {
        locked_scopes: Vec<String>,
        staged: Vec<(String, String, u64, ChangeEvent)>,
    }

    struct MvccFixture {
        log: Arc<MvccChangeLog>,
    }

    impl TransactionalFixture for MvccFixture {
        type Log = MvccChangeLog;
        type Tx = MvccTx;

        fn changelog(&self) -> &Self::Log {
            &self.log
        }

        async fn begin(&self) -> Result<Self::Tx, ChangeLogError> {
            Ok(MvccTx {
                locked_scopes: Vec::new(),
                staged: Vec::new(),
            })
        }

        async fn record_in_tx(
            &self,
            tx: &mut Self::Tx,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            if tags.is_empty() && evict.is_empty() {
                return Ok(None);
            }
            if !tx.locked_scopes.iter().any(|s| s == scope) {
                self.log.acquire_scope_lock(scope).await;
                tx.locked_scopes.push(scope.to_owned());
            }
            let (epoch, next_seq, ev) = {
                let mut map = self.log.scopes.lock().unwrap();
                let st = MvccChangeLog::ensure_scope(&mut map, scope);
                let base_seq = tx
                    .staged
                    .iter()
                    .rev()
                    .find(|(s, _, _, _)| s == scope)
                    .map_or(st.seq, |(_, _, seq, _)| *seq);
                let next_seq = base_seq + 1;
                let ev = ChangeEvent {
                    scope: Some(scope.to_owned()),
                    from: Some(Revision::format(&st.epoch, base_seq)),
                    rev: Some(Revision::format(&st.epoch, next_seq)),
                    tags,
                    evict,
                };
                (st.epoch.clone(), next_seq, ev)
            };
            tx.staged
                .push((scope.to_owned(), epoch, next_seq, ev.clone()));
            Ok(Some(ev))
        }

        async fn commit(&self, tx: Self::Tx) -> Result<(), ChangeLogError> {
            let committed_events: Vec<ChangeEvent> = {
                let mut map = self.log.scopes.lock().unwrap();
                let mut out = Vec::with_capacity(tx.staged.len());
                for (scope, _epoch, seq, ev) in tx.staged {
                    let st = MvccChangeLog::ensure_scope(&mut map, &scope);
                    st.seq = seq;
                    st.events.push(ev.clone());
                    out.push(ev);
                }
                out
            };
            for scope in tx.locked_scopes {
                self.log.release_scope_lock(&scope);
            }
            for ev in &committed_events {
                self.log.on_committed(ev);
            }
            Ok(())
        }

        async fn rollback(&self, tx: Self::Tx) -> Result<(), ChangeLogError> {
            for scope in tx.locked_scopes {
                self.log.release_scope_lock(&scope);
            }
            Ok(())
        }
    }

    // 1. Valid transactional MVCC fixture passes the entire conformance suite.
    let mvcc_log = Arc::new(MvccChangeLog::new());
    let mvcc_fixture = MvccFixture {
        log: Arc::clone(&mvcc_log),
    };
    block_on(verify_transactional_changelog(
        &mvcc_fixture,
        ConformanceConfig::new().barrier_hold(Duration::from_millis(25)),
    ))
    .expect("valid transactional MVCC fixture must pass conformance suite");

    // 2. Deliberately broken BIGSERIAL fixture (allocates seq without per-scope commit lock)
    // MUST be caught by `reverse_attempted_commit_order_no_gap`!
    struct BrokenBigSerialLog {
        scopes: Arc<Mutex<HashMap<String, (String, u64, Vec<ChangeEvent>)>>>,
        subs: Arc<Mutex<HashMap<String, Vec<(u64, ChangeListener)>>>>,
        next_sub: AtomicU32,
    }
    impl BrokenBigSerialLog {
        fn new() -> Self {
            Self {
                scopes: Arc::new(Mutex::new(HashMap::new())),
                subs: Arc::new(Mutex::new(HashMap::new())),
                next_sub: AtomicU32::new(1),
            }
        }
        fn alloc_seq(&self, scope: &str) -> (String, u64) {
            let mut map = self.scopes.lock().unwrap();
            let entry = map
                .entry(scope.to_owned())
                .or_insert_with(|| ("bs1".to_owned(), 0, Vec::new()));
            entry.1 += 1;
            (entry.0.clone(), entry.1)
        }
    }
    impl ChangeLog for BrokenBigSerialLog {
        fn transactional(&self) -> bool {
            true
        }
        async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
            let mut map = self.scopes.lock().unwrap();
            let entry = map
                .entry(scope.to_owned())
                .or_insert_with(|| ("bs1".to_owned(), 0, Vec::new()));
            let max_committed = entry
                .2
                .iter()
                .filter_map(|e| e.rev.as_deref().and_then(Revision::parse))
                .map(|r| r.seq)
                .max()
                .unwrap_or(0);
            Ok(Revision::format(&entry.0, max_committed))
        }
        async fn record(
            &self,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            if tags.is_empty() && evict.is_empty() {
                return Ok(None);
            }
            let (ep, seq) = self.alloc_seq(scope);
            let ev = ChangeEvent {
                scope: Some(scope.to_owned()),
                from: Some(Revision::format(&ep, seq - 1)),
                rev: Some(Revision::format(&ep, seq)),
                tags,
                evict,
            };
            self.scopes
                .lock()
                .unwrap()
                .get_mut(scope)
                .unwrap()
                .2
                .push(ev.clone());
            let listeners: Vec<_> = self
                .subs
                .lock()
                .unwrap()
                .get(scope)
                .map(|l| l.iter().map(|(_, cb)| Arc::clone(cb)).collect())
                .unwrap_or_default();
            for l in listeners {
                let _ = l(ev.clone());
            }
            Ok(Some(ev))
        }
        async fn since(
            &self,
            scope: &str,
            after_rev: &str,
        ) -> Result<ReplayResult, ChangeLogError> {
            let head = self.head(scope).await?;
            let map = self.scopes.lock().unwrap();
            let Some((ep, _, events)) = map.get(scope) else {
                return Ok(ReplayResult::Resync { rev: head });
            };
            let Some(parsed) = Revision::parse(after_rev) else {
                return Ok(ReplayResult::Resync { rev: head });
            };
            let max_committed = events
                .iter()
                .filter_map(|e| e.rev.as_deref().and_then(Revision::parse))
                .map(|r| r.seq)
                .max()
                .unwrap_or(0);
            if parsed.epoch != *ep || parsed.seq > max_committed {
                return Ok(ReplayResult::Resync { rev: head });
            }
            let mut missed: Vec<_> = events
                .iter()
                .filter(|e| {
                    e.rev
                        .as_deref()
                        .and_then(Revision::parse)
                        .is_some_and(|r| r.seq > parsed.seq)
                })
                .cloned()
                .collect();
            missed.sort_by_key(|e| {
                e.rev
                    .as_deref()
                    .and_then(Revision::parse)
                    .map_or(0, |r| r.seq)
            });
            Ok(ReplayResult::Events(missed))
        }
        fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
            let id = u64::from(self.next_sub.fetch_add(1, Ordering::SeqCst));
            let s = scope.to_owned();
            self.subs
                .lock()
                .unwrap()
                .entry(s.clone())
                .or_default()
                .push((id, listener));
            let subs = Arc::clone(&self.subs);
            SubscriptionGuard::new(move || {
                if let Some(list) = subs.lock().unwrap().get_mut(&s) {
                    list.retain(|(eid, _)| *eid != id);
                }
            })
        }
    }
    struct BrokenFixture(Arc<BrokenBigSerialLog>);
    impl TransactionalFixture for BrokenFixture {
        type Log = BrokenBigSerialLog;
        type Tx = Vec<(String, ChangeEvent)>;
        fn changelog(&self) -> &Self::Log {
            &self.0
        }
        async fn begin(&self) -> Result<Self::Tx, ChangeLogError> {
            Ok(Vec::new())
        }
        async fn record_in_tx(
            &self,
            tx: &mut Self::Tx,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            if tags.is_empty() && evict.is_empty() {
                return Ok(None);
            }
            // BUG: allocates sequence without holding a per-scope lock until commit!
            let (ep, seq) = self.0.alloc_seq(scope);
            let ev = ChangeEvent {
                scope: Some(scope.to_owned()),
                from: Some(Revision::format(&ep, seq - 1)),
                rev: Some(Revision::format(&ep, seq)),
                tags,
                evict,
            };
            tx.push((scope.to_owned(), ev.clone()));
            Ok(Some(ev))
        }
        async fn commit(&self, tx: Self::Tx) -> Result<(), ChangeLogError> {
            let mut map = self.0.scopes.lock().unwrap();
            for (scope, ev) in tx {
                map.get_mut(&scope).unwrap().2.push(ev);
            }
            Ok(())
        }
        async fn rollback(&self, tx: Self::Tx) -> Result<(), ChangeLogError> {
            // Even if rollback tries to decrement only when unused, concurrent BIGSERIAL leaks gaps!
            let mut map = self.0.scopes.lock().unwrap();
            for (scope, ev) in tx {
                if let Some(entry) = map.get_mut(&scope)
                    && let Some(r) = ev.rev.as_deref().and_then(Revision::parse)
                    && entry.1 == r.seq
                {
                    entry.1 -= 1;
                }
            }
            Ok(())
        }
    }
    let broken = BrokenFixture(Arc::new(BrokenBigSerialLog::new()));
    let err = block_on(verify_transactional_changelog(
        &broken,
        ConformanceConfig::new().barrier_hold(Duration::from_millis(25)),
    ))
    .expect_err("broken BIGSERIAL fixture MUST fail conformance");
    assert_eq!(err.check, "reverse_attempted_commit_order_no_gap");

    // 3. Full self-healing `Deps` transactional lifecycle inside a real `Router`!
    #[derive(Clone)]
    struct TxCtx {
        org: String,
        log: Arc<MvccChangeLog>,
    }

    let router_log = Arc::new(MvccChangeLog::new());
    let seen_sync_scope = Arc::new(Mutex::new(None::<String>));
    let sync_scope_capture = Arc::clone(&seen_sync_scope);

    let (procs, _) = Router::<TxCtx>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&router_log)))
        .then(|ctx: TxCtx| async move {
            if ctx.org.is_empty() {
                return Err("denied".to_owned());
            }
            Ok(ctx)
        })
        .freshness_scope(|ctx| FreshnessScope::new(format!("org:{}", ctx.org)).ok())
        .procedure(
            "tx.happy",
            mutation(move |ctx: TxCtx, id: u32, deps: Deps| {
                // Capture `deps.scope()` SYNCHRONOUSLY before creating the async block!
                *sync_scope_capture.lock().unwrap() = deps.scope().map(str::to_owned);
                async move {
                    deps.write(AppTag::Todos(TodoTag::Id(id)));
                    // Non-destructive retry check: calling pending_change() twice returns identical PreparedChange.
                    let first = deps.pending_change().expect("transactional pending change");
                    let second = deps.pending_change().expect("non-destructive retry");
                    assert_eq!(first, second);

                    // Commit inside our MVCC log without calling ChangeLog::record().
                    ctx.log.acquire_scope_lock(&first.scope).await;
                    let (ep, seq) = {
                        let mut map = ctx.log.scopes.lock().unwrap();
                        let st = MvccChangeLog::ensure_scope(&mut map, &first.scope);
                        st.seq += 1;
                        let ev = first.clone().into_event(st.epoch.clone(), st.seq);
                        st.events.push(ev);
                        (st.epoch.clone(), st.seq)
                    };
                    ctx.log.release_scope_lock(&first.scope);
                    deps.mark_committed(first.into_event(ep, seq));
                    Ok::<_, String>(id)
                }
            })
            .writes([AppTag::Todos(TodoTag::Bucket(true))]),
        )
        .mutation(
            "tx.lateDelta",
            |ctx: TxCtx, id: u32, deps: Deps| async move {
                deps.write(AppTag::Todos(TodoTag::Id(id)));
                let pending = deps.pending_change().unwrap();
                ctx.log.acquire_scope_lock(&pending.scope).await;
                let (ep, seq) = {
                    let mut map = ctx.log.scopes.lock().unwrap();
                    let st = MvccChangeLog::ensure_scope(&mut map, &pending.scope);
                    st.seq += 1;
                    let ev = pending.clone().into_event(st.epoch.clone(), st.seq);
                    st.events.push(ev);
                    (st.epoch.clone(), st.seq)
                };
                ctx.log.release_scope_lock(&pending.scope);
                deps.mark_committed(pending.into_event(ep, seq));
                // Late tag & evict added AFTER mark_committed -> self-heals via delta record()!
                deps.write(AppTag::Profile("late"));
                deps.evict(AppTag::Item(id));
                Ok::<_, String>(())
            },
        )
        .mutation(
            "tx.forgotMark",
            |_: TxCtx, id: u32, deps: Deps| async move {
                deps.write(AppTag::Todos(TodoTag::Id(id)));
                let _ = deps.pending_change();
                // Intentionally forgot `deps.mark_committed(...)` -> self-heals via record()!
                Ok::<_, String>(())
            },
        )
        .mutation("tx.badRev", |_: TxCtx, _: (), deps: Deps| async move {
            deps.write(AppTag::Todos(TodoTag::Id(1)));
            deps.evict(AppTag::Item(9));
            let pending = deps.pending_change().unwrap();
            // Pass invalid seq=0 / mismatched scope -> self-heals to wildcard without failing!
            let mut bad = pending.into_event("bad/epoch", 0);
            bad.scope = Some("org:wrong".to_owned());
            deps.mark_committed(bad);
            Ok::<_, String>(())
        })
        .mutation(
            "tx.postCommitErr",
            |ctx: TxCtx, id: u32, deps: Deps| async move {
                deps.write(AppTag::Todos(TodoTag::Id(id)));
                let pending = deps.pending_change().unwrap();
                ctx.log.acquire_scope_lock(&pending.scope).await;
                let (ep, seq) = {
                    let mut map = ctx.log.scopes.lock().unwrap();
                    let st = MvccChangeLog::ensure_scope(&mut map, &pending.scope);
                    st.seq += 1;
                    let ev = pending.clone().into_event(st.epoch.clone(), st.seq);
                    st.events.push(ev);
                    (st.epoch.clone(), st.seq)
                };
                ctx.log.release_scope_lock(&pending.scope);
                deps.mark_committed(pending.into_event(ep, seq));
                Err::<(), String>("post-commit domain error".into())
            },
        )
        .build()
        .unwrap();

    let caller = TestCaller::from_procedures(procs.clone());
    let ctx = TxCtx {
        org: "acme".into(),
        log: Arc::clone(&router_log),
    };
    let sub_events = Arc::new(Mutex::new(Vec::<ChangeEvent>::new()));
    let sub_sink = Arc::clone(&sub_events);
    let _sub = router_log.subscribe(
        "org:acme",
        Arc::new(move |ev| {
            sub_sink.lock().unwrap().push(ev);
            true
        }),
    );

    block_on(async {
        let denied = TxCtx {
            org: String::new(),
            log: router_log.clone(),
        };
        assert!(matches!(
            caller
                .mutation_by_key_fresh::<_, u32, String>(denied, "tx.happy", &42, &[])
                .await,
            Err(rspc::TestError::Middleware { .. })
        ));
        assert_eq!(router_log.on_committed_calls.load(Ordering::SeqCst), 0);
        assert!(seen_sync_scope.lock().unwrap().is_none());

        // 3a. Happy path: 0 record() calls, 1 on_committed() wakeup, sync scope captured!
        let happy = caller
            .mutation_by_key_fresh::<_, u32, String>(ctx.clone(), "tx.happy", &42u32, &[])
            .await
            .unwrap();
        assert_eq!(seen_sync_scope.lock().unwrap().as_deref(), Some("org:acme"));
        assert_eq!(router_log.record_calls.load(Ordering::SeqCst), 0);
        assert_eq!(router_log.on_committed_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sub_events.lock().unwrap().len(), 1);
        let ch = happy.change.unwrap();
        assert_eq!(ch.from.as_deref(), Some("mvcc1:0"));
        assert_eq!(ch.rev.as_deref(), Some("mvcc1:1"));
        assert!(ch.tags.contains(&"AppTag/Todos/Id/42".to_owned()));
        assert!(ch.tags.contains(&"AppTag/Todos/Bucket/true".to_owned()));

        // 3b. Late delta tags: records delta (seq 2) and merges contiguous range :1 -> :3.
        let delta = caller
            .mutation_by_key_fresh::<_, (), String>(ctx.clone(), "tx.lateDelta", &7u32, &[])
            .await
            .unwrap();
        assert_eq!(router_log.record_calls.load(Ordering::SeqCst), 1);
        let dch = delta.change.unwrap();
        assert_eq!(dch.from.as_deref(), Some("mvcc1:1"));
        assert_eq!(dch.rev.as_deref(), Some("mvcc1:3"));
        assert!(dch.tags.contains(&"AppTag/Todos/Id/7".to_owned()));
        assert!(dch.tags.contains(&"AppTag/Profile/late".to_owned()));
        assert!(dch.evict.contains(&"AppTag/Item/7".to_owned()));

        // 3c. Late delta when record() fails: does NOT 500 committed tx; widens to "*" + keeps evict!
        router_log.fail_record.store(true, Ordering::SeqCst);
        let healed_delta = caller
            .mutation_by_key_fresh::<_, (), String>(ctx.clone(), "tx.lateDelta", &8u32, &[])
            .await
            .unwrap();
        router_log.fail_record.store(false, Ordering::SeqCst);
        let hch = healed_delta.change.unwrap();
        assert_eq!(hch.scope.as_deref(), Some("org:acme"));
        assert!(hch.rev.is_none());
        assert_eq!(hch.tags, vec!["*"]);
        assert!(hch.evict.contains(&"AppTag/Item/8".to_owned()));

        // 3d. Forgotten mark_committed(): falls back to ChangeLog::record() automatically.
        let before_rec = router_log.record_calls.load(Ordering::SeqCst);
        let forgot = caller
            .mutation_by_key_fresh::<_, (), String>(ctx.clone(), "tx.forgotMark", &99u32, &[])
            .await
            .unwrap();
        assert_eq!(
            router_log.record_calls.load(Ordering::SeqCst),
            before_rec + 1
        );
        let fch = forgot.change.unwrap();
        assert!(fch.rev.is_some());
        assert!(fch.tags.contains(&"AppTag/Todos/Id/99".to_owned()));

        // 3e. Malformed rev/scope in mark_committed(): degrades to wildcard without failing!
        let bad = caller
            .mutation_by_key_fresh::<_, (), String>(ctx.clone(), "tx.badRev", &(), &[])
            .await
            .unwrap();
        let bch = bad.change.unwrap();
        assert_eq!(bch.scope.as_deref(), Some("org:acme"));
        assert!(bch.rev.is_none() && bch.from.is_none());
        assert_eq!(bch.tags, vec!["*"]);
        assert!(bch.evict.contains(&"AppTag/Item/9".to_owned()));

        // 3f. Domain Err after mark_committed(): error frame STILL carries committed `change`!
        let stream = procs
            .get("tx.postCommitErr")
            .unwrap()
            .exec_with_deserializer(ctx.clone(), serde_json::json!(55));
        let frame = rspc_protocol::Call::new(stream, rspc_procedure::ProcedureKind::Mutation, None)
            .unary(None::<std::future::Pending<()>>)
            .await;
        assert_eq!(frame.outcome, rspc_protocol::Outcome::Domain);
        let err_ch = frame
            .change
            .as_ref()
            .expect("committed change must attach to error frame");
        assert!(err_ch.tags.contains(&"AppTag/Todos/Id/55".to_owned()));
        let parsed: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["error"], "post-commit domain error");
        assert_eq!(parsed["change"]["tags"][0], "AppTag/Todos/Id/55");

        // 3g. Non-transactional ChangeLog: `deps.pending_change()` returns None.
        let non_tx_caller = TestCaller::new(
            Router::<()>::new()
                .freshness(Freshness::in_memory())
                .freshness_scope(|_| Some(FreshnessScope::shared()))
                .mutation("check", |_: (), deps: Deps| async move {
                    deps.write(AppTag::Todos(TodoTag::Id(1)));
                    Ok::<_, String>(deps.pending_change().is_some())
                }),
        )
        .unwrap();
        let had_pending = non_tx_caller
            .mutation_by_key::<_, bool, String>((), "check", &())
            .await
            .unwrap();
        assert!(!had_pending);
    });
}

#[test]
fn transactional_deps_protocol_antithesis_fault_injection_sim() {
    use rspc::freshness::{ChangeListener, Revision, SubscriptionGuard};
    use rspc_procedure::freshness::tags_hit;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::{AtomicBool, AtomicU8};

    #[derive(Clone, Copy, Debug)]
    enum PostCommitFault {
        None,
        DomainErr,
        Lim02Oversized,
    }

    #[derive(Clone, Copy, Debug)]
    enum BadMarkKind {
        SeqZero,
        InvalidEpoch,
        WrongScope,
    }

    #[derive(Clone, Copy, Debug)]
    enum SimStep {
        TxCommit {
            item: u32,
            late_item: Option<u32>,
            late_evict_secret: bool,
            fail_delta: bool,
            timeout_delta: bool,
            interleave_item: Option<u32>,
            fault: PostCommitFault,
        },
        TxRetryCommit {
            item: u32,
            retries: u8,
        },
        TxRollback {
            item: u32,
        },
        ForgotMark {
            item: u32,
        },
        BadMark {
            item: u32,
            kind: BadMarkKind,
        },
        DoubleMark {
            item1: u32,
            item2: u32,
            interleave_item: Option<u32>,
        },
        TxRevokeSecret {
            post_commit_err: bool,
        },
        RegrantSecret,
        OrdinaryWrite {
            item: u32,
        },
        DrainSse,
        RefreshDirtyQueries,
    }

    #[derive(Clone)]
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            self.0 = x;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        }
        fn range(&mut self, n: usize) -> usize {
            (self.next_u64() as usize) % n
        }
        fn chance(&mut self, num: usize, den: usize) -> bool {
            self.range(den) < num
        }
    }

    struct Catalog {
        always_count: usize,
        sometimes: HashMap<&'static str, usize>,
    }
    impl Catalog {
        fn new() -> Self {
            Self {
                always_count: 0,
                sometimes: HashMap::new(),
            }
        }
        fn always(
            &mut self,
            id: &'static str,
            ok: bool,
            detail: impl FnOnce() -> String,
        ) -> Result<(), String> {
            self.always_count += 1;
            if ok {
                Ok(())
            } else {
                Err(format!("[ALWAYS violated: {id}] {}", detail()))
            }
        }
        fn sometimes(&mut self, id: &'static str) {
            *self.sometimes.entry(id).or_insert(0) += 1;
        }
    }

    // Mode 0 = normal, 1 = fail record(), 2 = hang record() forever (timeout).
    struct SimLog {
        epoch: String,
        seq: Mutex<u64>,
        events: Mutex<Vec<ChangeEvent>>,
        record_mode: AtomicU8,
        record_calls: AtomicU32,
        on_committed_calls: AtomicU32,
        interleave_before_record: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl SimLog {
        fn new() -> Self {
            Self {
                epoch: "sim1".to_owned(),
                seq: Mutex::new(0),
                events: Mutex::new(Vec::new()),
                record_mode: AtomicU8::new(0),
                record_calls: AtomicU32::new(0),
                on_committed_calls: AtomicU32::new(0),
                interleave_before_record: Mutex::new(None),
            }
        }
        fn head_seq(&self) -> u64 {
            *self.seq.lock().unwrap()
        }
        fn commit_in_tx(
            &self,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> (String, u64) {
            let mut seq = self.seq.lock().unwrap();
            let from = Revision::format(&self.epoch, *seq);
            *seq += 1;
            let cur = *seq;
            let rev = Revision::format(&self.epoch, cur);
            self.events.lock().unwrap().push(ChangeEvent {
                scope: Some(scope.to_owned()),
                from: Some(from),
                rev: Some(rev),
                tags,
                evict,
            });
            (self.epoch.clone(), cur)
        }
    }
    impl ChangeLog for SimLog {
        fn transactional(&self) -> bool {
            true
        }
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            Ok(Revision::format(&self.epoch, self.head_seq()))
        }
        async fn record(
            &self,
            scope: &str,
            tags: Vec<String>,
            evict: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            self.record_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(hook) = self.interleave_before_record.lock().unwrap().take() {
                hook();
            }
            match self.record_mode.load(Ordering::SeqCst) {
                1 => return Err(ChangeLogError::new("injected delta record error")),
                2 => std::future::pending::<()>().await,
                _ => {}
            }
            if tags.is_empty() && evict.is_empty() {
                return Ok(None);
            }
            let (ep, cur) = self.commit_in_tx(scope, tags.clone(), evict.clone());
            Ok(Some(ChangeEvent {
                scope: Some(scope.to_owned()),
                from: Some(Revision::format(&ep, cur - 1)),
                rev: Some(Revision::format(&ep, cur)),
                tags,
                evict,
            }))
        }
        async fn since(&self, _: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> {
            let head_seq = self.head_seq();
            let head = Revision::format(&self.epoch, head_seq);
            let Some(parsed) = Revision::parse(after_rev) else {
                return Ok(ReplayResult::Resync { rev: head });
            };
            if parsed.epoch != self.epoch || parsed.seq > head_seq {
                return Ok(ReplayResult::Resync { rev: head });
            }
            let missed = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| {
                    e.rev
                        .as_deref()
                        .and_then(Revision::parse)
                        .is_some_and(|r| r.seq > parsed.seq)
                })
                .cloned()
                .collect();
            Ok(ReplayResult::Events(missed))
        }
        fn subscribe(&self, _: &str, _: ChangeListener) -> SubscriptionGuard {
            SubscriptionGuard::noop()
        }
        fn on_committed(&self, _: &ChangeEvent) {
            self.on_committed_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct SimDb {
        items: [u32; 3],
        secret: Option<u32>,
        secret_gen: u32,
        // Ground-truth oracle: for each committed seq, which tags were mutated/evicted in DB.
        seq_mutations: BTreeMap<u64, Vec<String>>,
    }

    #[derive(Clone)]
    struct SimCtx {
        db: Arc<Mutex<SimDb>>,
        log: Arc<SimLog>,
        // Per-step config passed into handlers via context to keep Procedure signatures simple.
        step_cfg: Arc<Mutex<Option<SimStep>>>,
        saw_sync_scope: Arc<AtomicBool>,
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

    /// Linearizable client cache model enforcing exact freshness-machine semantics.
    struct ClientCacheModel {
        scope_rev: Option<u64>,
        items: [(u32, bool); 3],     // (cached_v, dirty)
        secret: (Option<u32>, bool), // (cached_secret, dirty)
        secret_evicted: bool,
    }

    impl ClientCacheModel {
        fn new() -> Self {
            Self {
                scope_rev: Some(0),
                items: [(1, false), (1, false), (1, false)],
                secret: (Some(1), false),
                secret_evicted: false,
            }
        }

        fn apply_change(
            &mut self,
            change: &ChangeEvent,
            oracle_seqs: &BTreeMap<u64, Vec<String>>,
            cat: &mut Catalog,
        ) -> Result<(), String> {
            // Check eviction FIRST (evict dominates everything).
            let sec_tag = vec!["AppTag/Profile/secret".to_owned()];
            if tags_hit(&sec_tag, &change.evict) {
                self.secret = (None, true);
                self.secret_evicted = true;
            } else if tags_hit(&sec_tag, &change.tags) {
                self.secret.1 = true;
            }
            for idx in 0..3u32 {
                let qtag = vec![format!("AppTag/Todos/Id/{}", idx + 1)];
                if tags_hit(&qtag, &change.evict) || tags_hit(&qtag, &change.tags) {
                    self.items[idx as usize].1 = true;
                }
            }

            let parsed_from = change.from.as_deref().and_then(Revision::parse);
            let parsed_rev = change.rev.as_deref().and_then(Revision::parse);
            match (self.scope_rev, parsed_from, parsed_rev) {
                (Some(cur), Some(f), Some(r)) if f.epoch == "sim1" && r.epoch == "sim1" => {
                    if f.seq == cur && r.seq > cur {
                        // CRITICAL SAFETY INVARIANT: when client advances contiguously `cur -> r.seq`
                        // WITHOUT detecting a gap, EVERY DB mutation in `(cur, r.seq]` MUST be covered
                        // by `change.tags` or `change.evict`!
                        for seq in (cur + 1)..=r.seq {
                            if let Some(mutated_tags) = oracle_seqs.get(&seq) {
                                for mtag in mutated_tags {
                                    let covered =
                                        tags_hit(std::slice::from_ref(mtag), &change.tags)
                                            || tags_hit(std::slice::from_ref(mtag), &change.evict);
                                    cat.always(
                                        "never_skip_intervening_writer",
                                        covered,
                                        || {
                                            format!(
                                                "contiguous advance {cur}->{} skipped mutation `{mtag}` at seq {seq} (change={change:?})",
                                                r.seq
                                            )
                                        },
                                    )?;
                                }
                            }
                        }
                        self.scope_rev = Some(r.seq);
                    } else if f.seq > cur {
                        // Gap detected! Client keeps watermark at `cur` so SSE replay catches `(cur, f.seq]`
                        // and marks unknown intervening state via SSE drain later.
                    }
                }
                (_, _, None) => {
                    // Unversioned / degraded wildcard change: verify it widened conservatively!
                    // Keep `scope_rev` unchanged so SSE replay still replays any missed events.
                    if change.tags.iter().any(|t| t == "*") {
                        for entry in &mut self.items {
                            entry.1 = true;
                        }
                        self.secret.1 = true;
                    }
                }
                _ => {
                    // Resync conservatively.
                    for entry in &mut self.items {
                        entry.1 = true;
                    }
                    self.secret.1 = true;
                }
            }
            Ok(())
        }

        fn mark_all_dirty(&mut self, head: u64) {
            for entry in &mut self.items {
                entry.1 = true;
            }
            self.secret.1 = true;
            self.scope_rev = Some(head);
        }
    }

    fn execute_sim(steps: &[SimStep], cat: &mut Catalog) -> Result<(), String> {
        let log = Arc::new(SimLog::new());
        let db = Arc::new(Mutex::new(SimDb {
            items: [1, 1, 1],
            secret: Some(1),
            secret_gen: 1,
            seq_mutations: BTreeMap::new(),
        }));
        let step_cfg = Arc::new(Mutex::new(None));
        let saw_sync_scope = Arc::new(AtomicBool::new(false));

        let (procs, _) = Router::<SimCtx>::new()
            .freshness(Freshness::with_changelog(Arc::clone(&log)))
            .freshness_scope(|_: &SimCtx| FreshnessScope::new("org:sim").ok())
            .query("item.get", |ctx: SimCtx, id: u32, deps: Deps| async move {
                deps.read(AppTag::Todos(TodoTag::Id(id)));
                let db = ctx.db.lock().unwrap();
                Ok::<_, String>(db.items[(id - 1) as usize])
            })
            .query("secret.get", |ctx: SimCtx, deps: Deps| async move {
                deps.read(AppTag::Profile("secret"));
                let db = ctx.db.lock().unwrap();
                db.secret.ok_or_else(|| "revoked".to_owned())
            })
            .mutation("sim.run", |ctx: SimCtx, _: (), deps: Deps| {
                if deps.scope() == Some("org:sim") {
                    ctx.saw_sync_scope.store(true, Ordering::SeqCst);
                }
                async move {
                    let step = ctx.step_cfg.lock().unwrap().take().unwrap();
                    match step {
                        SimStep::TxCommit {
                            item,
                            late_item,
                            late_evict_secret,
                            fail_delta,
                            timeout_delta,
                            interleave_item,
                            fault,
                        } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item)));
                            let pending = deps.pending_change().unwrap();
                            let (ep, seq) = {
                                let mut db = ctx.db.lock().unwrap();
                                db.items[(item - 1) as usize] += 1;
                                let (ep, seq) = ctx.log.commit_in_tx(
                                    &pending.scope,
                                    pending.tags.clone(),
                                    pending.evict.clone(),
                                );
                                db.seq_mutations
                                    .insert(seq, vec![format!("AppTag/Todos/Id/{item}")]);
                                (ep, seq)
                            };
                            deps.mark_committed(pending.into_event(ep, seq));

                            if let Some(other) = interleave_item {
                                let db_clone = Arc::clone(&ctx.db);
                                let log_clone = Arc::clone(&ctx.log);
                                *ctx.log.interleave_before_record.lock().unwrap() =
                                    Some(Box::new(move || {
                                        let mut db = db_clone.lock().unwrap();
                                        db.items[(other - 1) as usize] += 1;
                                        let tag = format!("AppTag/Todos/Id/{other}");
                                        let (_, s) = log_clone.commit_in_tx(
                                            "org:sim",
                                            vec![tag.clone()],
                                            vec![],
                                        );
                                        db.seq_mutations.insert(s, vec![tag]);
                                    }));
                            }
                            if let Some(li) = late_item {
                                ctx.db.lock().unwrap().items[(li - 1) as usize] += 1;
                                deps.write(AppTag::Todos(TodoTag::Id(li)));
                            }
                            if late_evict_secret {
                                ctx.db.lock().unwrap().secret = None;
                                deps.evict(AppTag::Profile("secret"));
                            }
                            if fail_delta {
                                ctx.log.record_mode.store(1, Ordering::SeqCst);
                            } else if timeout_delta {
                                ctx.log.record_mode.store(2, Ordering::SeqCst);
                            }
                            match fault {
                                PostCommitFault::None => Ok::<_, String>("ok".to_owned()),
                                PostCommitFault::DomainErr => Err("post-commit-err".to_owned()),
                                PostCommitFault::Lim02Oversized => Ok("x".repeat(256)),
                            }
                        }
                        SimStep::TxRetryCommit { item, retries } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item)));
                            let mut last = deps.pending_change().unwrap();
                            for _ in 0..retries {
                                let again = deps.pending_change().unwrap();
                                if last != again {
                                    return Err(format!(
                                        "non-destructive pending_change mismatch: {last:?} vs {again:?}"
                                    ));
                                }
                                last = again;
                            }
                            let (ep, seq) = {
                                let mut db = ctx.db.lock().unwrap();
                                db.items[(item - 1) as usize] += 1;
                                let (ep, seq) = ctx.log.commit_in_tx(
                                    &last.scope,
                                    last.tags.clone(),
                                    last.evict.clone(),
                                );
                                db.seq_mutations
                                    .insert(seq, vec![format!("AppTag/Todos/Id/{item}")]);
                                (ep, seq)
                            };
                            deps.mark_committed(last.into_event(ep, seq));
                            Ok("ok".to_owned())
                        }
                        SimStep::TxRollback { item } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item)));
                            let _ = deps.pending_change();
                            Err("rolled-back".to_owned())
                        }
                        SimStep::ForgotMark { item } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item)));
                            let _ = deps.pending_change();
                            ctx.db.lock().unwrap().items[(item - 1) as usize] += 1;
                            Ok("ok".to_owned())
                        }
                        SimStep::BadMark { item, kind } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item)));
                            let pending = deps.pending_change().unwrap();
                            let (ep, seq) = {
                                let mut db = ctx.db.lock().unwrap();
                                db.items[(item - 1) as usize] += 1;
                                let (ep, seq) = ctx.log.commit_in_tx(
                                    &pending.scope,
                                    pending.tags.clone(),
                                    pending.evict.clone(),
                                );
                                db.seq_mutations
                                    .insert(seq, vec![format!("AppTag/Todos/Id/{item}")]);
                                (ep, seq)
                            };
                            let mut ev = match kind {
                                BadMarkKind::SeqZero => pending.into_event(ep, 0),
                                BadMarkKind::InvalidEpoch => pending.into_event("bad/ep", seq),
                                BadMarkKind::WrongScope => {
                                    let mut e = pending.into_event(ep, seq);
                                    e.scope = Some("org:wrong".to_owned());
                                    e
                                }
                            };
                            if matches!(kind, BadMarkKind::WrongScope) {
                                ev.scope = Some("org:wrong".to_owned());
                            }
                            deps.mark_committed(ev);
                            Ok("ok".to_owned())
                        }
                        SimStep::DoubleMark {
                            item1,
                            item2,
                            interleave_item,
                        } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item1)));
                            let p1 = deps.pending_change().unwrap();
                            let (ep1, s1) = {
                                let mut db = ctx.db.lock().unwrap();
                                db.items[(item1 - 1) as usize] += 1;
                                let (ep, s) = ctx.log.commit_in_tx(
                                    &p1.scope,
                                    p1.tags.clone(),
                                    p1.evict.clone(),
                                );
                                db.seq_mutations
                                    .insert(s, vec![format!("AppTag/Todos/Id/{item1}")]);
                                (ep, s)
                            };
                            deps.mark_committed(p1.into_event(ep1, s1));

                            if let Some(other) = interleave_item {
                                let mut db = ctx.db.lock().unwrap();
                                db.items[(other - 1) as usize] += 1;
                                let tag = format!("AppTag/Todos/Id/{other}");
                                let (_, s) =
                                    ctx.log.commit_in_tx("org:sim", vec![tag.clone()], vec![]);
                                db.seq_mutations.insert(s, vec![tag]);
                            }

                            deps.write(AppTag::Todos(TodoTag::Id(item2)));
                            let p2 = deps.pending_change().unwrap();
                            let (ep2, s2) = {
                                let mut db = ctx.db.lock().unwrap();
                                db.items[(item2 - 1) as usize] += 1;
                                let (ep, s) = ctx.log.commit_in_tx(
                                    &p2.scope,
                                    p2.tags.clone(),
                                    p2.evict.clone(),
                                );
                                db.seq_mutations
                                    .insert(s, vec![format!("AppTag/Todos/Id/{item2}")]);
                                (ep, s)
                            };
                            deps.mark_committed(p2.into_event(ep2, s2));
                            Ok("ok".to_owned())
                        }
                        SimStep::TxRevokeSecret { post_commit_err } => {
                            deps.evict(AppTag::Profile("secret"));
                            let pending = deps.pending_change().unwrap();
                            let (ep, seq) = {
                                let mut db = ctx.db.lock().unwrap();
                                db.secret = None;
                                let (ep, seq) = ctx.log.commit_in_tx(
                                    &pending.scope,
                                    pending.tags.clone(),
                                    pending.evict.clone(),
                                );
                                db.seq_mutations
                                    .insert(seq, vec!["AppTag/Profile/secret".to_owned()]);
                                (ep, seq)
                            };
                            deps.mark_committed(pending.into_event(ep, seq));
                            if post_commit_err {
                                Err("post-commit-revoke".to_owned())
                            } else {
                                Ok("ok".to_owned())
                            }
                        }
                        SimStep::RegrantSecret => {
                            deps.write(AppTag::Profile("secret"));
                            let mut db = ctx.db.lock().unwrap();
                            db.secret_gen += 1;
                            db.secret = Some(db.secret_gen);
                            Ok("ok".to_owned())
                        }
                        SimStep::OrdinaryWrite { item } => {
                            deps.write(AppTag::Todos(TodoTag::Id(item)));
                            ctx.db.lock().unwrap().items[(item - 1) as usize] += 1;
                            Ok("ok".to_owned())
                        }
                        SimStep::DrainSse | SimStep::RefreshDirtyQueries => unreachable!(),
                    }
                }
            })
            .build()
            .unwrap();

        let ctx = SimCtx {
            db: Arc::clone(&db),
            log: Arc::clone(&log),
            step_cfg: Arc::clone(&step_cfg),
            saw_sync_scope: Arc::clone(&saw_sync_scope),
        };
        let mut cache = ClientCacheModel::new();
        let caller = TestCaller::from_procedures(procs.clone());

        block_on(async {
            for &step in steps {
                log.record_mode.store(0, Ordering::SeqCst);
                *log.interleave_before_record.lock().unwrap() = None;

                match step {
                    SimStep::DrainSse => {
                        let cursor = format!("sim1:{}", cache.scope_rev.unwrap_or(0));
                        match log.since("org:sim", &cursor).await.unwrap() {
                            ReplayResult::Events(evs) => {
                                let oracle = db.lock().unwrap().seq_mutations.clone();
                                for ev in &evs {
                                    cache.apply_change(ev, &oracle, cat)?;
                                }
                            }
                            ReplayResult::Resync { rev } => {
                                let parsed = Revision::parse(&rev).unwrap();
                                cache.mark_all_dirty(parsed.seq);
                            }
                        }
                    }
                    SimStep::RefreshDirtyQueries => {
                        for id in 1..=3u32 {
                            if cache.items[(id - 1) as usize].1 {
                                let res = caller
                                    .query_by_key_fresh::<_, u32, String>(
                                        ctx.clone(),
                                        "item.get",
                                        &id,
                                        None,
                                        &[],
                                    )
                                    .await
                                    .map_err(|e| format!("item.get failed: {e:?}"))?;
                                cache.items[(id - 1) as usize] = (*res.data().unwrap(), false);
                            }
                        }
                        if cache.secret.1 {
                            match caller
                                .query_by_key_fresh::<_, u32, String>(
                                    ctx.clone(),
                                    "secret.get",
                                    &(),
                                    None,
                                    &[],
                                )
                                .await
                            {
                                Ok(res) => {
                                    cache.secret = (Some(*res.data().unwrap()), false);
                                    cache.secret_evicted = false;
                                }
                                Err(rspc::TestError::Domain(_)) => {
                                    cache.secret = (None, false);
                                }
                                Err(other) => {
                                    return Err(format!("secret.get unexpected err: {other:?}"));
                                }
                            }
                        }
                    }
                    _ => {
                        let head_before = log.head_seq();
                        let rec_before = log.record_calls.load(Ordering::SeqCst);
                        *step_cfg.lock().unwrap() = Some(step);
                        let limit = matches!(
                            step,
                            SimStep::TxCommit {
                                fault: PostCommitFault::Lim02Oversized,
                                ..
                            }
                        )
                        .then_some(48);
                        let timeout = matches!(
                            step,
                            SimStep::TxCommit {
                                timeout_delta: true,
                                ..
                            }
                        )
                        .then_some(FireAfterPolls(2));

                        let stream = procs
                            .get("sim.run")
                            .unwrap()
                            .exec_with_deserializer(ctx.clone(), serde_json::Value::Null);
                        let frame = rspc_protocol::Call::new(
                            stream,
                            rspc_procedure::ProcedureKind::Mutation,
                            limit,
                        )
                        .unary(timeout)
                        .await;
                        log.record_mode.store(0, Ordering::SeqCst);

                        // Sync oracle for events recorded via `ChangeLog::record()` using the
                        // actual per-seq event stored in `SimLog` (not the merged frame.change).
                        {
                            let evs = log.events.lock().unwrap();
                            let mut d = db.lock().unwrap();
                            for ev in evs.iter() {
                                if let Some(r) = ev.rev.as_deref().and_then(Revision::parse) {
                                    d.seq_mutations.entry(r.seq).or_insert_with(|| {
                                        let mut all = ev.tags.clone();
                                        all.extend(ev.evict.clone());
                                        all
                                    });
                                }
                            }
                        }

                        match step {
                            SimStep::TxRollback { .. } => {
                                cat.always(
                                    "uncommitted_rollback_never_leaks",
                                    frame.change.is_none() && log.head_seq() == head_before,
                                    || {
                                        format!(
                                            "rollback leaked change={:?} head {}->{}",
                                            frame.change,
                                            head_before,
                                            log.head_seq()
                                        )
                                    },
                                )?;
                                cat.sometimes("tx-rollback-no-leak");
                            }
                            SimStep::TxCommit {
                                late_item,
                                late_evict_secret,
                                fail_delta,
                                timeout_delta,
                                interleave_item,
                                fault,
                                ..
                            } => {
                                cat.always(
                                    "committed_tx_always_emits_change",
                                    frame.change.is_some(),
                                    || format!("missing change on committed tx step={step:?} frame={frame:?}"),
                                )?;
                                let has_late = late_item.is_some() || late_evict_secret;
                                if !has_late && matches!(fault, PostCommitFault::None) {
                                    cat.always(
                                        "tx_happy_skips_record",
                                        log.record_calls.load(Ordering::SeqCst) == rec_before,
                                        || {
                                            "happy tx unexpectedly called ChangeLog::record()"
                                                .into()
                                        },
                                    )?;
                                    cat.sometimes("tx-happy-zero-record");
                                }
                                if has_late && matches!(fault, PostCommitFault::None) {
                                    if fail_delta {
                                        cat.always(
                                            "failed_delta_heals_without_500",
                                            frame.outcome == rspc_protocol::Outcome::Ok
                                                && frame
                                                    .change
                                                    .as_ref()
                                                    .is_some_and(|c| c.tags == vec!["*"]),
                                            || {
                                                format!(
                                                    "failed delta did not heal cleanly: {frame:?}"
                                                )
                                            },
                                        )?;
                                        cat.sometimes("late-delta-record-failed-healed");
                                    } else if timeout_delta {
                                        cat.always(
                                            "timeout_delta_heals_without_504",
                                            frame.outcome == rspc_protocol::Outcome::Ok
                                                && frame
                                                    .change
                                                    .as_ref()
                                                    .is_some_and(|c| c.tags == vec!["*"]),
                                            || {
                                                format!(
                                                    "timeout delta did not heal cleanly: {frame:?}"
                                                )
                                            },
                                        )?;
                                        cat.sometimes("late-delta-record-timeout-healed");
                                    } else {
                                        cat.sometimes("late-delta-merged");
                                        if interleave_item.is_some() {
                                            cat.sometimes("late-delta-intervening-gap-preserved");
                                        }
                                    }
                                }
                                match fault {
                                    PostCommitFault::DomainErr => {
                                        cat.always(
                                            "post_commit_domain_err_outcome",
                                            frame.outcome == rspc_protocol::Outcome::Domain
                                                && frame.json.contains("\"change\""),
                                            || format!("bad post-commit domain frame: {frame:?}"),
                                        )?;
                                        cat.sometimes("post-commit-domain-err-carried-change");
                                    }
                                    PostCommitFault::Lim02Oversized => {
                                        cat.always(
                                            "post_commit_lim02_outcome",
                                            frame.outcome == rspc_protocol::Outcome::Internal
                                                && frame.json.contains("\"change\""),
                                            || format!("bad post-commit LIM-02 frame: {frame:?}"),
                                        )?;
                                        cat.sometimes("post-commit-lim02-carried-change");
                                    }
                                    PostCommitFault::None => {}
                                }
                            }
                            SimStep::TxRetryCommit { .. } => {
                                cat.sometimes("tx-retry-pending-change");
                            }
                            SimStep::ForgotMark { .. } => {
                                cat.always(
                                    "forgot_mark_self_heals",
                                    frame.change.is_some()
                                        && log.record_calls.load(Ordering::SeqCst)
                                            == rec_before + 1,
                                    || format!("forgot mark did not self-heal: {frame:?}"),
                                )?;
                                cat.sometimes("forgot-mark-self-healed");
                            }
                            SimStep::BadMark { item, kind } => {
                                let expected_tag = format!("AppTag/Todos/Id/{item}");
                                cat.always(
                                    "bad_mark_degrades_safely",
                                    frame.outcome == rspc_protocol::Outcome::Ok
                                        && frame.change.as_ref().is_some_and(|c| {
                                            c.rev.is_none()
                                                && c.from.is_none()
                                                && match kind {
                                                    BadMarkKind::WrongScope => c.tags == vec!["*"],
                                                    BadMarkKind::SeqZero
                                                    | BadMarkKind::InvalidEpoch => {
                                                        c.tags == vec!["*"]
                                                            || c.tags.contains(&expected_tag)
                                                    }
                                                }
                                        }),
                                    || format!("bad mark did not degrade safely: {frame:?}"),
                                )?;
                                if matches!(kind, BadMarkKind::WrongScope) {
                                    cat.sometimes("bad-mark-widened-wildcard");
                                }
                            }
                            SimStep::DoubleMark {
                                interleave_item, ..
                            } => {
                                cat.sometimes("double-mark-merged");
                                if interleave_item.is_some() {
                                    cat.sometimes("double-mark-intervening-gap-preserved");
                                }
                            }
                            SimStep::TxRevokeSecret {
                                post_commit_err: true,
                            } => {
                                cat.sometimes("post-commit-evict-on-err");
                            }
                            _ => {}
                        }

                        if let Some(ref ch) = frame.change {
                            let oracle = db.lock().unwrap().seq_mutations.clone();
                            cache.apply_change(ch, &oracle, cat)?;
                            if matches!(step, SimStep::TxRevokeSecret { .. }) {
                                cat.always(
                                    "committed_evict_never_lost",
                                    cache.secret_evicted && cache.secret.0.is_none(),
                                    || {
                                        "committed secret eviction did not purge client cache"
                                            .into()
                                    },
                                )?;
                            }
                            if matches!(
                                step,
                                SimStep::TxCommit {
                                    late_evict_secret: true,
                                    fault: PostCommitFault::None,
                                    ..
                                }
                            ) {
                                cat.always(
                                    "late_evict_never_lost_even_on_delta_failure",
                                    cache.secret_evicted && cache.secret.0.is_none(),
                                    || format!("late secret evict lost on frame={frame:?}"),
                                )?;
                            }
                        }
                    }
                }
            }

            // Quiescence drain: replay any remaining SSE events, refresh dirty entries, assert oracle!
            let cursor = format!("sim1:{}", cache.scope_rev.unwrap_or(0));
            match log.since("org:sim", &cursor).await.unwrap() {
                ReplayResult::Events(evs) => {
                    let oracle = db.lock().unwrap().seq_mutations.clone();
                    for ev in &evs {
                        cache.apply_change(ev, &oracle, cat)?;
                    }
                }
                ReplayResult::Resync { rev } => {
                    let parsed = Revision::parse(&rev).unwrap();
                    cache.mark_all_dirty(parsed.seq);
                }
            }
            for id in 1..=3u32 {
                if cache.items[(id - 1) as usize].1 {
                    let res = caller
                        .query_by_key_fresh::<_, u32, String>(
                            ctx.clone(),
                            "item.get",
                            &id,
                            None,
                            &[],
                        )
                        .await
                        .unwrap();
                    cache.items[(id - 1) as usize] = (*res.data().unwrap(), false);
                }
            }
            if cache.secret.1 {
                match caller
                    .query_by_key_fresh::<_, u32, String>(ctx.clone(), "secret.get", &(), None, &[])
                    .await
                {
                    Ok(res) => cache.secret = (Some(*res.data().unwrap()), false),
                    Err(rspc::TestError::Domain(_)) => cache.secret = (None, false),
                    Err(other) => return Err(format!("quiescence secret err: {other:?}")),
                }
            }

            let truth = db.lock().unwrap();
            for idx in 0..3 {
                cat.always(
                    "oracle_items_converged",
                    cache.items[idx].0 == truth.items[idx],
                    || {
                        format!(
                            "item {} diverged: cache={} db={}",
                            idx + 1,
                            cache.items[idx].0,
                            truth.items[idx]
                        )
                    },
                )?;
            }
            cat.always(
                "oracle_secret_converged",
                cache.secret.0 == truth.secret,
                || {
                    format!(
                        "secret diverged: cache={:?} db={:?}",
                        cache.secret.0, truth.secret
                    )
                },
            )?;
            cat.always(
                "sync_scope_always_visible",
                steps
                    .iter()
                    .all(|s| matches!(s, SimStep::DrainSse | SimStep::RefreshDirtyQueries))
                    || saw_sync_scope.load(Ordering::SeqCst),
                || "deps.scope() was not visible synchronously inside handler closure".into(),
            )?;
            Ok(())
        })
    }

    fn gen_steps(seed: u64, len: usize) -> Vec<SimStep> {
        let mut rng = Rng(seed);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let item = (rng.range(3) + 1) as u32;
            let step = match rng.range(12) {
                0..=2 => {
                    let has_late = rng.chance(1, 2);
                    let fault = match rng.range(4) {
                        0 => PostCommitFault::DomainErr,
                        1 => PostCommitFault::Lim02Oversized,
                        _ => PostCommitFault::None,
                    };
                    // Note: late delta only runs on Ok frames (errors don't run post-handler record).
                    let late_item = (has_late && matches!(fault, PostCommitFault::None))
                        .then_some((item % 3) + 1);
                    let late_evict_secret =
                        has_late && matches!(fault, PostCommitFault::None) && rng.chance(1, 3);
                    let fail_delta = (late_item.is_some() || late_evict_secret) && rng.chance(1, 4);
                    let timeout_delta = (late_item.is_some() || late_evict_secret)
                        && !fail_delta
                        && rng.chance(1, 4);
                    let interleave_item = ((late_item.is_some() || late_evict_secret)
                        && !fail_delta
                        && !timeout_delta
                        && rng.chance(1, 2))
                    .then_some(((item + 1) % 3) + 1);
                    SimStep::TxCommit {
                        item,
                        late_item,
                        late_evict_secret,
                        fail_delta,
                        timeout_delta,
                        interleave_item,
                        fault,
                    }
                }
                3 => SimStep::TxRetryCommit {
                    item,
                    retries: (rng.range(3) + 1) as u8,
                },
                4 => SimStep::TxRollback { item },
                5 => SimStep::ForgotMark { item },
                6 => SimStep::BadMark {
                    item,
                    kind: match rng.range(3) {
                        0 => BadMarkKind::SeqZero,
                        1 => BadMarkKind::InvalidEpoch,
                        _ => BadMarkKind::WrongScope,
                    },
                },
                7 => SimStep::DoubleMark {
                    item1: item,
                    item2: (item % 3) + 1,
                    interleave_item: rng.chance(1, 2).then_some(((item + 1) % 3) + 1),
                },
                8 => SimStep::TxRevokeSecret {
                    post_commit_err: rng.chance(1, 2),
                },
                9 => SimStep::RegrantSecret,
                10 => SimStep::OrdinaryWrite { item },
                _ => {
                    if rng.chance(1, 2) {
                        SimStep::DrainSse
                    } else {
                        SimStep::RefreshDirtyQueries
                    }
                }
            };
            out.push(step);
        }
        out
    }

    fn shrink_steps(mut failing: Vec<SimStep>) -> (Vec<SimStep>, String) {
        let mut last_err = execute_sim(&failing, &mut Catalog::new()).unwrap_err();
        let mut changed = true;
        while changed && failing.len() > 1 {
            changed = false;
            let mut chunk = failing.len() / 2;
            while chunk >= 1 {
                let mut start = 0;
                while start + chunk <= failing.len() {
                    let mut cand = Vec::with_capacity(failing.len() - chunk);
                    cand.extend_from_slice(&failing[..start]);
                    cand.extend_from_slice(&failing[start + chunk..]);
                    if let Err(e) = execute_sim(&cand, &mut Catalog::new()) {
                        failing = cand;
                        last_err = e;
                        changed = true;
                        break;
                    }
                    start += chunk;
                }
                if changed {
                    break;
                }
                chunk /= 2;
            }
        }
        (failing, last_err)
    }

    let mut catalog = Catalog::new();
    for seed in 1..=80u64 {
        let steps = gen_steps(seed, 16);
        if let Err(err) = execute_sim(&steps, &mut catalog) {
            let (minimal, shrunk_err) = shrink_steps(steps);
            panic!(
                "transactional sim seed={seed} failed: {err}\nShrunk ({} steps): {minimal:?}\nShrunk error: {shrunk_err}",
                minimal.len()
            );
        }
    }

    let required_sometimes = [
        "tx-happy-zero-record",
        "tx-retry-pending-change",
        "tx-rollback-no-leak",
        "forgot-mark-self-healed",
        "bad-mark-widened-wildcard",
        "late-delta-merged",
        "late-delta-intervening-gap-preserved",
        "late-delta-record-failed-healed",
        "late-delta-record-timeout-healed",
        "double-mark-merged",
        "double-mark-intervening-gap-preserved",
        "post-commit-domain-err-carried-change",
        "post-commit-lim02-carried-change",
        "post-commit-evict-on-err",
    ];
    let missing: Vec<_> = required_sometimes
        .iter()
        .copied()
        .filter(|id| catalog.sometimes.get(id).copied().unwrap_or(0) == 0)
        .collect();
    assert!(
        missing.is_empty(),
        "SOMETIMES assertions never witnessed: {missing:?} (counts={:?})",
        catalog.sometimes
    );
    assert!(
        catalog.always_count > 500,
        "expected >500 ALWAYS checks, got {}",
        catalog.always_count
    );
}

// A change at resolver or transform construction must follow the captured watermark.
fn advance(log: &InMemoryChangeLog) -> String {
    log.record_sync("user:7", vec!["Item".into()], vec![])
        .unwrap()
        .from
        .unwrap()
}

fn assert_watermark(caller: &TestCaller<bool>, key: &str, log: &InMemoryChangeLog) {
    let (before, fresh) = read_fresh::<_, String>(caller, true, key);
    assert_eq!(fresh.scope.as_deref(), Some("user:7"));
    assert_eq!(fresh.rev.as_ref(), Some(&before));
    assert!(before.ends_with(":0"));
    assert_ne!(before, log.head_sync("user:7"));
}

#[test]
fn sibling_scopes_are_independent_and_precede_synchronous_reads() {
    let log = Arc::new(InMemoryChangeLog::new());
    let readings = log.clone();
    let public =
        query(|_: bool| async { Ok::<_, String>(()) }).with(Layer::freshness_scope(|_| {
            FreshnessScope::new("shared").ok()
        }));
    let private = Procedure::builder::<String>()
        .with(Layer::map(|allowed: bool, ()| async move {
            allowed.then_some(7u32).ok_or("denied".to_owned())
        }))
        .with(Layer::freshness_scope(user_scope))
        .query_with_deps(move |id, (), deps| {
            assert_eq!(id, 7);
            assert_eq!(deps.scope(), Some("user:7"));
            let before = advance(&readings);
            async move { Ok(before) }
        });
    let anonymous =
        Router::new()
            .freshness_scope(|_| None)
            .query("read", |_: bool, deps: Deps| async move {
                assert_eq!(deps.scope(), None);
                Ok::<_, String>(())
            });
    let caller = TestCaller::new(
        Router::new()
            .freshness(Freshness::with_changelog(log.clone()))
            .procedure("public", public)
            .procedure("private", private)
            .nest("anonymous", anonymous),
    )
    .unwrap();

    let denied = block_on(caller.query_by_key::<_, String, String>(false, "private", &()));
    assert!(matches!(denied, Err(TestError::Middleware { .. })));
    assert_eq!(log.active_scope_count(), 0);
    let ((), fresh) = read_fresh(&caller, true, "anonymous.read");
    assert_eq!((fresh.scope, fresh.rev), (None, None));
    assert_eq!(log.active_scope_count(), 0);
    assert_watermark(&caller, "private", &log);
    let ((), fresh) = read_fresh(&caller, true, "public");
    assert_eq!(fresh.scope.as_deref(), Some("shared"));
    assert_eq!(fresh.rev, Some(log.head_sync("shared")));
}

#[test]
fn query_head_follows_all_context_checks_and_precedes_a_cache_hit() {
    let log = Arc::new(InMemoryChangeLog::new());
    let cache = log.clone();
    let hit = Layer::<()>::transform(move |(), (), _: Next<(), (), String>| {
        let before = advance(&cache);
        async move { Ok(LayerOutput::new(before)) }
    });
    let cached = Procedure::<(), (), String>::builder::<String>()
        .with(hit)
        .query(|(), ()| async { Err("must not run".into()) });
    let caller = TestCaller::new(
        Router::new()
            .freshness(Freshness::with_changelog(log.clone()))
            .freshness_scope(|_: &bool| FreshnessScope::new("user:7").ok())
            .then(|allowed: bool| async move { allowed.then_some(()).ok_or("denied".to_owned()) })
            .procedure("cached", cached),
    )
    .unwrap();

    let denied =
        block_on(caller.query_by_key_fresh::<_, String, String>(false, "cached", &(), None, &[]));
    assert!(matches!(denied, Err(TestError::Middleware { .. })));
    assert_eq!(log.active_scope_count(), 0);
    assert_watermark(&caller, "cached", &log);
}

#[test]
fn verify_invalidation_checks_freshness_scope_and_forwards_headers() {
    #[derive(Clone)]
    struct Store {
        value: Arc<AtomicU32>,
    }
    struct Auth(String);
    impl rspc::ContextHeader for Auth {
        const KEY: &'static str = "auth";
        const HEADER: &'static str = "authorization";
        fn parse(raw: &str) -> Result<Self, rspc::ContextHeaderError> {
            Ok(Self(raw.to_owned()))
        }
    }
    struct Authed {
        user: String,
        value: Arc<AtomicU32>,
    }
    async fn login(store: Store, auth: Auth) -> Result<Authed, String> {
        Ok(Authed {
            user: auth.0,
            value: store.value,
        })
    }
    async fn read_val(ctx: Authed) -> Result<u32, String> {
        Ok(ctx.value.load(Ordering::SeqCst))
    }
    async fn write_org(ctx: Authed, v: u32) -> Result<(), String> {
        ctx.value.store(v, Ordering::SeqCst);
        Ok(())
    }
    async fn write_me(ctx: Authed, v: u32) -> Result<(), String> {
        ctx.value.store(v, Ordering::SeqCst);
        Ok(())
    }

    let authed = || {
        Router::<Store>::new()
            .then(login)
            .freshness_scope(|ctx| FreshnessScope::new(format!("user:{}", ctx.user)).ok())
    };
    let org = authed()
        .freshness_scope(|_| FreshnessScope::new("org:acme").ok())
        .procedure(
            "write",
            mutation(write_org).writes([AppTag::Todos(TodoTag::All)]),
        );
    let me = authed()
        .procedure("read", query(read_val).reads([AppTag::Todos(TodoTag::All)]))
        .procedure(
            "write",
            mutation(write_me).writes([AppTag::Todos(TodoTag::All)]),
        );
    let caller = TestCaller::new(
        Router::<Store>::new()
            .freshness(Freshness::in_memory())
            .freshness_scope(|_| None)
            .nest("me", me)
            .nest("org", org),
    )
    .unwrap();
    let store = Store {
        value: Arc::new(AtomicU32::new(1)),
    };
    let headers = [("authorization", "alice")];

    block_on(async {
        // Same tag across different scopes (`user:alice` vs `org:acme`) is NOT invalidated.
        let cross = caller
            .verify_invalidation_with_headers(
                store.clone(),
                query(read_val).at(()),
                mutation(write_org).at(2),
                &headers,
            )
            .await
            .unwrap();
        assert!(cross.changed);
        assert!(!cross.invalidated);
        assert!(cross.is_missed());

        // Same tag in the matching `user:alice` scope IS invalidated.
        let same = caller
            .verify_invalidation_with_headers(
                store.clone(),
                query(read_val).at(()),
                mutation(write_me).at(3),
                &headers,
            )
            .await
            .unwrap();
        assert!(same.changed);
        assert!(same.invalidated);
        assert!(!same.is_missed());
    });
}

#[test]
fn in_router_change_feed_works_in_test_caller_with_resume_and_multi_scope() {
    use rspc::{
        ChangeFeedEvent, ContextHeader, ContextHeaderError, FreshnessScope, RouterBuildError,
        TestError, freshness::change_feed,
    };

    struct Auth(String);
    impl ContextHeader for Auth {
        const KEY: &'static str = "auth";
        const HEADER: &'static str = "authorization";
        fn parse(value: &str) -> Result<Self, ContextHeaderError> {
            Ok(Self(value.to_owned()))
        }
    }

    // 1. Compile-time validation: requires stateful changelog and scope binding.
    let no_log = Router::<()>::new()
        .freshness(Freshness::stateless())
        .freshness_scope(|_| Some(FreshnessScope::shared()))
        .procedure("changes", change_feed())
        .build();
    assert!(matches!(
        no_log,
        Err(errs) if errs.iter().any(|e| matches!(e, RouterBuildError::MissingChangeLog { .. }))
    ));

    let no_scope = Router::<()>::new()
        .freshness(Freshness::in_memory())
        .procedure("changes", change_feed())
        .build();
    assert!(matches!(
        no_scope,
        Err(errs) if errs.iter().any(|e| matches!(e, RouterBuildError::MissingFreshnessScope { .. }))
    ));

    // 2. Runtime: live ready -> mutation change -> Last-Event-ID replay -> unscoped None failure.
    let log = Arc::new(InMemoryChangeLog::new());
    async fn login(_: (), auth: Auth) -> Result<String, String> {
        if auth.0.is_empty() {
            return Err("unauthorized".into());
        }
        Ok(auth.0)
    }

    let authed = Router::<()>::new()
        .then(login)
        .freshness_scope(|user: &String| FreshnessScope::new(format!("user:{user}")).ok())
        .procedure("changes", change_feed())
        .procedure(
            "touch",
            mutation(|_: String, id: u32, deps: Deps| async move {
                deps.write(AppTag::Todos(TodoTag::Id(id)));
                Ok::<_, String>(id)
            }),
        );
    let unscoped = Router::<()>::new()
        .freshness_scope(|_: &()| None)
        .procedure("changes", change_feed());

    let caller = TestCaller::new(
        Router::<()>::new()
            .freshness(Freshness::with_changelog(Arc::clone(&log)))
            .nest("me", authed)
            .nest("unscoped", unscoped),
    )
    .unwrap();

    block_on(async {
        // Returning None from freshness_scope fails change_feed setup with Internal (never leaks).
        let mut bad = caller
            .subscribe_by_key::<_, ChangeFeedEvent, String>((), "unscoped.changes", &())
            .unwrap();
        assert!(matches!(
            bad.next().await,
            Some(Err(TestError::Internal(_)))
        ));

        // Live feed for alice receives Ready, ignores bob's writes, receives alice's mutation.
        let mut sub = caller
            .subscribe_by_key_with_headers::<_, rspc::Tracked<ChangeFeedEvent>, String>(
                (),
                "me.changes",
                &(),
                &[("authorization", "alice")],
            )
            .unwrap();
        let ready = sub.next().await.unwrap().unwrap();
        let ready_id = ready.id().map(str::to_owned);
        let ready_rev = match ready.into_data() {
            ChangeFeedEvent::Ready { scope, rev } => {
                assert_eq!(scope, "user:alice");
                assert_eq!(ready_id.as_deref(), Some(rev.as_str()));
                rev
            }
            other => panic!("expected Ready, got {other:?}"),
        };

        // Bob's write does not leak into Alice's feed.
        let _ = caller
            .mutation_with_headers::<_, u32, String>(
                (),
                "me.touch",
                &99,
                &[("authorization", "bob")],
            )
            .await
            .unwrap();
        let _ = caller
            .mutation_with_headers::<_, u32, String>(
                (),
                "me.touch",
                &7,
                &[("authorization", "alice")],
            )
            .await
            .unwrap();

        let item = sub.next().await.unwrap().unwrap();
        let ev_id = item.id().map(str::to_owned);
        match item.into_data() {
            ChangeFeedEvent::Change { event } => {
                assert_eq!(event.scope.as_deref(), Some("user:alice"));
                assert_eq!(event.tags, ["AppTag/Todos/Id/7"]);
                assert_eq!(ev_id.as_deref(), event.rev.as_deref());
            }
            other => panic!("expected Change, got {other:?}"),
        }
        drop(sub);

        // Reconnect with Last-Event-ID = ready_rev replays the missed write + Ready.
        let mut replay = caller
            .subscribe_by_key_with_headers::<_, rspc::Tracked<ChangeFeedEvent>, String>(
                (),
                "me.changes",
                &(),
                &[("authorization", "alice"), ("last-event-id", &ready_rev)],
            )
            .unwrap();
        let replayed = replay.next().await.unwrap().unwrap().into_data();
        assert!(matches!(
            replayed,
            ChangeFeedEvent::Change { event } if event.tags == ["AppTag/Todos/Id/7"]
        ));
        let ready2 = replay.next().await.unwrap().unwrap().into_data();
        assert!(matches!(
            ready2,
            ChangeFeedEvent::Ready { scope, .. } if scope == "user:alice"
        ));
    });
}
