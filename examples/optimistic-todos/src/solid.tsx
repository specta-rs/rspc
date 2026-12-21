/** @jsxImportSource @solidjs/web */

import { createPendingView } from "@rspc/tanstack-query/solid";
import { useMutation, useQuery, useQueryClient } from "@tanstack/solid-query";
import { For, Loading, Show } from "solid-js";

import type { Api } from "./backend";

export function TodoApp(props: { api: Api }) {
  const queryClient = useQueryClient();
  const list = useQuery(() => props.api.todos.list.queryOptions());
  const count = useQuery(() => props.api.todos.count.queryOptions());
  const create = useMutation(() => props.api.todos.create.mutationOptions());
  const toggle = useMutation(() => props.api.todos.toggle.mutationOptions());
  const remove = useMutation(() => props.api.todos.remove.mutationOptions());

  // What the user sees: the server's rows with every unfinished write already applied.
  const todos = createPendingView(
    () => list.data,
    () => [
      [
        props.api.todos.create,
        // The server assigns the id, so the row gets a temporary one until it arrives.
        (rows, { input, seq }) => [...rows, { id: -seq, title: input.title, done: false }],
      ],
      [
        props.api.todos.toggle,
        (rows, { input }) =>
          rows.map((row) => (row.id === input.id ? { ...row, done: input.done } : row)),
      ],
      [props.api.todos.remove, (rows, { input }) => rows.filter((row) => row.id !== input.id)],
    ],
    () => ({ queryClient }),
  );
  // The count is its own query and catches up at its own pace.
  const total = createPendingView(
    () => count.data,
    () => [
      [props.api.todos.create, (n) => n + 1],
      [props.api.todos.remove, (n) => n - 1],
    ],
    () => ({ queryClient }),
  );

  function add(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
    event.preventDefault();
    const field = event.currentTarget.elements.namedItem("title") as HTMLInputElement;
    if (!field.value) return;
    void create.mutate({ input: { title: field.value } });
    field.value = "";
  }

  return (
    <section>
      <form onSubmit={add}>
        <input name="title" placeholder="What needs doing?" />
        <button type="submit">Add</button>
      </form>
      <Show when={create.error?.kind === "domain" && create.error}>
        {(error) => <p role="alert">{error().error}</p>}
      </Show>
      <Loading fallback={<p>Loading…</p>}>
        <p data-testid="total">{total()} todos</p>
        <ul>
          <For each={todos()} keyed={(todo) => todo.id}>
            {(todo) => (
              <li class={{ done: todo().done }}>
                <input
                  type="checkbox"
                  checked={todo().done}
                  disabled={todo().id < 0}
                  onChange={() =>
                    void toggle.mutate({ input: { id: todo().id, done: !todo().done } })
                  }
                />
                <span>{todo().title}</span>
                <button
                  type="button"
                  disabled={todo().id < 0}
                  onClick={() => void remove.mutate({ input: { id: todo().id } })}
                >
                  Delete
                </button>
              </li>
            )}
          </For>
        </ul>
      </Loading>
    </section>
  );
}
