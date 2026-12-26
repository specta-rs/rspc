import type { Api } from "./backend";

/**
 * Every write of the app and what it changes on screen, in one place for all components.
 *
 * Plain functions of `api`, so they work with the utils of any view: a hook, a server render, or
 * `withContext(api, { organization })`.
 */
export const createTodo = (api: Api) =>
  api.todos.create.mutationOptions({
    optimistic: ({ input, seq }, update) => {
      // The server assigns the id, so the row has a temporary one until it arrives.
      const row = { id: -seq, title: input.title, done: false };
      update(api.todos.list, (rows) => [...rows, row]);
      // The count is its own query and catches up at its own pace.
      update(api.todos.count, (n) => n + 1);
    },
  });

export const toggleTodo = (api: Api) =>
  api.todos.toggle.mutationOptions({
    optimistic: ({ input }, update) =>
      update(api.todos.list, (rows) =>
        rows.map((row) => (row.id === input.id ? { ...row, done: input.done } : row)),
      ),
  });

export const removeTodo = (api: Api) =>
  api.todos.remove.mutationOptions({
    optimistic: ({ input }, update) => {
      update(api.todos.list, (rows) => rows.filter((row) => row.id !== input.id));
      update(api.todos.count, (n) => n - 1);
    },
  });
