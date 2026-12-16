# Query invalidation

Complete one of two todos and watch which cached queries change. The
[Rust server](src/main.rs) keeps the todos in memory. The [TypeScript test](todos.test.ts)
starts it on a local port, uses the [generated bindings](bindings.ts) to call it
over HTTP, then shuts it down.

Run from the repository root with Rust, Node.js 22+ and pnpm installed.

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-invalidation...
pnpm --filter @rspc/examples-invalidation test:e2e
```

The test sets `staleTime: Infinity` so time alone cannot trigger a refresh.
It keeps the first todo active with a `QueryObserver` and calls
`todos.complete` with ID 1. The mutation returns `()` and two hints.

| Rust target | What the client observes |
| --- | --- |
| `changes.invalidate(get, 1)` | The mutation response includes the updated todo 1. Todo 2 stays fresh. |
| `.invalidates_all(list)` | Both the open and completed lists become stale. On the next read, todo 1 has moved from open to completed. |

The router checks the declared list target at build time. Keep conditional or
input-specific hints in the handler by taking a final `changes: Invalidator` argument.

The second write runs with only the open list mounted. The response carries
that filtered list. The completed list and second detail become stale.
Each write takes exactly one POST. Rust enables the procedures with
`.single_flight(true)` and gives Axum a budget of two matching reads
in 250 ms via `SingleFlight`. The adapter offers up to eight candidates
and requests at most one matching read in 150 ms.

Finally, the plain client requests four queries when completing todo 2
again. The server skips the unrelated detail for todo 1 before counting
reads. Asking for one returns one. Asking for eight returns two, the
server limit. Both responses still contain both invalidation hints.

The server regenerates `bindings.ts` at startup. After changing a procedure,
rerun the test and run `pnpm --filter @rspc/examples-invalidation typecheck`.

## Moving between projects

The [collections server](src/bin/collections.rs) flattens a `Bucket` into
`Page`, so both have identical JSON fields `project` and `done`. Only the
page has a cursor. Declare the key on the external query input and enqueue
one hint per affected bucket while the old row is still available.

```rust
impl CollectionInput for Page {
    type Key = Bucket;
}

// In the mutation, before replacing the row
for bucket in [&todo.bucket, &update.bucket] {
    changes.invalidate_collection(list, bucket.clone()).map_err(|e| e.to_string())?;
}
```

Use the previous bucket for deletion, the new one for creation and both for
a move. The key must use the same top-level wire names and scalar encodings
as the input. Rust checks the key type. The application owns that encoding
contract. Use family hints for opaque mappings or changes affecting every
bucket. The detail and counts use exact hints.

The [HTTP test](collections.test.ts) moves todo 7 from open in A to completed
in B. Each of four buckets has two ordinary pages and a two-page infinite
query. With automatic inline refresh disabled, rereading the screen fetches
8 pages. A client that ignores `collectionV1` fetches 16. Both
runs verify the same counts, shifted page boundary and previously empty
destination. The reverse move checks explicit single-flight offers.

## Read a newly created todo

The server assigns the ID and returns `Created { id }`. The declaration
`mutation(create).created_detail(get, |created| created.id)` lets callers
request the independently authorized detail. Both procedures opt into
single-flight. The mapping reads the serialized public result, so the
result type must deserialize its own wire shape. Use a cheap, pure mapping.
The handler still calls `changes.invalidate(get, id)` before committing.

```ts
const client = createClient<Procedures>({ ...rpc, transport: httpTransport({ url }) });
const result = await client.todos.create.execute(null, {
  refresh: ["createdDetail"],
});
const detail = result.refreshed[0]; // { input: number, data: Todo } | undefined
const todo = detail ? detail.data : await client.todos.get.query(result.data.id);
```

The generated `rpc` metadata supplies the target path. A denied, timed-out
or oversized read leaves the creation and hints intact. The optional
fallback above issues only a query. The caller decides how to use the
detail, and no cache entry is created or overwritten.

## Live invalidation

The same test command runs [live.test.ts](live.test.ts) against a second
[Axum binary](src/bin/live.rs) on an ephemeral port. To run just this example
after installing the dependencies above, use the following commands.

```sh
export CARGO_BUILD_JOBS=2
cargo test -p example-invalidation --bin live
pnpm --filter @rspc/examples-invalidation exec vitest run live.test.ts
```

Alice and a read-only guest have separate caches with infinite freshness.
Bob belongs to a different account and shares the guest's QueryClient to
catch any invalidation that accidentally matches a path across accounts.
The server uses fixed demo sessions. In production, derive membership from
verified credentials. Every member here can see every todo ID in their account.

Only the writer receives the mutation result and single-flight reads.
The server projects each commit into two permitted hints, one exact detail
and the list family. The test checks those against the actual receipt.
The guest sees neither the nonce nor the raw edit. Each reader fetches
through its own middleware. Revocation wakes an idle subscription and
terminates it before another change can reach the guest.

With the first detail and completed list active, the test asserts these
request counts after warm-up, excluding the existing SSE connections.

| Scenario | Writer | Guest | Bob |
| --- | --- | --- | --- |
| Event before receipt | 1 POST, 0 GET | 2 GET | 0 |
| Event after receipt, guest disconnected | 1 POST, 0 GET | 0 | 0 |
| Guest reconnect | 0 | 1 subscription and 2 GET | 0 |
| Lost receipt | 1 POST, 2 GET | 2 GET | 0 |

The Rust test overflows the actual broadcast channel before polling
`ready`. The client test injects a resync, reorders and duplicates real
events, and holds HTTP responses to exercise pending loaders and bursts.
The example keeps no retained log. It registers a receiver and captures
the revision under one lock, including after lag. Reconnect refreshes the
authorized snapshot. Publication after commit can lose a notification on
a crash. Use a transactional outbox, a retained change log or periodic
reconciliation for stronger guarantees. See the [adapter guide](../../packages/tanstack-query/README.md#live-invalidation)
for scope, correlation and cleanup.
