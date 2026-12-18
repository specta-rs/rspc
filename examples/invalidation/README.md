# Cache Freshness & Invalidation

End-to-end demo of rspc's cache freshness system:

- **Enum-only hierarchical tags** (`#[derive(rspc::Tag)]`) with `#[tag(all)]` and nested enums (`AppTag::Todos(TodoTag::Id(id))`, `AppTag::Todos(TodoTag::Bucket(done))`, `AppTag::Notice`).
- **Static & dynamic tag declarations** (`.reads`, `.writes`, `.evicts` on procedures, plus `Deps` handler parameter for dynamic tags).
- **1-RTT cursor-chained infinite SFM** (`.cursor(cursor!(cursor => next_cursor))` on `todos.list`): declarative pagination infers `initialPageParam` and `getNextPageParam` in TypeScript and refreshes multiple pages in one POST while preserving the exact JS object reference of unchanged pages.
- **Stateless `etag` / `unchanged: true`**: `todos.count` stays `4` when completing a todo, so SFM returns `unchanged: true` with zero payload bytes and zero observer re-renders.
- **App-mounted SSE `/_changes` live feed** (`rspc_axum::ChangeFeed` + `ChangeCursor`): application owns the route, scope resolution, and access control; converges a second client in real time, deduplicates early SSE echoes on the mutating client, and purges deleted notices via `evict`.

Run from the repository root with Rust, Node.js 22+ and pnpm installed:

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-invalidation...
pnpm --filter @rspc/examples-invalidation test:e2e
pnpm --filter @rspc/examples-invalidation typecheck
```
