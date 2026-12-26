import { createClient, type FetchLike, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { optimistic } from "@rspc/tanstack-query/optimistic";

export type Todo = { id: number; title: string; done: boolean };

/** What `rspc::Typescript` would export for this router. */
export type Procedures = {
  todos: {
    list: { kind: "query"; input: null; output: Todo[]; error: string };
    count: { kind: "query"; input: null; output: number; error: string };
    create: { kind: "mutation"; input: { title: string }; output: Todo; error: string };
    toggle: { kind: "mutation"; input: { id: number; done: boolean }; output: Todo; error: string };
    remove: { kind: "mutation"; input: { id: number }; output: null; error: string };
  };
};

type Name = keyof Procedures["todos"];

export interface BackendOptions {
  /** Rows the server starts with. */
  seed?: readonly string[];
  /** Milliseconds each procedure takes. Reads that differ are what make handoff hard. */
  latency?: Partial<Record<Name, number>>;
}

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
/** A successful write, with the receipt that tells the client which reads it made stale. */
const written = (data: unknown) =>
  json({ type: "ok", data, change: { tags: ["Todos"], evict: [] } });

/**
 * An in-memory stand-in for an rspc router, so the example runs without a server. It answers the
 * real HTTP transport in the wire format `rspc-axum` uses: every write carries a `change` receipt,
 * and a title containing `!` is rejected the way a validation error would be.
 */
export function createBackend({ seed = ["Buy milk", "Walk dog"], latency = {} }: BackendOptions) {
  let todos: Todo[] = seed.map((title, index) => ({ id: index + 1, title, done: false }));
  let nextId = 100;

  const fetch: FetchLike = async (url, init) => {
    const name = new URL(url, "http://backend").pathname.split(".").at(-1) as Name;
    await new Promise((resolve) => setTimeout(resolve, latency[name] ?? 0));
    if (name === "list") return json({ type: "ok", data: todos });
    if (name === "count") return json({ type: "ok", data: todos.length });

    const { input } = JSON.parse(String(init?.body)) as { input: any };
    if (name === "create") {
      if (input.title.includes("!")) return json({ type: "error", error: "No shouting" }, 422);
      const todo = { id: nextId++, title: input.title, done: false };
      todos = [...todos, todo];
      return written(todo);
    }
    if (name === "toggle") {
      todos = todos.map((todo) => (todo.id === input.id ? { ...todo, done: input.done } : todo));
      return written(todos.find((todo) => todo.id === input.id));
    }
    todos = todos.filter((todo) => todo.id !== input.id);
    return written(null);
  };

  const client = createClient<Procedures>({
    transport: httpTransport({ url: "http://backend/rspc", fetch }),
  });
  return {
    api: createTanstackQueryUtils(client, { optimistic: optimistic() }),
    /** The rows as the server has them now. */
    todos: () => todos,
  };
}

export type Api = ReturnType<typeof createBackend>["api"];
