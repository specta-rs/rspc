# Optimistic todos

One todo app, written for [React](src/react.tsx) and for [Solid 2](src/solid.tsx).
Adding, checking and deleting a todo shows at once, and the page never shows a
row twice or takes a change back while the server is answering.

Both apps read two queries, the list and a count, and describe each write as a
reducer over the data on screen:

```tsx
const todos = usePendingView(list.data, [
  [
    api.todos.create,
    (rows, { input, seq }) => [...rows, { id: -seq, title: input.title, done: false }],
  ],
  [
    api.todos.toggle,
    (rows, { input }) =>
      rows.map((row) => (row.id === input.id ? { ...row, done: input.done } : row)),
  ],
  [api.todos.remove, (rows, { input }) => rows.filter((row) => row.id !== input.id)],
]);
const total = usePendingView(count.data, [
  [api.todos.create, (n) => n + 1],
  [api.todos.remove, (n) => n - 1],
]);
```

The server assigns ids, so a new row has a temporary one until the list
contains the real row. The count reducers only add and subtract one. Neither
is safe to apply twice, and neither is: a mutation stays pending until its
slowest read has landed, and each view stops applying a write as soon as its
own data reflects it.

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
data long before its mutation is done. Every recorded state is checked: no
title appears twice, a write that was shown stays shown, the count never
reads 4 or 1, and the page ends on what the server has.
