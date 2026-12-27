# Transactional `ChangeLog` Recipe (PostgreSQL)

`rspc` core crates intentionally have **zero database driver dependencies** (see [PRINCIPLES.md](../PRINCIPLES.md)). Instead, `rspc` exposes a minimal, self-healing RPC primitive so you can persist freshness change events inside the same database transaction as your domain writes using whichever SQL driver you prefer (`sqlx`, `tokio-postgres`, `diesel`, `sea-orm`, `rusqlite`, etc.).

> **Run the [PostgreSQL reference example](../examples/postgres-changelog/).** It includes the schema, a `tokio-postgres` implementation, and an Axum todo router. The [dedicated CI workflow](../.github/workflows/postgres-changelog.yml) runs conformance and two-host HTTP/SSE failover tests against PostgreSQL 17 in debug and release builds. The example has its own Cargo workspace, so the driver stays out of core.

## How the Self-Healing Lifecycle Works

1. **Ordinary (non-transactional) mutations** just call `deps.write(...)` / `deps.evict(...)`. After the handler returns `Ok`, `rspc` calls `ChangeLog::record(...)` for you.
2. **Transactional mutations** opt into atomic persistence in 3 steps:
   - Call `deps.write(...)` / `deps.evict(...)` normally.
   - Right before committing your DB transaction, call `deps.pending_change()` to snapshot a bounded `PreparedChange { scope, tags, evict }`.
   - Persist that `PreparedChange` inside your DB transaction (allocating the per-scope `(epoch, seq)`), commit the DB transaction, and call `deps.mark_committed(prepared.into_event(epoch, seq))`.
3. **Self-healing fallbacks**:
   - **Forgot `mark_committed()`?** `rspc` still sees your tags and records them via `ChangeLog::record(...)` after the handler returns `Ok`. If you already persisted the event, this can allocate a second revision for the same change.
   - **Transaction retried (e.g. `40001` serialization failure)?** `pending_change()` is non-destructive, so retrying the transaction simply calls `pending_change()` again.
   - **Extra tags added after `mark_committed()`?** `rspc` records the remaining delta tags after the handler returns and merges them.
   - **Handler returned `Err`, or response hit `LIM-02`, after `mark_committed()`?** `rspc` still attaches the committed `change` to the error/failure envelope so `@rspc/tanstack-query` reconciles the client cache before rethrowing.
   - **Invalid revision or wrong scope?** `PreparedChange::into_event` omits both revision fields for invalid allocator output. An event with both fields absent can retain its tags. A malformed revision pair or a mismatched scope passed to `mark_committed()` causes wildcard invalidation.

## PostgreSQL Reference Schema

Never use plain `BIGSERIAL` / `IDENTITY` for `seq`: concurrent transactions can commit out of `BIGSERIAL` order, creating temporary visibility gaps that cause `since()` replay to skip an event permanently. Instead, lock one counter row per scope (`SELECT ... FOR UPDATE`) at the **very end** of the transaction right before `COMMIT`.

```sql
CREATE TABLE rspc_change_scopes (
  scope TEXT PRIMARY KEY CHECK (octet_length(scope) BETWEEN 1 AND 1024),
  epoch TEXT NOT NULL DEFAULT gen_random_uuid()::text,
  seq BIGINT NOT NULL DEFAULT 0 CHECK (seq BETWEEN 0 AND 9007199254740991),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE rspc_change_events (
  scope TEXT NOT NULL,
  epoch TEXT NOT NULL,
  seq BIGINT NOT NULL CHECK (seq BETWEEN 1 AND 9007199254740991),
  tags TEXT[] NOT NULL,
  evict TEXT[] NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
  PRIMARY KEY (scope, epoch, seq)
);

CREATE INDEX rspc_change_events_created_at_idx ON rspc_change_events (created_at);
```

### 1. Recording Inside Your Transaction (Late Lock + Epoch Rollover)

Run these statements on the **same transaction** after all domain SQL, immediately before `COMMIT`. Bind parameters separately for each statement. Under `READ COMMITTED`, the locking read can see a concurrent initializer after the insert waits for it.

```sql
-- $1 = scope
INSERT INTO rspc_change_scopes (scope) VALUES ($1)
ON CONFLICT (scope) DO NOTHING;

-- $1 = scope
SELECT epoch, seq, gen_random_uuid()::text AS fresh_epoch
FROM rspc_change_scopes WHERE scope = $1 FOR UPDATE;
```

While holding the row lock, compute the next revision. If the **current** sequence equals `MAX_REVISION_SEQ` (`9007199254740991`, the last JavaScript-safe integer), use `(fresh_epoch, 1)`. Otherwise use `(epoch, seq + 1)`. The lock serializes writers in commit order. A rollback restores the old counter.

```sql
-- $1 = scope, $2 = next epoch, $3 = next seq (bigint), $4 = tags, $5 = evict
WITH bumped AS (
  UPDATE rspc_change_scopes
  SET epoch = $2, seq = $3, updated_at = clock_timestamp()
  WHERE scope = $1
  RETURNING scope, epoch, seq
), inserted AS (
  INSERT INTO rspc_change_events (scope, epoch, seq, tags, evict)
  SELECT scope, epoch, seq, $4, $5 FROM bumped
  RETURNING scope, epoch, seq
)
SELECT pg_notify('rspc_changes', row_to_json(inserted)::text) FROM inserted;
```

- PostgreSQL emits `pg_notify` only on commit. The scope byte limit keeps even escaped JSON below the default 8,000-byte payload limit. Keep secrets out of scope names.
- Use `LISTEN rspc_changes` on a dedicated connection. Treat notifications and `ChangeLog::on_committed` as wakeups for the same ordered replay worker. A local callback can arrive before, after, or out of order with other callbacks. Read the actual tags and evictions from the log.
- On reconnect, establish `LISTEN` before reconciling active scopes. Also reconcile periodically so the last missed notification cannot leave a client waiting indefinitely.

### 2. Reading `head(scope)` Safely

Use a two-statement upsert-then-select (or `SELECT` followed by `INSERT ... ON CONFLICT DO NOTHING` + `SELECT` on miss) so empty scopes get a deterministic initial `<epoch>:0` without unnecessary write locks on hot reads:

```sql
-- Fast path (read-only)
SELECT epoch, seq FROM rspc_change_scopes WHERE scope = $1;

-- Cold miss only (no row yet):
INSERT INTO rspc_change_scopes (scope) VALUES ($1)
ON CONFLICT (scope) DO NOTHING;
SELECT epoch, seq FROM rspc_change_scopes WHERE scope = $1;
```

A query watermark must be no newer than the domain snapshot. Read both from the same primary, or call `deps.unversioned()` when a replica may lag. A cached lower bound can work for query certification, but the same `head()` also initializes live feeds and handles overflow. A stale feed watermark can miss a commit whose notification already passed. The example reads the authoritative head.

### 3. Replaying `since(scope, after_rev)`

Read the current head and parse the cursor with `rspc::freshness::Revision::parse(after_rev)`. Return `ReplayResult::Resync { rev: head }` for a malformed cursor, another epoch, a future sequence, or a distance greater than the replay cap. An equal cursor gives `ReplayResult::Events(vec![])`.

```sql
-- $1 = scope, $2 = head.epoch, $3 = after.seq, $4 = head.seq
SELECT seq, tags, evict
FROM rspc_change_events
WHERE scope = $1 AND epoch = $2 AND seq > $3 AND seq <= $4
ORDER BY seq ASC;
```

The upper bound excludes concurrent commits beyond the sampled head. Require exactly `head.seq - after.seq` rows, with every sequence from `after.seq + 1` through `head.seq` in order. Any missing row, including an empty result for a nonempty interval, requires `Resync`. A full replay at exactly the cap is valid.

### 4. Pruning Old Events

Run a periodic cleanup job (e.g. every few minutes):

```sql
DELETE FROM rspc_change_events
WHERE created_at < now() - interval '15 minutes';
```

The cursor row itself can be deleted safely if all its successors remain. Deleting any required successor forces `Resync`. The example also offers `prune_keeping_latest_per_scope(scope, keep)` for count-based retention.

## Wiring Into `rspc`

Implement `ChangeLog` using plain `async fn` (no `Box::pin` boilerplate required):

```rust
use rspc::freshness::{
    ChangeEvent, ChangeListener, ChangeLog, ChangeLogError, ReplayResult, SubscriptionGuard,
};

impl ChangeLog for PgChangeLog {
    fn transactional(&self) -> bool {
        true
    }

    async fn head(&self, scope: &str) -> Result<String, ChangeLogError> { /* ... */ }
    async fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> { /* ... */ }
    async fn since(&self, scope: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> { /* ... */ }
    fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard { /* ... */ }
    fn on_committed(&self, event: &ChangeEvent) { /* wake the ordered replay worker */ }
}
```

Inside a scoped mutation, persist the change on the same connection as the domain write. The [example handler](../examples/postgres-changelog/src/demo.rs) requires a prepared change before committing. Its `record_in_tx` builds the `ChangeEvent` with `PreparedChange::into_event` and returns it to the caller.

```rust
async fn complete_todo(ctx: AppCtx, id: i32, deps: rspc::Deps) -> Result<(), AppError> {
    let mut client = ctx.changelog.client().await?;
    let tx = client.transaction().await?;
    tx.execute(
        "UPDATE todos SET done = true WHERE org_id = $1 AND id = $2",
        &[&ctx.org_id, &id],
    ).await?;

    deps.write(AppTag::Todos(TodoTag::Id(id)));
    let change = deps.pending_change().ok_or(AppError::MissingChange)?;
    let event = ctx.changelog.record_in_tx(&tx, &change).await?;
    tx.commit().await?;
    deps.mark_committed(event);
    Ok(())
}
```

Configure the change log once on the root router. Every query and mutation
needs at least one scope binding (when nested, the innermost binding wins).
When the request context already contains the verified organization, select
its scope before registering procedures.

```rust
fn org_scope(ctx: &AppCtx) -> Option<rspc::FreshnessScope> {
    rspc::FreshnessScope::new(format!("org:{}", ctx.org_id)).ok()
}

let (procedures, _) = Router::<AppCtx>::new()
    .freshness(Freshness::with_changelog(pg_changelog.clone()))
    .freshness_scope(org_scope)
    .mutation("todos.complete", complete_todo)
    .build()?;
```

Returning `None` explicitly leaves a call unscoped (and suppresses any outer
scope). In that case `pending_change()` returns `None`. If a handler still calls
`mark_committed`, rspc emits a wildcard invalidation without a scope or
revision and preserves evictions.

### When middleware verifies the credentials

Suppose `login` takes `(RequestCtx, Option<Token>)` and returns
`Result<AppCtx, AuthError>`. Bind `org_scope` after `login` and register
`rspc::freshness::change_feed()` in the same authenticated branch. Each live
connection passes through `login`, resolves its authorized scope, and streams
over the router's regular subscription transport (Axum SSE, Tauri IPC, or
`TestCaller`) with no separate route or duplicated auth handler.

```rust
use rspc::freshness::change_feed;
use rspc_axum::Endpoint;

let (procedures, _) = Router::new()
    .freshness(Freshness::with_changelog(pg_changelog.clone()))
    .then(login)
    .freshness_scope(org_scope)
    .procedure("changes", change_feed())
    .mutation("todos.complete", complete_todo)
    .build()?;

let app = Endpoint::new(&procedures, move |()| ctx.clone()).mount("/rspc");
```

`change_feed()` reuses the router's configured change log (failing at
`.build()` if no change log is configured) and fails with `Internal` if
`.freshness_scope(...)` returns `None` (middleware owns authentication and
authorization failures such as `401`/`403`). Always derive the scope from
verified server-side state so a client cannot subscribe to another partition,
even when supplying a `Last-Event-ID` cursor.

## Verifying Your Backend With the Conformance Suite

The [PostgreSQL fixture](../examples/postgres-changelog/src/conformance.rs) implements `TransactionalFixture` with a dedicated connection per open transaction. `verify_transactional_changelog` includes the checks from `verify_changelog` and adds rollback, visibility, and concurrent commit ordering. The [two-host tests](../examples/postgres-changelog/tests/postgres.rs) also exercise pruning and resumption with `Last-Event-ID` over real TCP connections.

```rust
use rspc::freshness::conformance::{
    ConformanceConfig, verify_transactional_changelog,
};

#[tokio::test]
async fn pg_changelog_conformance() {
    let fixture = MyPgFixture::connect().await;
    verify_transactional_changelog(&fixture, ConformanceConfig::default())
        .await
        .expect("PgChangeLog violated rspc ChangeLog contract");
}
```
