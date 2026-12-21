# Advanced Cache & Navigation Patterns

This guide covers involved client/server patterns built on top of `rspc`'s
[causal freshness](../packages/tanstack-query/README.md#single-flight-mutations),
warm single-flight mutations, `withContext`, and optimistic pending views —
without custom wire DSLs or patching TanStack Query.

---

## 1. Create → Navigate with Zero Navigation GETs

Warm single-flight mutations (`freshness({ singleFlight: true })`) automatically
refresh queries already mounted in `QueryCache` (such as filtered or paginated
`todos.list` views) inside the same `POST`.

For a **create → navigate** flow, the destination detail query (`todos.byId`) is
still **cold** until the user navigates to `/todos/${id}`. You have two clean
patterns depending on whether `create` should own the detail projection or stay
lean.

### Pattern A: Return the Authorized Detail DTO & Seed in `onSuccess` (0 Navigation GETs)

Share the detail loader between `todos.create` and `todos.byId` on the server so
both enforce the same authorization and projection, while `todos.create` still
declares `deps.write(...)` so mounted lists update inline via warm SFM:

```rust
use std::sync::Arc;
use rspc::{Deps, Freshness, Router, Tag, cursor, freshness::InMemoryChangeLog, mutation, query};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Tag)]
enum TodoTag {
    #[tag(all)]
    All,
    Id(u32),
}

#[derive(Clone, Serialize, Deserialize, Type)]
struct TodoKey {
    org_id: String,
    todo_id: u32,
}

#[derive(Clone, Serialize, Deserialize, Type)]
struct CreateTodoInput {
    org_id: String,
    title: String,
}

#[derive(Clone, Serialize, Deserialize, Type)]
struct TodoDetail {
    org_id: String,
    id: u32,
    title: String,
    done: bool,
    // ...joins, assignee summary, permissions, etc.
}

async fn load_todo_detail(ctx: &Ctx, key: &TodoKey) -> Result<TodoDetail, AppError> {
    // Single source of truth for row authorization + detail DTO assembly.
    db::load_todo_detail(ctx, &key.org_id, key.todo_id).await
}

async fn get_todo(ctx: Ctx, key: TodoKey, deps: Deps) -> Result<TodoDetail, AppError> {
    deps.read(TodoTag::Id(key.todo_id));
    load_todo_detail(&ctx, &key).await
}

async fn create_todo(
    ctx: Ctx,
    input: CreateTodoInput,
    deps: Deps,
) -> Result<TodoDetail, AppError> {
    let todo_id = db::insert_todo(&ctx, &input.org_id, &input.title).await?;
    deps.write(TodoTag::All);
    load_todo_detail(
        &ctx,
        &TodoKey {
            org_id: input.org_id,
            todo_id,
        },
    )
    .await
}

let todos = Router::<Ctx>::new()
    .single_flight(true)
    .procedure("byId", query(get_todo).reads([TodoTag::All]))
    .procedure("list", query(list_todos).cursor(cursor!(cursor => next_cursor)))
    .mutation("create", create_todo);
```

On the client, seed the exact `queryKey` inside `onSuccess` and navigate:

```tsx
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

function CreateTodoForm({ orgId }: { orgId: string }) {
  const queryClient = useQueryClient();
  const navigate = useNavigate();

  const createTodo = useMutation(
    api.todos.create.mutationOptions({
      onSuccess: (created) => {
        // 1. Mounted lists (e.g. `todos.list`) are ALREADY updated via warm SFM
        //    before `onSuccess` runs, and `create`'s own `change` has already
        //    been reconciled so it won't invalidate this seeded entry.
        // 2. Seed `todos.byId` using the adapter's typed key builder (works for
        //    composite struct inputs, `withContext` views, and `u64`/`bigint` codecs).
        queryClient.setQueryData(
          api.todos.byId.queryKey({
            input: { org_id: created.org_id, todo_id: created.id },
          }),
          created,
        );
        navigate(`/orgs/${created.org_id}/todos/${created.id}`);
      },
    }),
  );

  return (
    <button
      disabled={createTodo.isPending}
      onClick={() => createTodo.mutate({ input: { org_id: orgId, title: "Ship it" } })}
    >
      Create
    </button>
  );
}

function TodoDetailPage({ orgId, todoId }: { orgId: string; todoId: number }) {
  // With `staleTime: Infinity` (or `staleTime > 0`) and non-zero `gcTime`,
  // mounts straight from the seeded entry with 0 navigation GETs.
  const { data } = useQuery(
    api.todos.byId.queryOptions({ input: { org_id: orgId, todo_id: todoId } }),
  );
  return <h1>{data?.title}</h1>;
}
```

#### How `rspc`'s freshness engine treats a `setQueryData`-seeded entry

Understanding the exact lifecycle avoids surprises in production:

1. **Timing (`onSuccess` runs post-reconciliation):** `rspc`'s `mutationFn`
   applies warm SFM slots and finishes reconciling `create`'s own `change`
   _before_ resolving. Calling `setQueryData` in `onSuccess` therefore seeds the
   detail query _after_ `create`'s own invalidation pass has finished.
2. **Initial state is `hydrated` (uncertified):** Because `setQueryData` is a
   local client write rather than a fresh query response, `rspc` marks the entry
   `hydrated` (no `rev` or `etag` yet):
   - It paints immediately with **0 GETs** (provided `staleTime > 0` / `Infinity`).
   - If `todos.byId` declares static `.reads([TodoTag::All])`, the hydrated
     entry inherits those static tags immediately — unrelated writes (e.g.
     `Users`) leave it untouched, while any write to `TodoTag::All` invalidates
     it once, refetches via GET, and promotes it to `fresh` with full `rev`,
     `etag`, and dynamic `TodoTag::Id(id)` tags.
   - If `todos.byId` declares **no** static `.reads(...)` (dynamic `deps.read(...)`
     only), `rspc` degrades safely and invalidates/evicts the uncertified
     `hydrated` entry conservatively on the next change in scope, upgrading it
     to `fresh` with exact dynamic tags on that single refetch.
   - If an SSE `ready` or `resync` event indicates the scope advanced,
     `resync-hydrated` reconciles it automatically.
3. **Wire codecs (`u64` / `bigint`) and `withContext`:** Always build the key
   with `api.todos.byId.queryKey({ input })` from the **same scoped `api` view**
   that `<TodoDetailPage />` uses. `queryKey()` automatically encodes wire
   inputs (e.g. `bigint` → decimal string for `u64`) and attaches the view's
   `ContextHeader` IDs so tenants never share seeded cache entries.

### Pattern B: Lean `create` (`{ id }`) + Route Prefetch / Normal GET

When `todos.create` intentionally stays lean (e.g. returning only `{ id }`
because `todos.byId` has expensive separate middleware, different rate limits,
or aggregates across services you don't want on the write path):

```tsx
const createTodo = useMutation(
  api.todos.create.mutationOptions({
    onSuccess: ({ id }) => {
      // Optional: kick off the detail GET immediately while the router transitions.
      void queryClient.prefetchQuery(api.todos.byId.queryOptions({ input: id }));
      navigate(`/todos/${id}`);
    },
  }),
);
```

Mounted lists still refresh in 1 RTT via warm SFM, and `<TodoDetail />` receives
a fully certified `fresh` entry (`rev`, `tags`, `etag`, `maxAgeMs`) on its very
first response.

### Choosing Between Patterns

| Requirement                                         | Pattern A (`return detail` + `setQueryData`) | Pattern B (`return { id }` + GET / `prefetchQuery`) |
| --------------------------------------------------- | -------------------------------------------- | --------------------------------------------------- |
| Navigation GETs                                     | **0** (with `staleTime > 0`)                 | **1** (parallelized with route transition)          |
| Composite / struct query keys (`{ orgId, todoId }`) | Works natively                               | Works natively                                      |
| `withContext` multi-tenant & `u64` codecs           | Works via `api.*.queryKey(...)`              | Works natively                                      |
| Keeps `create` decoupled from detail projection     | Shares `load_todo_detail` helper             | Fully decoupled                                     |
| Certified ETag & dynamic tags before first refetch  | Promoted on first invalidation/refetch       | Immediate on first GET                              |

> **Note on server-derived single-flight reads (`.fromResult()`):** Automatically
> cold-seeding a query from inside `mutationFn` without changing the mutation's
> return type requires `@tanstack/query-core` to expose `mutationId` on
> `MutationFunctionContext` so `queryClient.clear()` during `async onMutate` can
> never leak pre-logout data into a new session. Upstream proposal:
> [TanStack/query#12870](https://github.com/TanStack/query/discussions/12870) ·
> rspc tracking issue: [specta-rs/rspc#411](https://github.com/specta-rs/rspc/issues/411).

---

## 2. Combining Create → Navigate with an Optimistic Row & `scope`

When a user creates items rapidly from a list view (or stays on the list while a
create is in flight), combine a pending view, `scope`, and warm SFM so the list
shows the optimistic row immediately and hands off to authoritative server data
without a flash or a duplicate:

```tsx
import { usePendingView } from "@rspc/tanstack-query/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

function TodoWorkspace({ orgId }: { orgId: string }) {
  const queryClient = useQueryClient();
  const navigate = useNavigate();

  const list = useQuery(api.todos.list.queryOptions({ input: { org_id: orgId } }));

  const createTodo = useMutation({
    ...api.todos.create.mutationOptions({
      onSuccess: (created) => {
        queryClient.setQueryData(
          api.todos.byId.queryKey({ input: { org_id: created.org_id, todo_id: created.id } }),
          created,
        );
        navigate(`/orgs/${created.org_id}/todos/${created.id}`);
      },
    }),
    // Serialize writes in the same entity family so overlapping mutations don't race.
    scope: { id: `todos:${orgId}` },
  });

  const todos = usePendingView(list.data ?? [], [
    [
      api.todos.create,
      (todos, { input, seq, paused }) =>
        input.org_id === orgId
          ? // `-seq` is a deterministic temporary key from `Mutation.mutationId`.
            [...todos, { id: -seq, org_id: orgId, title: input.title, done: false, paused }]
          : todos,
    ],
  ]);

  return (
    <ul>
      {todos.map((t) => (
        <li key={t.id} style={{ opacity: t.id < 0 ? 0.6 : 1 }}>
          {t.title}
        </li>
      ))}
    </ul>
  );
}
```

`rspc` keeps the mutation in `status: "pending"` until warm SFM (or a
reconciliation refetch) has updated every matched query, and TanStack then
awaits `onSuccess`. The list usually has the real row well before that. The
view drops the optimistic row on the render where the list first contains the
real one, not when the mutation settles, so the row is never shown twice — and
if you navigate inside `onSuccess`, `todos.byId` is already populated before
the detail route renders. See
[Optimistic UI](../packages/tanstack-query/README.md#optimistic-ui) for the
full contract.

---

## 3. Multi-Tenant Switch & Logout Contract

When signing out or switching accounts/organizations in a single-page app:

1. **Reject stale credentials inside your `contextHeader` provider** (don't read
   mutable global state that silently switches users mid-flight):

   ```ts
   const auth = contextHeader("auth", {
     id: `${userId}:${orgId}`,
     value: async ({ signal }) => {
       const token = await getTokenForSession(userId, orgId, signal);
       if (!token) throw new Error("Session ended");
       return `Bearer ${token}`;
     },
   });
   const scopedClient = withContext(rootClient, { auth });
   ```

2. **Guard manual `onSuccess` cache writes against session changes** when
   seeding via `setQueryData`:

   ```ts
   onSuccess: (created) => {
     if (currentSessionId() !== capturedSessionId) return;
     queryClient.setQueryData(
       scopedApi.todos.byId.queryKey({ input: { org_id: created.org_id, todo_id: created.id } }),
       created,
     );
   };
   ```

3. **Always clear sessions with `queryClient.clear()`** (which clears both
   `QueryCache` and `MutationCache` and resets active freshness tracking) and
   dispose any live SSE change feed handle (`feed.dispose()`).
