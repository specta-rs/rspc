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
