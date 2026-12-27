# PostgreSQL ChangeLog

This standalone crate keeps the database driver in application code. The [todo router](src/demo.rs) writes a sharing decision and its invalidation or eviction tags in one transaction. See the [transactional recipe](../../docs/transactional-changelog.md) for the SQL and consistency rules.

## Run locally

Use a disposable PostgreSQL 17 database where your role can create tables. From this directory, set the connection string and start the server.

```sh
export DATABASE_URL=postgres://rspc:rspc@localhost:5432/rspc
cargo run
```

The example installs the [log tables](src/schema.sql) and `rspc_demo_todos` on startup. It uses a single server-selected scope, unauthenticated loopback HTTP, and short-lived `NoTls` database connections. Use verified identities, a connection pool, and appropriate transport security in a deployed application. Scope names and todo identifiers are visible in change metadata.

Watch the feed in another terminal.

```sh
curl -N http://127.0.0.1:4000/rspc/changes
```

Use a third terminal to share and revoke a todo.

```sh
base=http://127.0.0.1:4000/rspc
curl --json '{"input":"one"}' "$base/todos.share"
curl "$base/todos.list"
curl --json '{"input":"one"}' "$base/todos.revoke"
```

Reconnect with `curl -N -H "Last-Event-ID: $rev" "$base/changes"`, setting `rev` to a previous SSE `id`. The feed replays subsequent changes before `ready`. An unknown epoch, missing successor, or more than 256 missed changes produces `resync`. Schedule `prune_keeping_latest_per_scope(scope, keep)` separately to bound retention.

## Test

```sh
cargo test
# Live tests require DATABASE_URL. Each run writes unique scopes.
cargo test -- --ignored --nocapture
cargo test --release -- --ignored --nocapture
```

The [conformance suite](src/conformance.rs) exercises concurrent writes and transaction ordering. The [two-host tests](tests/postgres.rs) run independent Axum servers and PostgreSQL listeners, interrupt delivery on the committing host, and verify replay, eviction, pruning, and rollback over HTTP/SSE.
