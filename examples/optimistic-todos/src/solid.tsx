/** @jsxImportSource @solidjs/web */

import { optimisticReads } from "@rspc/tanstack-query/solid";
import * as tanstack from "@tanstack/solid-query";
import { For, Loading, Show } from "solid-js";

import type { Api } from "./backend";
import { createTodo, removeTodo, toggleTodo } from "./writes";

// Once per app. Solid holds updates until a mutation or refetch is done; this shows writes at once.
const useQuery = optimisticReads(tanstack.useQuery);

export function TodoApp(props: { api: Api }) {
  // Both show the server's data with every unfinished write already applied.
  const list = useQuery(() => props.api.todos.list.queryOptions());
  const count = useQuery(() => props.api.todos.count.queryOptions());
  const create = tanstack.useMutation(() => createTodo(props.api));
  const toggle = tanstack.useMutation(() => toggleTodo(props.api));
  const remove = tanstack.useMutation(() => removeTodo(props.api));

  function add(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
    event.preventDefault();
    const field = event.currentTarget.elements.namedItem("title") as HTMLInputElement;
    if (!field.value) return;
    void create.mutate({ title: field.value });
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
        <p data-testid="total">{count.data} todos</p>
        <ul>
          <For each={list.data}>
            {(todo) => (
              <li class={{ done: todo.done }}>
                <input
                  type="checkbox"
                  checked={todo.done}
                  disabled={todo.id < 0}
                  onChange={() => void toggle.mutate({ id: todo.id, done: !todo.done })}
                />
                <span>{todo.title}</span>
                <button
                  type="button"
                  disabled={todo.id < 0}
                  onClick={() => void remove.mutate({ id: todo.id })}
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
