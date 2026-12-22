# Transactional `ChangeLog` Recipe (PostgreSQL)

`rspc` core crates intentionally have **zero database driver dependencies** (see [PRINCIPLES.md](../PRINCIPLES.md)). Instead, `rspc` exposes a minimal, self-healing RPC primitive so you can persist freshness change events inside the same database transaction as your domain writes using whichever SQL driver you prefer (`sqlx`, `tokio-postgres`, `diesel`, `sea-orm`, `rusqlite`, etc.).

## How the Self-Healing Lifecycle Works

1. **Ordinary (non-transactional) mutations** just call `deps.write(...)` / `deps.evict(...)`. After the handler returns `Ok`, `rspc` calls `ChangeLog::record(...)` for you.
2. **Transactional mutations** opt into atomic persistence in 3 steps:
   - Call `deps.write(...)` / `deps.evict(...)` normally.
   - Right before committing your DB transaction, call `deps.pending_change()` to snapshot a bounded `PreparedChange { scope, tags, evict }`.
   - Persist that `PreparedChange` inside your DB transaction (allocating the per-scope `(epoch, seq)`), commit the DB transaction, and call `deps.mark_committed(prepared.into_event(epoch, seq))`.
3. **Self-healing fallbacks**:
   - **Forgot `mark_committed()`?** `rspc` still sees your tags and records them via `ChangeLog::record(...)` after the handler returns `Ok`.
   - **Transaction retried (e.g. `40001` serialization failure)?** `pending_change()` is non-destructive, so retrying the transaction simply calls `pending_change()` again.
   - **Extra tags added after `mark_committed()`?** `rspc` records the remaining delta tags after the handler returns and merges them.
   - **Handler returned `Err`, or response hit `LIM-02`, after `mark_committed()`?** `rspc` still attaches the committed `change` to the error/failure envelope so `@rspc/tanstack-query` reconciles the client cache before rethrowing.
   - **Malformed `(epoch, seq)` or wrong scope?** `mark_committed()` degrades to conservative wildcard invalidation rather than failing a committed write.

## PostgreSQL Reference Schema

Never use plain `BIGSERIAL` / `IDENTITY` for `seq`: concurrent transactions can commit out of `BIGSERIAL` order, creating temporary visibility gaps that cause `since()` replay to skip an event permanently. Instead, lock one counter row per scope (`SELECT ... FOR UPDATE`) at the **very end** of the transaction right before `COMMIT`.

```sql
CREATE TABLE rspc_change_scopes (
  scope TEXT PRIMARY KEY,
  epoch TEXT NOT NULL,
  seq BIGINT NOT NULL DEFAULT 0,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE rspc_change_events (
  scope TEXT NOT NULL,
  epoch TEXT NOT NULL,
  seq BIGINT NOT NULL,
  tags TEXT[] NOT NULL,
  evict TEXT[] NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (scope, epoch, seq)
);

CREATE INDEX rspc_change_events_created_at_idx ON rspc_change_events (created_at);
```

### 1. Recording Inside Your Transaction (Late Lock + Epoch Rollover)

Call this as the **last statement before `COMMIT`** so the per-scope counter row lock is held only for the final microseconds of the transaction. If `seq` reaches `MAX_REVISION_SEQ` (`9007199254740991`, `2^53 - 1`), it automatically rolls over to a fresh random epoch (`seq = 1`) so clients cleanly resync.

```sql
-- Inputs: $1 = scope, $2 = tags (text[]), $3 = evict (text[]), $4 = fresh_epoch (text)
INSERT INTO rspc_change_scopes (scope, epoch, seq)
VALUES ($1, $4, 0)
ON CONFLICT (scope) DO NOTHING;

WITH locked AS (
  SELECT scope, epoch, seq
  FROM rspc_change_scopes
  WHERE scope = $1
  FOR UPDATE
),
bumped AS (
  UPDATE rspc_change_scopes AS s
  SET
    epoch = CASE WHEN l.seq >= 9007199254740991 THEN $4 ELSE l.epoch END,
    seq   = CASE WHEN l.seq >= 9007199254740991 THEN 1  ELSE l.seq + 1 END,
    updated_at = now()
  FROM locked AS l
  WHERE s.scope = l.scope
  RETURNING s.scope, s.epoch, s.seq
),
inserted AS (
  INSERT INTO rspc_change_events (scope, epoch, seq, tags, evict)
  SELECT scope, epoch, seq, $2, $3 FROM bumped
  RETURNING scope, epoch, seq
)
SELECT
  epoch,
  seq,
  pg_notify('rspc_changes', json_build_object('scope', scope, 'epoch', epoch, 'seq', seq)::text)
FROM inserted;
```

Notes:

- `pg_notify(...)` is transactional in PostgreSQL — notifications are emitted **only if `COMMIT` succeeds** and silently discarded on `ROLLBACK`.
- Keep the `NOTIFY` payload small (`scope`, `epoch`, `seq`) so it never approaches PostgreSQL's 8,000-byte `NOTIFY` limit; the background `LISTEN` loop fetches full `tags`/`evict` rows from `rspc_change_events` and dispatches them to subscribers.
- Override `ChangeLog::on_committed(&self, event)` to push local-node subscribers immediately without waiting for the `LISTEN` roundtrip (subscribers deduplicate by `rev`).

### 2. Reading `head(scope)` Safely

Use a two-statement upsert-then-select (or `SELECT` followed by `INSERT ... ON CONFLICT DO NOTHING` + `SELECT` on miss) so empty scopes get a deterministic initial `<epoch>:0` without unnecessary write locks on hot reads:

```sql
-- Fast path (read-only)
SELECT epoch, seq FROM rspc_change_scopes WHERE scope = $1;

-- Cold miss only (no row yet):
INSERT INTO rspc_change_scopes (scope, epoch, seq)
VALUES ($1, $2, 0)
ON CONFLICT (scope) DO NOTHING;
SELECT epoch, seq FROM rspc_change_scopes WHERE scope = $1;
```

**Optional zero-SQL-roundtrip query optimization:** Because `rspc`'s causal watermark only requires `query_rev <= snapshot_rev`, your `ChangeLog::head` may serve a short-lived local cache (updated from `LISTEN` / `on_committed`) when the scope is already known locally; a slightly older cached revision is always safe and self-heals via refetch if a concurrent write lands.

### 3. Replaying `since(scope, after_rev)`

```sql
-- Parse `after_rev` with `rspc::freshness::Revision::parse(after_rev)`.
-- 1. Read current (epoch, seq) from rspc_change_scopes (initializing if absent).
-- 2. If after.epoch != head.epoch OR after.seq > head.seq -> return ReplayResult::Resync { rev: head }.
-- 3. If after.seq == head.seq -> return ReplayResult::Events(vec![]).
-- 4. Read rows with seq > after.seq:
SELECT seq, tags, evict
FROM rspc_change_events
WHERE scope = $1 AND epoch = $2 AND seq > $3
ORDER BY seq ASC
LIMIT $4;
```

Verify contiguity before returning `ReplayResult::Events`:

- If rows are missing at the beginning (e.g. `rows[0].seq != after.seq + 1` because old events were pruned), return `ReplayResult::Resync { rev: head }`.
- If `rows.len()` hits your replay cap before reaching `head.seq`, return `ReplayResult::Resync { rev: head }`.

### 4. Pruning Old Events

Run a periodic cleanup job (e.g. every few minutes):

```sql
DELETE FROM rspc_change_events
WHERE created_at < now() - interval '15 minutes';
```

Because `since()` checks `rows[0].seq == after.seq + 1`, any client reconnecting with a pruned cursor automatically receives `ReplayResult::Resync { rev: head }` and refreshes cleanly.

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
    fn on_committed(&self, event: &ChangeEvent) { /* wake local subscribers immediately */ }
}
```

Use it inside a mutation handler:

```rust
async fn complete_todo(ctx: AppCtx, id: u32, deps: rspc::Deps) -> Result<Todo, AppError> {
    let mut tx = ctx.db.begin().await?;
    let todo = sqlx::query_as!(Todo, "UPDATE todos SET done = true WHERE id = $1 RETURNING *", id)
        .fetch_one(&mut *tx)
        .await?;

    deps.write(AppTag::Todos(TodoTag::Id(id)));

    let committed = if let Some(pending) = deps.pending_change() {
        let (epoch, seq) = ctx.changelog.record_in_tx(&mut tx, &pending).await?;
        Some(pending.into_event(epoch, seq))
    } else {
        None
    };

    tx.commit().await?;
    if let Some(event) = committed {
        deps.mark_committed(event);
    }
    Ok(todo)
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
`Result<AppCtx, AuthError>`. Bind `org_scope` after login and reuse both
functions on the feed route. The application authenticates each new connection
and chooses the response for missing credentials or denied access.

```rust
use axum::{http::{HeaderMap, StatusCode}, routing::get};
use rspc_axum::{ChangeCursor, ChangeFeed, Endpoint};

let (procedures, _) = Router::new()
    .freshness(Freshness::with_changelog(pg_changelog.clone()))
    .then(login)
    .freshness_scope(org_scope)
    .mutation("todos.complete", complete_todo)
    .build()?;

let rpc_ctx = ctx.clone();
let (rpc, shutdown) = Endpoint::new(&procedures, move |()| rpc_ctx.clone())
    .mount_with_shutdown("/rspc");
let feed = ChangeFeed::for_procedures(&procedures)
    .expect("stateful changelog configured")
    .with_shutdown(shutdown);

let app = rpc.route("/rspc/_changes", get(
    move |headers: HeaderMap, cursor: ChangeCursor| {
        let ctx = ctx.clone();
        let feed = feed.clone();
        async move {
            let token = parse_token(&headers)?;
            let verified = login(ctx, token).await.map_err(|_| StatusCode::UNAUTHORIZED)?;
            let scope = org_scope(&verified).ok_or(StatusCode::FORBIDDEN)?;
            Ok::<_, StatusCode>(feed.stream(scope, cursor).await)
        }
    },
));
```

`ChangeFeed::for_procedures` reuses the router's change log and returns
`None` without one. The route chooses the partition. Always derive it from
verified access to that partition, even when the client supplies a cursor.

## Verifying Your Backend With the Conformance Suite

Run the built-in, zero-dependency conformance suite against your real database in `cargo test`:

```rust
use rspc::freshness::conformance::{
    ConformanceConfig, TransactionalFixture, verify_transactional_changelog,
};

#[tokio::test]
async fn pg_changelog_conformance() {
    let fixture = MyPgFixture::connect().await;
    verify_transactional_changelog(&fixture, ConformanceConfig::default())
        .await
        .expect("PgChangeLog violated rspc ChangeLog contract");
}
```
