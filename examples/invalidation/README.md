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
| `get.at(1)` | Todo 1 refetches immediately. Todo 2 stays fresh. |
| `list.reference()` | Both the open and completed lists become stale. On the next read, todo 1 has moved from open to completed. |

The server regenerates `bindings.ts` at startup. After changing a procedure,
rerun the test and run `pnpm --filter @rspc/examples-invalidation typecheck`.
