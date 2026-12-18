//! Runtime-agnostic, zero-dependency conformance suite for custom [`ChangeLog`] backends.
//!
//! Run [`verify_changelog`] in your backend's test suite to verify monotonic `head()`, contiguous
//! concurrent `record()`, exact `since()` replay, `Resync` on unknown/future/pruned cursors, scope
//! isolation, and `subscribe()` delivery + drop cleanup.
//!
//! For transactional database backends (PostgreSQL, SQLite, etc.), implement
//! [`TransactionalFixture`] and run [`verify_transactional_changelog`] to additionally verify
//! uncommitted invisibility, gap-free rollback, and reverse-attempted-commit-order safety (which
//! catches broken `BIGSERIAL` / non-serialized sequence allocators).

use std::{
    collections::HashSet,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::freshness::{ChangeEvent, ChangeLog, ChangeLogError, ReplayResult, Revision};

static RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Error returned by [`verify_changelog`] or [`verify_transactional_changelog`] when a backend
/// violates a `ChangeLog` contract invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConformanceError {
    /// Name of the conformance check that failed.
    pub check: &'static str,
    /// Human-readable description of the observed violation.
    pub detail: String,
}

impl ConformanceError {
    fn new(check: &'static str, detail: impl Into<String>) -> Self {
        Self {
            check,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ConformanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ChangeLog conformance check `{}` failed: {}",
            self.check, self.detail
        )
    }
}

impl std::error::Error for ConformanceError {}

/// Configuration for [`verify_changelog`] and [`verify_transactional_changelog`].
#[derive(Debug, Clone)]
pub struct ConformanceConfig {
    /// Scope prefix combined with a unique per-run suffix so tests do not collide on shared DBs.
    pub scope_prefix: String,
    /// Number of concurrent writer tasks in the contiguity stress test.
    pub concurrent_writers: usize,
    /// Number of writes executed by each concurrent writer task.
    pub writes_per_writer: usize,
    /// If `Some(cap)`, writes `cap + 2` events and verifies `since(initial_head)` returns `Resync`.
    pub retained_capacity: Option<usize>,
    /// Maximum time to wait for a `subscribe()` listener notification after `record()` finishes.
    pub subscribe_timeout: Duration,
    /// Hold window for the reverse-attempted-commit-order barrier test.
    pub barrier_hold: Duration,
}

impl Default for ConformanceConfig {
    fn default() -> Self {
        Self {
            scope_prefix: "conformance".to_owned(),
            concurrent_writers: 8,
            writes_per_writer: 4,
            retained_capacity: None,
            subscribe_timeout: Duration::from_millis(250),
            barrier_hold: Duration::from_millis(30),
        }
    }
}

impl ConformanceConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn scope_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.scope_prefix = prefix.into();
        self
    }

    pub fn concurrent_writers(mut self, writers: usize) -> Self {
        self.concurrent_writers = writers.max(1);
        self
    }

    pub fn writes_per_writer(mut self, writes: usize) -> Self {
        self.writes_per_writer = writes.max(1);
        self
    }

    pub fn retained_capacity(mut self, capacity: usize) -> Self {
        self.retained_capacity = Some(capacity);
        self
    }

    pub fn subscribe_timeout(mut self, timeout: Duration) -> Self {
        self.subscribe_timeout = timeout;
        self
    }

    pub fn barrier_hold(mut self, duration: Duration) -> Self {
        self.barrier_hold = duration;
        self
    }
}

/// Test fixture implemented for transactional database [`ChangeLog`] backends to run
/// [`verify_transactional_changelog`].
pub trait TransactionalFixture: Send + Sync {
    type Log: ChangeLog;
    type Tx: Send;

    /// Reference to the [`ChangeLog`] under test.
    fn changelog(&self) -> &Self::Log;

    /// Begin a new database transaction.
    fn begin(&self) -> impl Future<Output = Result<Self::Tx, ChangeLogError>> + Send;

    /// Stage a change event inside `tx` (allocating the per-scope sequence and persisting the
    /// event row) without committing `tx`.
    fn record_in_tx(
        &self,
        tx: &mut Self::Tx,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> impl Future<Output = Result<Option<ChangeEvent>, ChangeLogError>> + Send;

    /// Durably commit `tx` (and trigger any advisory post-commit notification).
    fn commit(&self, tx: Self::Tx) -> impl Future<Output = Result<(), ChangeLogError>> + Send;

    /// Roll back `tx` without publishing any change event.
    fn rollback(&self, tx: Self::Tx) -> impl Future<Output = Result<(), ChangeLogError>> + Send;
}

/// Verify core [`ChangeLog`] invariants on any backend (in-memory, SQL, Redis, etc.).
pub async fn verify_changelog<C: ChangeLog>(
    changelog: &C,
    config: ConformanceConfig,
) -> Result<(), ConformanceError> {
    let run_id = unique_run_id();
    let scope_a = format!("{}:{run_id}:a", config.scope_prefix);
    let scope_b = format!("{}:{run_id}:b", config.scope_prefix);
    let scope_c = format!("{}:{run_id}:c", config.scope_prefix);
    let scope_s = format!("{}:{run_id}:s", config.scope_prefix);

    // 1. head() initializes a valid `<epoch>:<seq>` revision and is idempotent with no writes.
    let h0 = changelog
        .head(&scope_a)
        .await
        .map_err(|e| ConformanceError::new("head_init_and_idempotence", e.to_string()))?;
    let r0 = Revision::parse(&h0).ok_or_else(|| {
        ConformanceError::new(
            "head_init_and_idempotence",
            format!("head() returned invalid revision `{h0}`"),
        )
    })?;
    let h0_again = changelog
        .head(&scope_a)
        .await
        .map_err(|e| ConformanceError::new("head_init_and_idempotence", e.to_string()))?;
    if h0_again != h0 {
        return Err(ConformanceError::new(
            "head_init_and_idempotence",
            format!("head() drifted without writes: `{h0}` -> `{h0_again}`"),
        ));
    }

    // 2. Empty record() is a no-op and does not advance head().
    let noop = changelog
        .record(&scope_a, Vec::new(), Vec::new())
        .await
        .map_err(|e| ConformanceError::new("empty_record_is_noop", e.to_string()))?;
    if noop.is_some() {
        return Err(ConformanceError::new(
            "empty_record_is_noop",
            format!("empty record() returned {noop:?} instead of None"),
        ));
    }
    let h0_after_noop = changelog
        .head(&scope_a)
        .await
        .map_err(|e| ConformanceError::new("empty_record_is_noop", e.to_string()))?;
    if h0_after_noop != h0 {
        return Err(ConformanceError::new(
            "empty_record_is_noop",
            format!("empty record() advanced head: `{h0}` -> `{h0_after_noop}`"),
        ));
    }

    // 3. Single record() advances seq by 1 with contiguous `from -> rev` and replays via since().
    let ev1 = changelog
        .record(
            &scope_a,
            vec!["Con/A".to_owned()],
            vec!["Con/Evict".to_owned()],
        )
        .await
        .map_err(|e| ConformanceError::new("record_and_replay", e.to_string()))?
        .ok_or_else(|| {
            ConformanceError::new("record_and_replay", "non-empty record() returned None")
        })?;
    if ev1.scope.as_deref() != Some(scope_a.as_str()) {
        return Err(ConformanceError::new(
            "record_and_replay",
            format!("expected scope `{scope_a}`, got `{:?}`", ev1.scope),
        ));
    }
    if ev1.from.as_deref() != Some(h0.as_str()) {
        return Err(ConformanceError::new(
            "record_and_replay",
            format!("expected from `{h0}`, got `{:?}`", ev1.from),
        ));
    }
    let h1 = ev1.rev.as_deref().ok_or_else(|| {
        ConformanceError::new("record_and_replay", "recorded event missing `rev`")
    })?;
    let r1 = Revision::parse(h1).ok_or_else(|| {
        ConformanceError::new("record_and_replay", format!("invalid event rev `{h1}`"))
    })?;
    if r1.epoch != r0.epoch || r1.seq != r0.seq + 1 {
        return Err(ConformanceError::new(
            "record_and_replay",
            format!("expected `{}:{}` got `{h1}`", r0.epoch, r0.seq + 1),
        ));
    }
    if !ev1.tags.iter().any(|t| t == "Con/A") || !ev1.evict.iter().any(|t| t == "Con/Evict") {
        return Err(ConformanceError::new(
            "record_and_replay",
            format!("recorded event lost tags/evict: {ev1:?}"),
        ));
    }
    let head_after_1 = changelog
        .head(&scope_a)
        .await
        .map_err(|e| ConformanceError::new("record_and_replay", e.to_string()))?;
    if head_after_1 != h1 {
        return Err(ConformanceError::new(
            "record_and_replay",
            format!("head() `{head_after_1}` != recorded rev `{h1}`"),
        ));
    }
    match changelog
        .since(&scope_a, &h0)
        .await
        .map_err(|e| ConformanceError::new("record_and_replay", e.to_string()))?
    {
        ReplayResult::Events(events)
            if events.len() == 1 && events[0].rev.as_deref() == Some(h1) => {}
        other => {
            return Err(ConformanceError::new(
                "record_and_replay",
                format!("since({h0}) expected 1 event at `{h1}`, got {other:?}"),
            ));
        }
    }
    match changelog
        .since(&scope_a, h1)
        .await
        .map_err(|e| ConformanceError::new("record_and_replay", e.to_string()))?
    {
        ReplayResult::Events(events) if events.is_empty() => {}
        other => {
            return Err(ConformanceError::new(
                "record_and_replay",
                format!("since(head `{h1}`) expected empty Events, got {other:?}"),
            ));
        }
    }

    // 4. Scope isolation: writing to scope_b must not affect scope_a.
    let _ = changelog
        .record(&scope_b, vec!["Con/B".to_owned()], Vec::new())
        .await
        .map_err(|e| ConformanceError::new("scope_isolation", e.to_string()))?;
    let head_a_after_b = changelog
        .head(&scope_a)
        .await
        .map_err(|e| ConformanceError::new("scope_isolation", e.to_string()))?;
    if head_a_after_b != h1 {
        return Err(ConformanceError::new(
            "scope_isolation",
            format!(
                "write to `{scope_b}` mutated head of `{scope_a}`: `{h1}` -> `{head_a_after_b}`"
            ),
        ));
    }
    match changelog
        .since(&scope_a, h1)
        .await
        .map_err(|e| ConformanceError::new("scope_isolation", e.to_string()))?
    {
        ReplayResult::Events(events) if events.is_empty() => {}
        other => {
            return Err(ConformanceError::new(
                "scope_isolation",
                format!("write to `{scope_b}` leaked into since(`{scope_a}`): {other:?}"),
            ));
        }
    }

    // 5. Concurrent writers produce a strictly contiguous, gap-free `from -> rev` chain.
    let (eff_writers, eff_per_writer) = match config.retained_capacity {
        Some(cap) if cap > 0 && cap < config.concurrent_writers * config.writes_per_writer => {
            let w = config.concurrent_writers.min(cap).max(1);
            let p = (cap / w).max(1);
            (w, p)
        }
        _ => (config.concurrent_writers, config.writes_per_writer),
    };
    let start_c = changelog
        .head(&scope_c)
        .await
        .map_err(|e| ConformanceError::new("concurrent_writers_contiguous", e.to_string()))?;
    let mut expected_tags = HashSet::new();
    let mut tasks = Vec::with_capacity(eff_writers);
    for w in 0..eff_writers {
        let mut my_tags = Vec::with_capacity(eff_per_writer);
        for i in 0..eff_per_writer {
            let tag = format!("Con/W/{w}/{i}");
            expected_tags.insert(tag.clone());
            my_tags.push(tag);
        }
        let scope_ref = scope_c.clone();
        tasks.push(Box::pin(async move {
            let mut written = Vec::with_capacity(my_tags.len());
            for tag in my_tags {
                let ev = changelog
                    .record(&scope_ref, vec![tag], Vec::new())
                    .await?
                    .ok_or_else(|| {
                        ChangeLogError::new("record returned None for non-empty write")
                    })?;
                written.push(ev);
            }
            Ok::<Vec<ChangeEvent>, ChangeLogError>(written)
        })
            as Pin<
                Box<dyn Future<Output = Result<Vec<ChangeEvent>, ChangeLogError>> + Send + '_>,
            >);
    }
    let results = join_all(tasks).await;
    for res in results {
        let _ =
            res.map_err(|e| ConformanceError::new("concurrent_writers_contiguous", e.to_string()))?;
    }
    let total_expected = eff_writers * eff_per_writer;
    let head_c = changelog
        .head(&scope_c)
        .await
        .map_err(|e| ConformanceError::new("concurrent_writers_contiguous", e.to_string()))?;
    let replayed = match changelog
        .since(&scope_c, &start_c)
        .await
        .map_err(|e| ConformanceError::new("concurrent_writers_contiguous", e.to_string()))?
    {
        ReplayResult::Events(events) => events,
        ReplayResult::Resync { rev } => {
            return Err(ConformanceError::new(
                "concurrent_writers_contiguous",
                format!("expected {total_expected} replayed events, got Resync {{ rev: `{rev}` }}"),
            ));
        }
    };
    verify_contiguous_chain(
        "concurrent_writers_contiguous",
        &scope_c,
        &start_c,
        &head_c,
        &replayed,
        Some(total_expected),
        &expected_tags,
    )?;

    // 6. Unknown epoch, future sequence, and malformed cursors all return `Resync { rev }`.
    let parsed_c = Revision::parse(&head_c).ok_or_else(|| {
        ConformanceError::new(
            "invalid_and_future_cursors_resync",
            format!("invalid head `{head_c}`"),
        )
    })?;
    let future_cursor = Revision::format(&parsed_c.epoch, parsed_c.seq + 10);
    for (label, cursor) in [
        ("unknown epoch", "unknown_epoch_0000:0"),
        ("future seq", future_cursor.as_str()),
        ("malformed cursor", "not-a-valid-rev"),
    ] {
        match changelog.since(&scope_c, cursor).await.map_err(|e| {
            ConformanceError::new("invalid_and_future_cursors_resync", e.to_string())
        })? {
            ReplayResult::Resync { rev } if rev == head_c => {}
            other => {
                return Err(ConformanceError::new(
                    "invalid_and_future_cursors_resync",
                    format!(
                        "since({label} `{cursor}`) expected Resync {{ rev: `{head_c}` }}, got {other:?}"
                    ),
                ));
            }
        }
    }

    // 7. subscribe() delivers committed events and stops cleanly after guard drop.
    let received: Arc<Mutex<Vec<ChangeEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let wake = Arc::new(WakeFlag::new());
    let rec_cb = Arc::clone(&received);
    let wake_cb = Arc::clone(&wake);
    let guard = changelog.subscribe(
        &scope_s,
        Arc::new(move |ev| {
            rec_cb.lock().unwrap_or_else(|e| e.into_inner()).push(ev);
            wake_cb.signal();
            true
        }),
    );
    let sub_ev1 = changelog
        .record(&scope_s, vec!["Con/Sub/1".to_owned()], Vec::new())
        .await
        .map_err(|e| ConformanceError::new("subscribe_and_drop_cleanup", e.to_string()))?
        .ok_or_else(|| {
            ConformanceError::new("subscribe_and_drop_cleanup", "record() returned None")
        })?;
    let expected_rev = sub_ev1.rev.clone();
    let deadline = Instant::now() + config.subscribe_timeout;
    loop {
        if received
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e.rev == expected_rev)
        {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(ConformanceError::new(
                "subscribe_and_drop_cleanup",
                format!(
                    "subscriber did not receive recorded event `{expected_rev:?}` within {:?}",
                    config.subscribe_timeout
                ),
            ));
        }
        let remaining = (deadline - now).min(Duration::from_millis(20));
        sleep_future(remaining).await;
    }
    drop(guard);
    let count_after_drop = received.lock().unwrap_or_else(|e| e.into_inner()).len();
    let _ = changelog
        .record(&scope_s, vec!["Con/Sub/2".to_owned()], Vec::new())
        .await
        .map_err(|e| ConformanceError::new("subscribe_and_drop_cleanup", e.to_string()))?;
    sleep_future(Duration::from_millis(10)).await;
    let count_after_second = received.lock().unwrap_or_else(|e| e.into_inner()).len();
    if count_after_second != count_after_drop {
        return Err(ConformanceError::new(
            "subscribe_and_drop_cleanup",
            format!(
                "dropped SubscriptionGuard still delivered events ({count_after_drop} -> {count_after_second})"
            ),
        ));
    }

    // 8. Optional retention / compaction boundary returns `Resync`.
    if let Some(cap) = config.retained_capacity {
        let scope_r = format!("{}:{run_id}:ret", config.scope_prefix);
        let h_start = changelog
            .head(&scope_r)
            .await
            .map_err(|e| ConformanceError::new("retention_boundary", e.to_string()))?;
        for i in 0..(cap + 2) {
            let _ = changelog
                .record(&scope_r, vec![format!("Con/Ret/{i}")], Vec::new())
                .await
                .map_err(|e| ConformanceError::new("retention_boundary", e.to_string()))?;
        }
        let h_end = changelog
            .head(&scope_r)
            .await
            .map_err(|e| ConformanceError::new("retention_boundary", e.to_string()))?;
        match changelog
            .since(&scope_r, &h_start)
            .await
            .map_err(|e| ConformanceError::new("retention_boundary", e.to_string()))?
        {
            ReplayResult::Resync { rev } if rev == h_end => {}
            other => {
                return Err(ConformanceError::new(
                    "retention_boundary",
                    format!(
                        "expected Resync {{ rev: `{h_end}` }} after exceeding retained_capacity={cap}, got {other:?}"
                    ),
                ));
            }
        }
    }

    Ok(())
}

/// Verify both core [`ChangeLog`] invariants and transactional atomicity/ordering invariants on
/// a [`TransactionalFixture`].
///
/// Includes a reverse-attempted-commit-order barrier test that catches non-serialized sequence
/// allocators (such as plain SQL `BIGSERIAL` / `IDENTITY` without per-scope locking) that allow
/// transaction B (`seq = 2`) to become visible while transaction A (`seq = 1`) is still
/// uncommitted.
pub async fn verify_transactional_changelog<F: TransactionalFixture>(
    fixture: &F,
    config: ConformanceConfig,
) -> Result<(), ConformanceError> {
    verify_changelog(fixture.changelog(), config.clone()).await?;

    let log = fixture.changelog();
    if !log.transactional() {
        return Err(ConformanceError::new(
            "transactional_flag",
            "transactional ChangeLog must return `true` from `ChangeLog::transactional()`",
        ));
    }

    let run_id = unique_run_id();
    let scope_rb = format!("{}:{run_id}:tx_rb", config.scope_prefix);
    let scope_ord = format!("{}:{run_id}:tx_ord", config.scope_prefix);
    let scope_mix = format!("{}:{run_id}:tx_mix", config.scope_prefix);

    // T1. Uncommitted invisibility + gap-free rollback.
    let h0 = log.head(&scope_rb).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    let mut tx_r = fixture.begin().await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    let staged = fixture
        .record_in_tx(
            &mut tx_r,
            &scope_rb,
            vec!["Con/Rollback".to_owned()],
            Vec::new(),
        )
        .await
        .map_err(|e| {
            ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
        })?;
    if staged.is_none() {
        return Err(ConformanceError::new(
            "uncommitted_invisibility_and_rollback",
            "record_in_tx returned None for non-empty tags",
        ));
    }
    let head_uncommitted = log.head(&scope_rb).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    if head_uncommitted != h0 {
        return Err(ConformanceError::new(
            "uncommitted_invisibility_and_rollback",
            format!("uncommitted transaction mutated head(): `{h0}` -> `{head_uncommitted}`"),
        ));
    }
    match log.since(&scope_rb, &h0).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })? {
        ReplayResult::Events(ev) if ev.is_empty() => {}
        other => {
            return Err(ConformanceError::new(
                "uncommitted_invisibility_and_rollback",
                format!("uncommitted transaction leaked into since(): {other:?}"),
            ));
        }
    }
    fixture.rollback(tx_r).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    let head_after_rb = log.head(&scope_rb).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    if head_after_rb != h0 {
        return Err(ConformanceError::new(
            "uncommitted_invisibility_and_rollback",
            format!("rolled-back transaction left head mutated: `{h0}` -> `{head_after_rb}`"),
        ));
    }
    let mut tx_ok = fixture.begin().await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    let ev_after = fixture
        .record_in_tx(
            &mut tx_ok,
            &scope_rb,
            vec!["Con/AfterRollback".to_owned()],
            Vec::new(),
        )
        .await
        .map_err(|e| ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string()))?
        .ok_or_else(|| {
            ConformanceError::new(
                "uncommitted_invisibility_and_rollback",
                "post-rollback record_in_tx returned None",
            )
        })?;
    fixture.commit(tx_ok).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    let head_after_ok = log.head(&scope_rb).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })?;
    let replayed_rb = match log.since(&scope_rb, &h0).await.map_err(|e| {
        ConformanceError::new("uncommitted_invisibility_and_rollback", e.to_string())
    })? {
        ReplayResult::Events(events) => events,
        other => {
            return Err(ConformanceError::new(
                "uncommitted_invisibility_and_rollback",
                format!("expected contiguous event after rollback, got {other:?}"),
            ));
        }
    };
    if ev_after.from.as_deref() != Some(h0.as_str()) {
        return Err(ConformanceError::new(
            "uncommitted_invisibility_and_rollback",
            format!(
                "rolled-back transaction left a sequence gap: expected from `{h0}`, got `{:?}`",
                ev_after.from
            ),
        ));
    }
    let expected_rb_tags = HashSet::from(["Con/AfterRollback".to_owned()]);
    verify_contiguous_chain(
        "uncommitted_invisibility_and_rollback",
        &scope_rb,
        &h0,
        &head_after_ok,
        &replayed_rb,
        Some(1),
        &expected_rb_tags,
    )?;

    // T2. Reverse-attempted-commit-order barrier test (catches BIGSERIAL commit-order gaps!).
    let ord_h0 = log.head(&scope_ord).await.map_err(|e| {
        ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
    })?;
    let mut tx_a = fixture.begin().await.map_err(|e| {
        ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
    })?;
    let _ev_a = fixture
        .record_in_tx(
            &mut tx_a,
            &scope_ord,
            vec!["Con/TxA".to_owned()],
            Vec::new(),
        )
        .await
        .map_err(|e| ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string()))?
        .ok_or_else(|| {
            ConformanceError::new(
                "reverse_attempted_commit_order_no_gap",
                "tx_a record_in_tx returned None",
            )
        })?;

    let scope_ord_a = scope_ord.clone();
    let scope_ord_b = scope_ord.clone();
    let ord_h0_a = ord_h0.clone();
    let hold = config.barrier_hold;

    // Branch A holds tx_a open across `hold`, checks that no gap/event became visible early,
    // then commits tx_a. Branch B concurrently tries to record + commit tx_b on the same scope.
    let branch_a = async move {
        sleep_future(hold).await;
        let head_mid = log.head(&scope_ord_a).await.map_err(|e| {
            ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
        })?;
        if head_mid != ord_h0_a {
            let _ = fixture.rollback(tx_a).await;
            return Err(ConformanceError::new(
                "reverse_attempted_commit_order_no_gap",
                format!(
                    "concurrent tx_b advanced head from `{ord_h0_a}` to `{head_mid}` while earlier tx_a was still uncommitted (out-of-order commit visibility gap)"
                ),
            ));
        }
        match log.since(&scope_ord_a, &ord_h0_a).await.map_err(|e| {
            ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
        })? {
            ReplayResult::Events(ev) if ev.is_empty() => {}
            other => {
                let _ = fixture.rollback(tx_a).await;
                return Err(ConformanceError::new(
                    "reverse_attempted_commit_order_no_gap",
                    format!(
                        "concurrent tx_b became visible in since() while earlier tx_a was still uncommitted: {other:?}"
                    ),
                ));
            }
        }
        fixture.commit(tx_a).await.map_err(|e| {
            ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
        })?;
        Ok::<(), ConformanceError>(())
    };
    let branch_b = async move {
        let mut tx_b = match fixture.begin().await {
            Ok(tx) => tx,
            Err(_) => return false,
        };
        match fixture
            .record_in_tx(
                &mut tx_b,
                &scope_ord_b,
                vec!["Con/TxB".to_owned()],
                Vec::new(),
            )
            .await
        {
            Ok(Some(_)) => fixture.commit(tx_b).await.is_ok(),
            Ok(None) => {
                let _ = fixture.rollback(tx_b).await;
                false
            }
            Err(_) => {
                // Retryable serialization conflict (e.g. Postgres 40001) is valid!
                let _ = fixture.rollback(tx_b).await;
                false
            }
        }
    };
    let (res_a, tx_b_committed) = join2(branch_a, branch_b).await;
    res_a?;

    let ord_head_end = log.head(&scope_ord).await.map_err(|e| {
        ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
    })?;
    let ord_replayed = match log.since(&scope_ord, &ord_h0).await.map_err(|e| {
        ConformanceError::new("reverse_attempted_commit_order_no_gap", e.to_string())
    })? {
        ReplayResult::Events(events) => events,
        other => {
            return Err(ConformanceError::new(
                "reverse_attempted_commit_order_no_gap",
                format!("expected contiguous events after barrier, got {other:?}"),
            ));
        }
    };
    let mut expected_ord = HashSet::from(["Con/TxA".to_owned()]);
    if tx_b_committed {
        expected_ord.insert("Con/TxB".to_owned());
    }
    verify_contiguous_chain(
        "reverse_attempted_commit_order_no_gap",
        &scope_ord,
        &ord_h0,
        &ord_head_end,
        &ord_replayed,
        Some(expected_ord.len()),
        &expected_ord,
    )?;

    // T3. Mixed transactional commits + ordinary `ChangeLog::record()` calls share one contiguous log.
    let mix_h0 = log
        .head(&scope_mix)
        .await
        .map_err(|e| ConformanceError::new("mixed_transactional_and_record", e.to_string()))?;
    let mut mix_expected = HashSet::new();
    let mut mix_tasks = Vec::new();
    for i in 0..4usize {
        let tx_tag = format!("Con/Mix/Tx/{i}");
        mix_expected.insert(tx_tag.clone());
        let scope_tx = scope_mix.clone();
        mix_tasks.push(Box::pin(async move {
            let mut last_err = None;
            for _ in 0..6 {
                let mut tx = match fixture.begin().await {
                    Ok(tx) => tx,
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                };
                match fixture
                    .record_in_tx(&mut tx, &scope_tx, vec![tx_tag.clone()], Vec::new())
                    .await
                {
                    Ok(Some(_)) => match fixture.commit(tx).await {
                        Ok(()) => return Ok(()),
                        Err(e) => last_err = Some(e),
                    },
                    Ok(None) => {
                        let _ = fixture.rollback(tx).await;
                        return Err(ChangeLogError::new("record_in_tx returned None"));
                    }
                    Err(e) => {
                        let _ = fixture.rollback(tx).await;
                        last_err = Some(e);
                    }
                }
            }
            Err(last_err.unwrap_or_else(|| ChangeLogError::new("tx retries exhausted")))
        })
            as Pin<
                Box<dyn Future<Output = Result<(), ChangeLogError>> + Send + '_>,
            >);

        let rec_tag = format!("Con/Mix/Rec/{i}");
        mix_expected.insert(rec_tag.clone());
        let scope_rec = scope_mix.clone();
        mix_tasks.push(Box::pin(async move {
            let _ = log
                .record(&scope_rec, vec![rec_tag], Vec::new())
                .await?
                .ok_or_else(|| ChangeLogError::new("record returned None"))?;
            Ok(())
        })
            as Pin<
                Box<dyn Future<Output = Result<(), ChangeLogError>> + Send + '_>,
            >);
    }
    for res in join_all(mix_tasks).await {
        res.map_err(|e| ConformanceError::new("mixed_transactional_and_record", e.to_string()))?;
    }
    let mix_head_end = log
        .head(&scope_mix)
        .await
        .map_err(|e| ConformanceError::new("mixed_transactional_and_record", e.to_string()))?;
    let mix_replayed = match log
        .since(&scope_mix, &mix_h0)
        .await
        .map_err(|e| ConformanceError::new("mixed_transactional_and_record", e.to_string()))?
    {
        ReplayResult::Events(events) => events,
        other => {
            return Err(ConformanceError::new(
                "mixed_transactional_and_record",
                format!("expected contiguous replay for mixed writers, got {other:?}"),
            ));
        }
    };
    verify_contiguous_chain(
        "mixed_transactional_and_record",
        &scope_mix,
        &mix_h0,
        &mix_head_end,
        &mix_replayed,
        Some(8),
        &mix_expected,
    )?;

    Ok(())
}

fn verify_contiguous_chain(
    check: &'static str,
    scope: &str,
    start_rev: &str,
    expected_head: &str,
    events: &[ChangeEvent],
    expected_len: Option<usize>,
    expected_tags: &HashSet<String>,
) -> Result<(), ConformanceError> {
    if let Some(len) = expected_len
        && events.len() != len
    {
        return Err(ConformanceError::new(
            check,
            format!("expected {len} events, got {}", events.len()),
        ));
    }
    let mut cursor = Revision::parse(start_rev).ok_or_else(|| {
        ConformanceError::new(check, format!("invalid start revision `{start_rev}`"))
    })?;
    let mut cursor_str = start_rev.to_owned();
    let mut seen_tags = HashSet::new();

    for (idx, ev) in events.iter().enumerate() {
        if ev.scope.as_deref() != Some(scope) {
            return Err(ConformanceError::new(
                check,
                format!(
                    "event[{idx}] wrong scope `{:?}`, expected `{scope}`",
                    ev.scope
                ),
            ));
        }
        if ev.from.as_deref() != Some(cursor_str.as_str()) {
            return Err(ConformanceError::new(
                check,
                format!(
                    "event[{idx}] non-contiguous `from`: expected `{cursor_str}`, got `{:?}` (rev `{:?}`)",
                    ev.from, ev.rev
                ),
            ));
        }
        let rev_str = ev
            .rev
            .as_deref()
            .ok_or_else(|| ConformanceError::new(check, format!("event[{idx}] missing `rev`")))?;
        let parsed = Revision::parse(rev_str).ok_or_else(|| {
            ConformanceError::new(check, format!("event[{idx}] invalid rev `{rev_str}`"))
        })?;
        if parsed.epoch != cursor.epoch || parsed.seq != cursor.seq + 1 {
            return Err(ConformanceError::new(
                check,
                format!(
                    "event[{idx}] expected `{}:{}`, got `{rev_str}`",
                    cursor.epoch,
                    cursor.seq + 1
                ),
            ));
        }
        for t in &ev.tags {
            seen_tags.insert(t.clone());
        }
        cursor = parsed;
        cursor_str = rev_str.to_owned();
    }

    if cursor_str != expected_head {
        return Err(ConformanceError::new(
            check,
            format!("final replayed rev `{cursor_str}` != head() `{expected_head}`"),
        ));
    }
    for tag in expected_tags {
        if !seen_tags.contains(tag) {
            return Err(ConformanceError::new(
                check,
                format!("committed tag `{tag}` missing from replayed events"),
            ));
        }
    }
    Ok(())
}

fn unique_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}_{seq}")
}

struct WakeFlag {
    ready: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl WakeFlag {
    fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            waker: Mutex::new(None),
        }
    }

    fn signal(&self) {
        self.ready.store(true, Ordering::Release);
        if let Some(waker) = self.waker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            waker.wake();
        }
    }
}

/// Zero-dependency, runtime-agnostic sleep future backed by a one-shot OS timer thread.
fn sleep_future(duration: Duration) -> impl Future<Output = ()> + Send {
    struct SleepFuture {
        duration: Duration,
        started: bool,
        flag: Arc<WakeFlag>,
    }

    impl Future for SleepFuture {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.flag.ready.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            *self.flag.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
            if self.flag.ready.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            if !self.started {
                self.started = true;
                let flag = Arc::clone(&self.flag);
                let dur = self.duration;
                std::thread::spawn(move || {
                    std::thread::sleep(dur);
                    flag.signal();
                });
            }
            Poll::Pending
        }
    }

    SleepFuture {
        duration,
        started: false,
        flag: Arc::new(WakeFlag::new()),
    }
}

/// Zero-dependency, runtime-agnostic `join_all` for `Vec<Pin<Box<dyn Future + Send>>>`.
async fn join_all<'a, T: Unpin>(futs: Vec<Pin<Box<dyn Future<Output = T> + Send + 'a>>>) -> Vec<T> {
    struct JoinAll<'a, T> {
        futs: Vec<Option<Pin<Box<dyn Future<Output = T> + Send + 'a>>>>,
        out: Vec<Option<T>>,
        remaining: usize,
    }

    impl<T: Unpin> Future for JoinAll<'_, T> {
        type Output = Vec<T>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            for i in 0..this.futs.len() {
                if let Some(fut) = this.futs[i].as_mut()
                    && let Poll::Ready(val) = fut.as_mut().poll(cx)
                {
                    this.out[i] = Some(val);
                    this.futs[i] = None;
                    this.remaining -= 1;
                }
            }
            if this.remaining == 0 {
                let mut res = Vec::with_capacity(this.out.len());
                for item in &mut this.out {
                    if let Some(val) = item.take() {
                        res.push(val);
                    }
                }
                Poll::Ready(res)
            } else {
                Poll::Pending
            }
        }
    }

    let len = futs.len();
    JoinAll {
        futs: futs.into_iter().map(Some).collect(),
        out: (0..len).map(|_| None).collect(),
        remaining: len,
    }
    .await
}

/// Zero-dependency, runtime-agnostic `join` of two `Send` futures.
async fn join2<A: Unpin, B: Unpin, FA, FB>(fa: FA, fb: FB) -> (A, B)
where
    FA: Future<Output = A> + Send,
    FB: Future<Output = B> + Send,
{
    struct Join2<A, B, FA, FB> {
        fa: Option<Pin<Box<FA>>>,
        fb: Option<Pin<Box<FB>>>,
        out_a: Option<A>,
        out_b: Option<B>,
    }

    impl<A: Unpin, B: Unpin, FA, FB> Future for Join2<A, B, FA, FB>
    where
        FA: Future<Output = A>,
        FB: Future<Output = B>,
    {
        type Output = (A, B);

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            if let Some(fa) = this.fa.as_mut()
                && let Poll::Ready(a) = fa.as_mut().poll(cx)
            {
                this.out_a = Some(a);
                this.fa = None;
            }
            if let Some(fb) = this.fb.as_mut()
                && let Poll::Ready(b) = fb.as_mut().poll(cx)
            {
                this.out_b = Some(b);
                this.fb = None;
            }
            if this.fa.is_none() && this.fb.is_none() {
                Poll::Ready((
                    this.out_a.take().expect("branch A completed"),
                    this.out_b.take().expect("branch B completed"),
                ))
            } else {
                Poll::Pending
            }
        }
    }

    Join2 {
        fa: Some(Box::pin(fa)),
        fb: Some(Box::pin(fb)),
        out_a: None,
        out_b: None,
    }
    .await
}
