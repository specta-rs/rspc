import { useMutation, useQuery } from "@tanstack/react-query";
import type { FormEvent } from "react";

import type { Api } from "./backend";
import { createTodo, removeTodo, toggleTodo } from "./writes";

export function TodoApp({ api }: { api: Api }) {
  // Both show the server's data with every unfinished write already applied.
  const { data: todos } = useQuery(api.todos.list.queryOptions());
  const { data: total } = useQuery(api.todos.count.queryOptions());
  const create = useMutation(createTodo(api));
  const toggle = useMutation(toggleTodo(api));
  const remove = useMutation(removeTodo(api));

  function add(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const field = event.currentTarget.elements.namedItem("title") as HTMLInputElement;
    if (!field.value) return;
    create.mutate({ title: field.value });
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
              onChange={() => toggle.mutate({ id: todo.id, done: !todo.done })}
            />
            <span>{todo.title}</span>
            <button
              type="button"
              disabled={todo.id < 0}
              onClick={() => remove.mutate({ id: todo.id })}
            >
              Delete
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}
