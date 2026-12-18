#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Live Axum E2E server exercising transactional `ChangeLog`, RPITIT `async fn`,
//! `ChangeFeed::for_procedures` + `ScopedChangeFeed::stream_for`, post-commit domain & `LIM-02`
//! errors carrying `change`, eviction on post-commit error, self-healing fallbacks, and SFM
//! revision watermark guards.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use axum::{Router as AxumRouter, http::HeaderMap, routing::get};
use rspc::{
    Deps, Error, Freshness, ProcedureError, ResolverError, Router, Tag,
    freshness::{
        ChangeEvent, ChangeListener, ChangeLog, ChangeLogError, ReplayResult, Revision,
        SubscriptionGuard,
    },
    mutation, query,
};
use rspc_axum::{ChangeCursor, ChangeFeed, Endpoint, SingleFlight};
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::net::TcpListener;

#[derive(Tag)]
enum ItemTag {
    #[tag(all)]
    All,
    Id(u32),
}

#[derive(Tag)]
enum AppTag {
    Items(ItemTag),
    Secret,
}

#[derive(Debug, Serialize, Type)]
#[serde(tag = "code")]
enum TxError {
    PostCommit { committed_v: u32 },
    SecretRevoked,
    NotFound,
}

impl Error for TxError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
struct Item {
    id: u32,
    v: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
struct TxUpdateResult {
    item: Item,
    record_calls: u32,
}

struct ScopeLog {
    epoch: String,
    seq: u64,
    events: Vec<ChangeEvent>,
}

type SubscriberMap = HashMap<String, Vec<(u64, ChangeListener)>>;

struct TxDemoChangeLog {
    scopes: Arc<Mutex<HashMap<String, ScopeLog>>>,
    subs: Arc<Mutex<SubscriberMap>>,
    next_sub_id: AtomicU32,
    record_calls: AtomicU32,
    on_committed_calls: AtomicU32,
    lag_head_reads: AtomicU32,
}

impl TxDemoChangeLog {
    fn new() -> Self {
        Self {
            scopes: Arc::new(Mutex::new(HashMap::new())),
            subs: Arc::new(Mutex::new(HashMap::new())),
            next_sub_id: AtomicU32::new(1),
            record_calls: AtomicU32::new(0),
            on_committed_calls: AtomicU32::new(0),
            lag_head_reads: AtomicU32::new(0),
        }
    }

    fn ensure<'a>(map: &'a mut HashMap<String, ScopeLog>, scope: &str) -> &'a mut ScopeLog {
        map.entry(scope.to_owned()).or_insert_with(|| ScopeLog {
            epoch: "txe2e".to_owned(),
            seq: 0,
            events: Vec::new(),
        })
    }

    /// Persist a staged change atomically with the caller's state mutation (simulates a DB tx).
    fn commit_in_tx(&self, scope: &str, tags: Vec<String>, evict: Vec<String>) -> (String, u64) {
        let mut map = self.scopes.lock().unwrap();
        let st = Self::ensure(&mut map, scope);
        let from = Revision::format(&st.epoch, st.seq);
        st.seq += 1;
        let rev = Revision::format(&st.epoch, st.seq);
        st.events.push(ChangeEvent {
            scope: Some(scope.to_owned()),
            from: Some(from),
            rev: Some(rev),
            tags,
            evict,
        });
        (st.epoch.clone(), st.seq)
    }

    fn notify(&self, event: &ChangeEvent) {
        let Some(scope) = event.scope.as_deref() else {
            return;
        };
        let listeners: Vec<ChangeListener> = {
            let subs = self.subs.lock().unwrap();
            subs.get(scope)
                .map(|l| l.iter().map(|(_, cb)| Arc::clone(cb)).collect())
                .unwrap_or_default()
        };
        for l in listeners {
            let _ = l(event.clone());
        }
    }
}

impl ChangeLog for TxDemoChangeLog {
    fn transactional(&self) -> bool {
        true
    }

    async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
        let mut map = self.scopes.lock().unwrap();
        let st = Self::ensure(&mut map, scope);
        let lagged = self
            .lag_head_reads
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        let seq = if lagged && st.seq > 0 {
            st.seq - 1
        } else {
            st.seq
        };
        Ok(Revision::format(&st.epoch, seq))
    }

    async fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> {
        self.record_calls.fetch_add(1, Ordering::SeqCst);
        if tags.is_empty() && evict.is_empty() {
            return Ok(None);
        }
        let ev = {
            let mut map = self.scopes.lock().unwrap();
            let st = Self::ensure(&mut map, scope);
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
        self.notify(&ev);
        Ok(Some(ev))
    }

    async fn since(&self, scope: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> {
        let mut map = self.scopes.lock().unwrap();
        let st = Self::ensure(&mut map, scope);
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

struct DbState {
    items: HashMap<u32, u32>,
    secret: Option<String>,
}

#[derive(Clone)]
struct Ctx {
    tenant: Option<String>,
    db: Arc<Mutex<DbState>>,
    log: Arc<TxDemoChangeLog>,
    sfm_reads: Arc<AtomicU32>,
}

#[tokio::main]
async fn main() {
    let log = Arc::new(TxDemoChangeLog::new());
    let db = Arc::new(Mutex::new(DbState {
        items: HashMap::from([(1, 1), (2, 1)]),
        secret: Some("classified-v1".to_owned()),
    }));
    let sfm_reads = Arc::new(AtomicU32::new(0));

    let items_router = Router::<Ctx>::new()
        .single_flight(true)
        .query("get", |ctx: Ctx, id: u32, deps: Deps| async move {
            deps.read(AppTag::Items(ItemTag::Id(id)));
            let db = ctx.db.lock().unwrap();
            let v = db.items.get(&id).copied().ok_or(TxError::NotFound)?;
            Ok::<_, TxError>(Item { id, v })
        })
        .procedure(
            "count",
            query(|ctx: Ctx| async move {
                ctx.sfm_reads.fetch_add(1, Ordering::SeqCst);
                let db = ctx.db.lock().unwrap();
                Ok::<_, TxError>(db.items.values().sum::<u32>())
            })
            .reads([AppTag::Items(ItemTag::All)]),
        )
        .procedure(
            "unversionedCount",
            query(|ctx: Ctx| async move {
                let db = ctx.db.lock().unwrap();
                Ok::<_, TxError>(db.items.values().sum::<u32>())
            })
            .reads([AppTag::Items(ItemTag::All)])
            .unversioned(),
        )
        .procedure(
            "secret",
            query(|ctx: Ctx| async move {
                let db = ctx.db.lock().unwrap();
                db.secret.clone().ok_or(TxError::SecretRevoked)
            })
            .reads([AppTag::Secret]),
        )
        .query("stats", |ctx: Ctx| async move {
            Ok::<_, TxError>((
                ctx.sfm_reads.load(Ordering::SeqCst),
                ctx.log.record_calls.load(Ordering::SeqCst),
                ctx.log.on_committed_calls.load(Ordering::SeqCst),
            ))
        })
        .mutation("setLagHeadReads", |ctx: Ctx, count: u32| async move {
            ctx.log.lag_head_reads.store(count, Ordering::SeqCst);
            Ok::<_, TxError>(count)
        })
        .mutation("txUpdate", |ctx: Ctx, id: u32, deps: Deps| async move {
            deps.write(AppTag::Items(ItemTag::Id(id)));
            let pending = deps.pending_change().expect("transactional pending change");
            let (v, ep, seq) = {
                let mut db = ctx.db.lock().unwrap();
                let v = db.items.entry(id).or_insert(0);
                *v += 1;
                let (ep, seq) = ctx.log.commit_in_tx(
                    &pending.scope,
                    pending.tags.clone(),
                    pending.evict.clone(),
                );
                (*v, ep, seq)
            };
            deps.mark_committed(pending.into_event(ep, seq));
            Ok::<_, TxError>(TxUpdateResult {
                item: Item { id, v },
                record_calls: ctx.log.record_calls.load(Ordering::SeqCst),
            })
        })
        .mutation(
            "txCommitThenDomainErr",
            |ctx: Ctx, id: u32, deps: Deps| async move {
                deps.write(AppTag::Items(ItemTag::Id(id)));
                let pending = deps.pending_change().expect("transactional pending change");
                let (v, ep, seq) = {
                    let mut db = ctx.db.lock().unwrap();
                    let v = db.items.entry(id).or_insert(0);
                    *v += 1;
                    let (ep, seq) = ctx.log.commit_in_tx(
                        &pending.scope,
                        pending.tags.clone(),
                        pending.evict.clone(),
                    );
                    (*v, ep, seq)
                };
                deps.mark_committed(pending.into_event(ep, seq));
                Err::<Item, TxError>(TxError::PostCommit { committed_v: v })
            },
        )
        .procedure(
            "txCommitThenLim02",
            mutation(|ctx: Ctx, id: u32, deps: Deps| async move {
                deps.write(AppTag::Items(ItemTag::Id(id)));
                let pending = deps.pending_change().expect("transactional pending change");
                let (ep, seq) = {
                    let mut db = ctx.db.lock().unwrap();
                    *db.items.entry(id).or_insert(0) += 1;
                    ctx.log.commit_in_tx(
                        &pending.scope,
                        pending.tags.clone(),
                        pending.evict.clone(),
                    )
                };
                deps.mark_committed(pending.into_event(ep, seq));
                Ok::<_, TxError>("x".repeat(256))
            })
            .response_limit(Some(64)),
        )
        .mutation(
            "txRevokeThenDomainErr",
            |ctx: Ctx, _: (), deps: Deps| async move {
                deps.evict(AppTag::Secret);
                let pending = deps.pending_change().expect("transactional pending change");
                let (ep, seq) = {
                    let mut db = ctx.db.lock().unwrap();
                    db.secret = None;
                    ctx.log.commit_in_tx(
                        &pending.scope,
                        pending.tags.clone(),
                        pending.evict.clone(),
                    )
                };
                deps.mark_committed(pending.into_event(ep, seq));
                Err::<(), TxError>(TxError::PostCommit { committed_v: 0 })
            },
        )
        .mutation("txForgotMark", |ctx: Ctx, id: u32, deps: Deps| async move {
            deps.write(AppTag::Items(ItemTag::Id(id)));
            let _ = deps.pending_change();
            let v = {
                let mut db = ctx.db.lock().unwrap();
                let v = db.items.entry(id).or_insert(0);
                *v += 1;
                *v
            };
            // Intentionally omit `deps.mark_committed` -> self-heals via ChangeLog::record().
            Ok::<_, TxError>(Item { id, v })
        })
        .mutation("txBadRev", |ctx: Ctx, id: u32, deps: Deps| async move {
            deps.write(AppTag::Items(ItemTag::Id(id)));
            let pending = deps.pending_change().expect("transactional pending change");
            let v = {
                let mut db = ctx.db.lock().unwrap();
                let v = db.items.entry(id).or_insert(0);
                *v += 1;
                let _ = ctx.log.commit_in_tx(
                    &pending.scope,
                    pending.tags.clone(),
                    pending.evict.clone(),
                );
                *v
            };
            // Pass invalid seq=0 -> self-heals to scope wildcard "*" without failing!
            deps.mark_committed(pending.into_event("bad/epoch", 0));
            Ok::<_, TxError>(Item { id, v })
        });

    let (procedures, _) = Router::<Ctx>::new()
        .freshness(
            Freshness::with_changelog(Arc::clone(&log)).scope(|ctx: &Ctx| {
                ctx.tenant
                    .as_deref()
                    .filter(|t| *t == "acme")
                    .map(|t| format!("tenant:{t}"))
            }),
        )
        .nest("items", items_router)
        .build()
        .unwrap();

    let feed_procedures = procedures.clone();
    let mk_ctx = {
        let db = Arc::clone(&db);
        let log = Arc::clone(&log);
        let sfm_reads = Arc::clone(&sfm_reads);
        move |headers: &HeaderMap| Ctx {
            tenant: headers
                .get("x-tenant")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            db: Arc::clone(&db),
            log: Arc::clone(&log),
            sfm_reads: Arc::clone(&sfm_reads),
        }
    };
    let mk_ctx_feed = mk_ctx.clone();

    let (rpc, shutdown) = Endpoint::new(procedures, move |headers: HeaderMap| mk_ctx(&headers))
        .single_flight(
            SingleFlight::new()
                .max_reads(8)
                .timeout(Duration::from_millis(500)),
        )
        .mount_with_shutdown("/rspc");

    let feed = ChangeFeed::for_procedures(&feed_procedures)
        .unwrap()
        .with_shutdown(shutdown);
    let app = AxumRouter::new().merge(rpc).route(
        "/rspc/_changes",
        get(move |headers: HeaderMap, cursor: ChangeCursor| {
            let feed = feed.clone();
            let ctx = mk_ctx_feed(&headers);
            async move { feed.stream_for(&ctx, cursor).await }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    println!("http://{addr}/rspc");

    std::thread::spawn(|| {
        let mut buf = [0u8; 16];
        let mut stdin = std::io::stdin();
        while let Ok(n) = std::io::Read::read(&mut stdin, &mut buf) {
            if n == 0 {
                break;
            }
        }
        std::process::exit(0);
    });

    axum::serve(listener, app).await.unwrap();
}
