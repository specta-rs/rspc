# Optimistic todos

One todo app, written for [React](src/react.tsx) and for [Solid 2](src/solid.tsx).
Adding, checking and deleting a todo shows at once, and the page never shows a
row twice or takes a change back while the server is answering.

Both apps read two queries, the list and a count. What a write changes on screen
is said once, on the [mutation](src/writes.ts):

```tsx
export const createTodo = (api: Api) =>
  api.todos.create.mutationOptions({
    optimistic: ({ input, seq }, update) => {
      const row = { id: -seq, title: input.title, done: false };
      update(api.todos.list, (rows) => [...rows, row]);
      update(api.todos.count, (n) => n + 1);
    },
  });
```

The components call `useQuery` and `useMutation` as usual. In Solid, `useQuery` is
wrapped once with `optimisticReads`.

The server assigns ids, so a new row has a temporary one until the list
contains the real row. The count reducers only add and subtract one. Neither
is safe to apply twice, and neither is: each query stops applying a write in the
step in which its own data is known to contain it.

The [backend](src/backend.ts) is an in-memory stand-in for an rspc router. It
answers the real HTTP transport in the wire format `rspc-axum` uses, so the
example runs without a server. A title containing `!` is rejected, which shows
a row being taken back.

Run from the repository root with Node.js 22+ and pnpm.

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-optimistic-todos...
pnpm --filter @rspc/tanstack-query build
pnpm --filter @rspc/examples-optimistic-todos test
pnpm --filter @rspc/examples-optimistic-todos typecheck
```

The [tests](test/scenario.ts) mount each app in a DOM, use it the way a person
would, and record every state the page goes through. They run twice, once with
a slow count and once with a slow list, so that each query in turn has the new
data long before its mutation is done. They also write while a refetch is under
way and let two writes overlap. Every recorded state is checked: no title appears
twice, a write that was shown stays shown, the count never reads 5 or 1, rows that
did not change keep their elements, and the page ends on what the server has.
