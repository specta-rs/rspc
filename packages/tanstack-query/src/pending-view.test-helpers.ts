import {
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type CursorDescriptor,
  type FetchLike,
  httpTransport,
  withContext,
} from "@rspc/client";
import { MutationObserver, type MutationObserverOptions, QueryClient } from "@tanstack/query-core";
import { expect, it } from "vitest";

import { createTanstackQueryUtils } from "./index";
import type { PendingRules } from "./pending-view";

export type Todo = { id: number; title: string; done: boolean };
export type TodoPage = { items: Todo[]; next: number | null };
type AppError = { code: "Rejected" };
type Org = { org: ContextHeaderValue<"org"> | null };
type Proc<K, I, O> = { kind: K; input: I; output: O; error: AppError; context: Org };

export type TodoProcedures = {
  todos: {
    list: Proc<"query", null, Todo[]>;
    byId: Proc<"query", number, Todo | null>;
    count: Proc<"query", null, number>;
    page: Proc<"query", { cursor: number | null }, TodoPage> & {
      cursor: { field: "cursor"; next: readonly ["next"]; initial: "null"; nextOptional: false };
    };
    create: Proc<"mutation", { title: string }, Todo>;
    toggle: Proc<"mutation", { id: number; done: boolean }, Todo>;
    rename: Proc<"mutation", { id: number; title: string }, Todo>;
    remove: Proc<"mutation", { id: number }, null>;
    clear: Proc<"mutation", null, null>;
  };
};

const PATHS = ["list", "byId", "count", "page", "create", "toggle", "rename", "remove", "clear"];
const PAGE_CURSOR: CursorDescriptor = {
  field: "cursor",
  next: ["next"],
  initial: "null",
  nextOptional: false,
};
const PAGE_SIZE = 2;

export const tick = (ms = 20) => new Promise((resolve) => setTimeout(resolve, ms));

/** Compact row text. Optimistic rows have negative ids and print as `tmp`. */
export const show = (todos: readonly Todo[] | undefined) =>
  todos === undefined
    ? "loading"
    : todos.map((t) => `${t.id < 0 ? "tmp" : t.id}:${t.title}${t.done ? "+" : ""}`).join(" ");

/** Add what a view shows to the frames it has `seen`, without consecutive repeats. */
export const record = (seen: string[], frame: string) => {
  if (seen.at(-1) !== frame) seen.push(frame);
};

export const newQueryClient = () =>
  new QueryClient({ defaultOptions: { queries: { staleTime: Infinity, retry: false } } });

type AnyMutationOptions = MutationObserverOptions<any, any, any, any>;

/** Start a mutation outside any framework. Its rejection is the test's to inspect. */
export function startMutation(qc: QueryClient, options: AnyMutationOptions, variables?: unknown) {
  const result = new MutationObserver(qc, options).mutate(variables);
  result.catch(() => {});
  return result;
}

export type TodoApi = ReturnType<ReturnType<typeof todoServer>["utils"]>;
type Write = "create" | "toggle" | "rename" | "remove" | "clear";
/** One rule over `D` for each of the named mutations, in order. */
type Rules<D, W extends Write[]> = PendingRules<D, { [I in keyof W]: TodoApi["todos"][W[I]] }>;
type TodoRules = Rules<Todo[], ["create", "toggle", "rename", "remove", "clear"]>;

/** The rules a todo list needs, shared by most tests. */
export const todoRules = (api: TodoApi): TodoRules => [
  [
    api.todos.create,
    (list, { input, seq }) => [...list, { id: -seq, title: input.title, done: false }],
  ],
  [
    api.todos.toggle,
    (list, { input }) => list.map((t) => (t.id === input.id ? { ...t, done: input.done } : t)),
  ],
  [
    api.todos.rename,
    (list, { input }) => list.map((t) => (t.id === input.id ? { ...t, title: input.title } : t)),
  ],
  [api.todos.remove, (list, { input }) => list.filter((t) => t.id !== input.id)],
  [api.todos.clear, () => []],
];

/** Rules that are not idempotent: applied to a count that has the write, they count twice. */
export const countRules = (api: TodoApi): Rules<number, ["create", "remove"]> => [
  [api.todos.create, (n) => n + 1],
  [api.todos.remove, (n) => n - 1],
];

/**
 * An in-memory todo backend behind the real HTTP transport. Each organization has its own rows,
 * every write returns a `change` receipt unless `receipts` is off, and any request can be held
 * in flight.
 */
export function todoServer(seed: readonly string[] = ["a", "b"], receipts = true) {
  const orgs = new Map<string, Todo[]>();
  const held = new Map<string, PromiseWithResolvers<void>[]>();
  const failing = new Map<string, "reject" | "drop">();
  const requests: string[] = [];
  let nextId = 100;

  const rows = (org: string) => {
    let todos = orgs.get(org);
    if (!todos) {
      todos = seed.map((title, index) => ({ id: index + 1, title, done: false }));
      orgs.set(org, todos);
    }
    return todos;
  };
  const json = (body: unknown, status = 200) =>
    new Response(JSON.stringify(body), {
      status,
      headers: { "content-type": "application/json" },
    });

  const fetch: FetchLike = async (url, init) => {
    const target = new URL(url, "http://test");
    const name = target.pathname.split(".").at(-1)!;
    const org = init?.headers?.get("x-org") ?? "";
    requests.push(name);
    await held.get(name)?.shift()?.promise;
    const todos = rows(org);

    if (init?.method !== "POST") {
      const raw = target.searchParams.get("input");
      const input = raw === null ? null : (JSON.parse(raw) as unknown);
      if (name === "list") return json({ type: "ok", data: todos });
      if (name === "count") return json({ type: "ok", data: todos.length });
      if (name === "byId") {
        return json({ type: "ok", data: todos.find((t) => t.id === input) ?? null });
      }
      const start = (input as { cursor: number | null }).cursor ?? 0;
      const end = start + PAGE_SIZE;
      return json({
        type: "ok",
        data: { items: todos.slice(start, end), next: end < todos.length ? end : null },
      });
    }

    const { input } = JSON.parse(String(init.body)) as { input: any };
    const failure = failing.get(name);
    failing.delete(name);
    if (failure === "reject") return json({ type: "error", error: { code: "Rejected" } }, 422);

    let data: unknown = null;
    if (name === "create") {
      data = { id: nextId++, title: input.title, done: false };
      todos.push(data as Todo);
    } else if (name === "toggle" || name === "rename") {
      const index = todos.findIndex((t) => t.id === input.id);
      todos[index] = { ...todos[index], ...input };
      data = todos[index];
    } else if (name === "remove") {
      orgs.set(
        org,
        todos.filter((t) => t.id !== input.id),
      );
    } else {
      orgs.set(org, []);
    }
    // The write is committed, but its acknowledgement never arrives.
    if (failure === "drop") throw new TypeError("connection lost");
    return json({
      type: "ok",
      data,
      ...(receipts && { change: { tags: ["Todos"], evict: [] } }),
    });
  };

  const root = createClient<TodoProcedures>({
    contextHeaders: { org: "x-org" },
    procedureContext: PATHS.map((name) => [["todos", name], [["org", false]]]),
    cursors: [[["todos", "page"], PAGE_CURSOR]],
    transport: httpTransport({ url: "http://test/rpc", fetch }),
  });

  return {
    /** Query utils bound to one organization, or to none. A new view on every call. */
    utils: (org: string | null = null) =>
      createTanstackQueryUtils(
        withContext(root, { org: org === null ? null : contextHeader("org", org) }),
      ),
    requests,
    rows,
    /** Hold the next request to a procedure in flight until the returned function is called. */
    hold(name: string) {
      const gate = Promise.withResolvers<void>();
      held.set(name, [...(held.get(name) ?? []), gate]);
      return () => gate.resolve();
    },
    /** Make the next call of a mutation fail: rejected up front, or committed with a lost reply. */
    fail(name: string, how: "reject" | "drop") {
      failing.set(name, how);
    },
  };
}

/** What a framework's tests supply so that one scenario runs against both views. */
export interface ViewHarness {
  readonly qc: QueryClient;
  /**
   * Show the list and the count of `api` through pending views and record their frames. `naive`
   * is the list with every pending mutation folded in, where the framework can select them.
   */
  mount(api: TodoApi): Promise<{ view: string[]; total: string[]; naive?: string[] }>;
  /** Run `fn`, then wait for the frame it leaves on screen. */
  step(fn?: () => unknown): Promise<void>;
  /** Start a write the way the framework's own `useMutation` does. */
  write(options: AnyMutationOptions, variables?: unknown): Promise<unknown>;
}

/** Registers the scenarios that the view of every framework must pass. */
export function sharedScenarios(h: ViewHarness) {
  it("projects create, toggle and remove onto one list and hands each write off without a duplicate or a flash", async () => {
    const server = todoServer();
    const { create, toggle, remove } = server.utils().todos;
    const seen = await h.mount(server.utils());
    expect(seen.view).toEqual(["loading", "1:a 2:b"]);

    // The write is in flight: the row is optimistic, also when `write` runs inside an action.
    let write = server.hold("create");
    let read = server.hold("count");
    await h.step(() => h.write(create.mutationOptions(), { input: { title: "c" } }));
    expect(seen.view.at(-1)).toBe("1:a 2:b tmp:c");
    expect(seen.total.at(-1)).toBe("3");

    // The list catches up first while the mutation is still held for the slower count.
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(seen.view.at(-1)).toBe("1:a 2:b 100:c");
    expect(seen.total.at(-1)).toBe("3");
    // Folding every pending mutation shows the row twice for the whole wait.
    if (seen.naive) expect(seen.naive.at(-1)).toBe("1:a 2:b 100:c tmp:c");
    await h.step(read);
    expect(h.qc.isMutating()).toBe(0);
    expect(seen.view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);
    expect(seen.total).toEqual(["undefined", "2", "3"]);

    // Now the count catches up first and the list is slow.
    write = server.hold("create");
    read = server.hold("list");
    await h.step(() => h.write(create.mutationOptions(), { input: { title: "d" } }));
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(seen.total.at(-1)).toBe("4");
    expect(seen.view.at(-1)).toBe("1:a 2:b 100:c tmp:d");
    await h.step(read);
    expect(seen.total).toEqual(["undefined", "2", "3", "4"]);

    // Two more writes overlap while the count is slow again.
    read = server.hold("count");
    write = server.hold("remove");
    await h.step(() => h.write(toggle.mutationOptions(), { input: { id: 1, done: true } }));
    await h.step(() => h.write(remove.mutationOptions(), { input: { id: 2 } }));
    expect(seen.view.at(-1)).toBe("1:a+ 100:c 101:d");
    await h.step(write);
    await h.step(read);
    expect(h.qc.isMutating()).toBe(0);
    expect(seen.view).toEqual([
      "loading",
      "1:a 2:b",
      "1:a 2:b tmp:c",
      "1:a 2:b 100:c",
      "1:a 2:b 100:c tmp:d",
      "1:a 2:b 100:c 101:d",
      "1:a+ 2:b 100:c 101:d",
      "1:a+ 100:c 101:d",
    ]);
    expect(seen.total).toEqual(["undefined", "2", "3", "4", "3"]);
    expect(show(server.rows(""))).toBe("1:a+ 100:c 101:d");
  });

  it("rolls a rejected write back, keeps a committed write whose reply was lost, and applies the next attempt of a retry", async () => {
    const server = todoServer();
    const { create, rename } = server.utils().todos;
    const { view } = await h.mount(server.utils());
    let result!: Promise<unknown>;

    // Rejected by the server: no receipt, no refetch, the row goes away. Written outside an action.
    server.fail("create", "reject");
    let write = server.hold("create");
    await h.step(() => {
      result = startMutation(h.qc, create.mutationOptions(), { input: { title: "x" } });
    });
    expect(view.at(-1)).toBe("1:a 2:b tmp:x");
    server.requests.length = 0;
    await h.step(write);
    await expect(result).rejects.toMatchObject({ kind: "domain" });
    expect(server.requests).toEqual([]);
    expect(view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:x", "1:a 2:b"]);

    // Committed, but the reply is lost: the recovery read brings the row before the rejection.
    server.fail("create", "drop");
    write = server.hold("create");
    const read = server.hold("count");
    await h.step(() => {
      result = h.write(create.mutationOptions(), { input: { title: "y" } });
    });
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(view.at(-1)).toBe("1:a 2:b 100:y");
    await h.step(read);
    await expect(result).rejects.toMatchObject({ kind: "transport" });
    expect(view.slice(3)).toEqual(["1:a 2:b", "1:a 2:b tmp:y", "1:a 2:b 100:y"]);

    // A retried write is pending again after its first attempt: its next attempt is shown too.
    server.fail("rename", "reject");
    write = server.hold("rename");
    const retry = server.hold("rename");
    await h.step(() => {
      result = startMutation(
        h.qc,
        { ...rename.mutationOptions(), retry: 1, retryDelay: 0 },
        { input: { id: 1, title: "z" } },
      );
    });
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(view.at(-1)).toBe("1:z 2:b 100:y");
    await h.step(retry);
    await result;
    expect(view.slice(5)).toEqual(["1:a 2:b 100:y", "1:z 2:b 100:y"]);
  });
}
