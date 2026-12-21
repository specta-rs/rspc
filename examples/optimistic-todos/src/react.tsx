import { usePendingView } from "@rspc/tanstack-query/react";
import { useMutation, useQuery } from "@tanstack/react-query";
import type { FormEvent } from "react";

import type { Api } from "./backend";

export function TodoApp({ api }: { api: Api }) {
  const list = useQuery(api.todos.list.queryOptions());
  const count = useQuery(api.todos.count.queryOptions());
  const create = useMutation(api.todos.create.mutationOptions());
  const toggle = useMutation(api.todos.toggle.mutationOptions());
  const remove = useMutation(api.todos.remove.mutationOptions());

  // What the user sees: the server's rows with every unfinished write already applied.
  const todos = usePendingView(list.data, [
    [
      api.todos.create,
      // The server assigns the id, so the row gets a temporary one until it arrives.
      (rows, { input, seq }) => [...rows, { id: -seq, title: input.title, done: false }],
    ],
    [
      api.todos.toggle,
      (rows, { input }) =>
        rows.map((row) => (row.id === input.id ? { ...row, done: input.done } : row)),
    ],
    [api.todos.remove, (rows, { input }) => rows.filter((row) => row.id !== input.id)],
  ]);
  // The count is its own query and catches up at its own pace.
  const total = usePendingView(count.data, [
    [api.todos.create, (n) => n + 1],
    [api.todos.remove, (n) => n - 1],
  ]);

  function add(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const field = event.currentTarget.elements.namedItem("title") as HTMLInputElement;
    if (!field.value) return;
    create.mutate({ input: { title: field.value } });
    field.value = "";
  }

  return (
    <section>
      <form onSubmit={add}>
        <input name="title" placeholder="What needs doing?" />
        <button type="submit">Add</button>
      </form>
      {create.error?.kind === "domain" && <p role="alert">{create.error.error}</p>}
      <p data-testid="total">{total === undefined ? "…" : `${total} todos`}</p>
      <ul>
        {todos?.map((todo) => (
          <li key={todo.id} className={todo.done ? "done" : undefined}>
            <input
              type="checkbox"
              checked={todo.done}
              disabled={todo.id < 0}
              onChange={() => toggle.mutate({ input: { id: todo.id, done: !todo.done } })}
            />
            <span>{todo.title}</span>
            <button
              type="button"
              disabled={todo.id < 0}
              onClick={() => remove.mutate({ input: { id: todo.id } })}
            >
              Delete
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}
