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
            Freshness::with_changelog(Arc::clone(&log))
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
fn mutation_response_limit_still_publishes_committed_change_and_timeout_and_errors_are_handled() {
    struct PendingChangeLog;
    impl ChangeLog for PendingChangeLog {
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            Ok("e1:0".to_owned())
        }
        async fn record(
            &self,
            _: &str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            std::future::pending().await
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            Ok(ReplayResult::Events(Vec::new()))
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
        async fn head(&self, _: &str) -> Result<String, ChangeLogError> {
            Err(ChangeLogError::new("db down"))
        }
        async fn record(
            &self,
            _: &str,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Option<ChangeEvent>, ChangeLogError> {
            Err(ChangeLogError::new("write failed"))
        }
        async fn since(&self, _: &str, _: &str) -> Result<ReplayResult, ChangeLogError> {
            Err(ChangeLogError::new("replay failed"))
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

    // 1. Self-healing LIM-02: once a mutation commits, an oversized response body returns
    // `Internal` AND STILL publishes + attaches the committed `change` event so clients converge.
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
    let (limit_procs, _) = Router::<()>::new()
        .freshness(Freshness::with_changelog(Arc::clone(&log)))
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
        assert!(log.head_sync("default").ends_with(":1"));
        assert_eq!(
            notified.load(Ordering::SeqCst),
            1,
            "committed write must still notify subscribers even if response data exceeded LIM-02"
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
        let stream = procs
            .get("slowRecord")
            .unwrap()
            .exec_with_deserializer((), serde_json::Value::Null);
        let frame = rspc_protocol::Call::new(stream, rspc_procedure::ProcedureKind::Mutation, None)
            .unary(Some(FireAfterPolls(1)))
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
        .freshness(
            Freshness::with_changelog(Arc::clone(&router_log))
                .scope(|ctx: &TxCtx| Some(format!("org:{}", ctx.org))),
        )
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
