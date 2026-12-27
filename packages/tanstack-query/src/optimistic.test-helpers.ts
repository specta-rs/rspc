import {
  createClient,
  type CursorDescriptor,
  type FetchLike,
  httpTransport,
  withContext,
} from "@rspc/client";
import { MutationObserver, type MutationObserverOptions, QueryClient } from "@tanstack/query-core";
import { expect, it } from "vitest";

import { createTanstackQueryUtils } from "./index";
import { optimistic } from "./optimistic";

export type Todo = { id: number; title: string; done: boolean };
export type TodoPage = { items: Todo[]; next: number | null };
type AppError = { code: "Rejected" };
type Org = { org?: "public" };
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

const edit = (list: Todo[], change: Partial<Todo> & { id: number }) =>
  list.map((todo) => (todo.id === change.id ? { ...todo, ...change } : todo));

/**
 * The mutations of the todo router and what they change on screen, the way an application shares them:
 * plain functions of the utils, whatever view those are. None of the reducers is safe to apply twice.
 */
export const writes = ({ todos }: TodoApi) => ({
  create: () =>
    todos.create.mutationOptions({
      optimistic: ({ input, seq }, update) => {
        const row = { id: -seq, title: input.title, done: false };
        update(todos.list, (list) => [...list, row]);
        update(todos.count, (n) => n + 1);
      },
    }),
  toggle: () =>
    todos.toggle.mutationOptions({
      optimistic: ({ input }, update) => update(todos.list, (list) => edit(list, input)),
    }),
  rename: () =>
    todos.rename.mutationOptions({
      optimistic: ({ input }, update) => {
        update(todos.list, (list) => edit(list, input));
        update(todos.byId, (todo, id) => (todo && id === input.id ? { ...todo, ...input } : todo));
        update.infinite(todos.page, (data) => ({
          ...data,
          pages: data.pages.map((page) => ({ ...page, items: edit(page.items, input) })),
        }));
      },
    }),
  remove: () =>
    todos.remove.mutationOptions({
      optimistic: ({ input }, update) => {
        update(todos.list, (list) => list.filter((todo) => todo.id !== input.id));
        update(todos.count, (n) => n - 1);
      },
    }),
});

/**
 * An in-memory todo backend behind the real HTTP transport. Each organization has its own rows,
 * every write returns a `change` receipt unless `receipts` is off, and any request can be held
 * in flight.
 */
export function todoServer(seed: readonly string[] = ["a", "b"], receipts = true) {
  const orgs = new Map<string, Todo[]>();
  const held = new Map<string, PromiseWithResolvers<void>[]>();
  const heldReplies = new Map<string, PromiseWithResolvers<void>[]>();
  const failing = new Map<string, "reject" | "refuse" | "drop">();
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
    const name = new URL(url, "http://test").pathname.split(".").at(-1)!;
    requests.push(name);
    await held.get(name)?.shift()?.promise;
    const reply = await answer(url, init);
    await heldReplies.get(name)?.shift()?.promise;
    return reply;
  };
  const answer: FetchLike = async (url, init) => {
    const target = new URL(url, "http://test");
    const name = target.pathname.split(".").at(-1)!;
    const org = init?.headers?.get("x-org") ?? "";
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
    if (failure === "refuse") {
      return json({ type: "failure", code: "Unavailable", message: "try again" }, 503);
    }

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
    context: {
      keys: { org: { secret: false, http: "x-org" } },
      procedures: PATHS.map((name) => [["todos", name], { org: false }]),
    },
    cursors: [[["todos", "page"], PAGE_CURSOR]],
    transport: httpTransport({ url: "http://test/rpc", fetch }),
  });

  return {
    /** Query utils bound to one organization, or to none. A new view on every call. */
    utils: (org: string | null = null, engine = optimistic()) =>
      createTanstackQueryUtils(withContext(root, { org }), { optimistic: engine }),
    root,
    requests,
    rows,
    /** Hold the next request to a procedure in flight until the returned function is called. */
    hold(name: string) {
      const gate = Promise.withResolvers<void>();
      held.set(name, [...(held.get(name) ?? []), gate]);
      return () => gate.resolve();
    },
    /** Let the server answer the next request now, and hold its answer back. */
    holdReply(name: string) {
      const gate = Promise.withResolvers<void>();
      heldReplies.set(name, [...(heldReplies.get(name) ?? []), gate]);
      return () => gate.resolve();
    },
    /** Make the next call of a mutation fail: domain reject, definite admission refusal, or lost reply. */
    fail(name: string, how: "reject" | "refuse" | "drop") {
      failing.set(name, how);
    },
  };
}

/** What a framework's tests supply so that one scenario runs against all of them. */
export interface ViewHarness {
  readonly qc: QueryClient;
  /** Show the list and the count of `api`, and record the frames of each. */
  mount(api: TodoApi): Promise<{ view: string[]; total: string[] }>;
  /** Run `fn`, optionally wait for `until` to settle, then wait for the frame it leaves on screen. */
  step(fn?: () => unknown, until?: Promise<unknown>): Promise<void>;
  /** Start a write the way the framework's own `useMutation` does. */
  write(options: AnyMutationOptions, variables?: unknown): Promise<unknown>;
}

/** Registers the scenarios that every framework must pass. */
export function sharedScenarios(h: ViewHarness) {
  const cached = (key: readonly unknown[]) => h.qc.getQueryData(key);

  it("shows each write at once and hands it over query by query, without a duplicate or a flash", async () => {
    const server = todoServer();
    const api = server.utils();
    const { create, toggle, remove } = writes(api);
    const seen = await h.mount(api);
    expect(seen.view).toEqual(["loading", "1:a 2:b"]);

    let write = server.hold("create");
    let read = server.hold("count");
    await h.step(() => h.write(create(), { title: "c" }));
    expect(seen.view.at(-1)).toBe("1:a 2:b tmp:c");
    expect(seen.total.at(-1)).toBe("3");
    // The cache has server data only.
    expect(show(cached(api.todos.list.queryKey()) as Todo[])).toBe("1:a 2:b");
    expect(cached(api.todos.count.queryKey())).toBe(2);

    // The list catches up first while the mutation still waits for the slower count.
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(seen.view.at(-1)).toBe("1:a 2:b 100:c");
    expect(seen.total.at(-1)).toBe("3");
    await h.step(read);
    expect(h.qc.isMutating()).toBe(0);
    expect(seen.view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);
    expect(seen.total).toEqual(["undefined", "2", "3"]);

    // Now the count catches up first and the list is slow.
    write = server.hold("create");
    read = server.hold("list");
    await h.step(() => h.write(create(), { title: "d" }));
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(seen.total.at(-1)).toBe("4");
    expect(seen.view.at(-1)).toBe("1:a 2:b 100:c tmp:d");
    await h.step(read);
    expect(seen.total).toEqual(["undefined", "2", "3", "4"]);

    // Two more writes overlap while the count is slow again.
    read = server.hold("count");
    write = server.hold("remove");
    await h.step(() => h.write(toggle(), { id: 1, done: true }));
    await h.step(() => h.write(remove(), { id: 2 }));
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

  it("rolls a rejected write back, keeps a committed write whose reply was lost, and shows a retry throughout", async () => {
    const server = todoServer();
    const api = server.utils();
    const { create, rename } = writes(api);
    const { view, total } = await h.mount(api);
    let result!: Promise<unknown>;

    // Rejected by the server: no receipt, no refetch, the row goes away. Written outside an action.
    server.fail("create", "reject");
    let write = server.hold("create");
    await h.step(() => {
      result = startMutation(h.qc, create(), { title: "x" });
    });
    expect(view.at(-1)).toBe("1:a 2:b tmp:x");
    server.requests.length = 0;
    await h.step(
      write,
      result.catch(() => {}),
    );
    await expect(result).rejects.toMatchObject({ kind: "domain" });
    expect(server.requests).toEqual([]);
    expect(view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:x", "1:a 2:b"]);
    expect(total).toEqual(["undefined", "2", "3", "2"]);

    // Committed, but the reply is lost: the recovery read brings the row before the rejection.
    server.fail("create", "drop");
    write = server.hold("create");
    const read = server.hold("count");
    await h.step(() => {
      result = h.write(create(), { title: "y" });
    });
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(view.at(-1)).toBe("1:a 2:b 100:y");
    expect(total.at(-1)).toBe("3");
    await h.step(
      read,
      result.catch(() => {}),
    );
    await expect(result).rejects.toMatchObject({ kind: "transport" });
    expect(view.slice(3)).toEqual(["1:a 2:b", "1:a 2:b tmp:y", "1:a 2:b 100:y"]);
    expect(total.slice(3)).toEqual(["2", "3"]);

    // Refused once, then retried: the write is still under way, so it stays on screen.
    server.fail("rename", "reject");
    write = server.hold("rename");
    const retry = server.hold("rename");
    await h.step(() => {
      const options = { ...rename(), retry: 1, retryDelay: 0 };
      result = startMutation(h.qc, options, { id: 1, title: "z" });
    });
    await h.step(write);
    expect(h.qc.isMutating()).toBe(1);
    expect(view.at(-1)).toBe("1:z 2:b 100:y");
    await h.step(retry, result);
    await result;
    expect(view.slice(5)).toEqual(["1:a 2:b 100:y", "1:z 2:b 100:y"]);

    // Definite admission rejection (write: "rejected") resets sent-ness during retry backoff so a
    // read arriving before the retry adopts the newer server state and keeps the pending write on top.
    server.fail("create", "refuse");
    write = server.hold("create");
    const retryAttempt = server.hold("create");
    await h.step(() => {
      const options = { ...create(), retry: 1, retryDelay: 40 };
      result = startMutation(h.qc, options, { title: "w" });
    });
    await h.step(write);
    // Another client's change arrives during the retry backoff window.
    server.rows("").push({ id: 55, title: "peer", done: false });
    await h.step(() => void h.qc.invalidateQueries(api.todos.list.queryFilter()));
    expect(view.at(-1)).toBe("1:z 2:b 100:y 55:peer tmp:w");
    await h.step(retryAttempt, result);
    await result;
    expect(view.at(-1)).toBe("1:z 2:b 100:y 55:peer 101:w");
  });

  it("shows overlapping writes once each, whatever their reads already contain", async () => {
    const server = todoServer();
    const api = server.utils();
    const { create, remove } = writes(api);
    const { view, total } = await h.mount(api);
    const first = server.holdReply("create");
    const second = server.holdReply("create");
    await h.step(() => h.write(create(), { title: "c" }));
    await h.step(() => h.write(create(), { title: "d" }));
    expect(show(server.rows(""))).toBe("1:a 2:b 100:c 101:d");
    // The reads of the first write contain both, and nothing on the client can know that yet.
    await h.step(first);
    expect(h.qc.isMutating()).toBe(1);
    expect(show(cached(api.todos.list.queryKey()) as Todo[])).toBe("1:a 2:b 100:c 101:d");
    // A third one joins while that data is held back.
    const third = server.holdReply("remove");
    await h.step(() => h.write(remove(), { id: 1 }));
    await h.step(second);
    await h.step(third);
    expect(h.qc.isMutating()).toBe(0);
    expect(view).toEqual([
      "loading",
      "1:a 2:b",
      "1:a 2:b tmp:c",
      "1:a 2:b tmp:c tmp:d",
      "2:b tmp:c tmp:d",
      "2:b 100:c 101:d",
    ]);
    expect(total).toEqual(["undefined", "2", "3", "4", "3"]);
  });

  it("rolls one overlapping write back without disturbing the other", async () => {
    const server = todoServer();
    const api = server.utils();
    const { create, rename } = writes(api);
    const { view, total } = await h.mount(api);
    let rejected!: Promise<unknown>;
    server.fail("rename", "reject");
    const refusal = server.hold("rename");
    const reply = server.holdReply("create");
    await h.step(() => {
      rejected = startMutation(h.qc, rename(), { id: 1, title: "z" });
    });
    await h.step(() => h.write(create(), { title: "c" }));
    expect(view.at(-1)).toBe("1:z 2:b tmp:c");
    // The create is confirmed. Its read may or may not have the rename, so it waits.
    await h.step(reply);
    expect(view.at(-1)).toBe("1:z 2:b tmp:c");
    await h.step(
      refusal,
      rejected.catch(() => {}),
    );
    await expect(rejected).rejects.toMatchObject({ kind: "domain" });
    expect(view.slice(1)).toEqual(["1:a 2:b", "1:z 2:b", "1:z 2:b tmp:c", "1:a 2:b 100:c"]);
    expect(total).toEqual(["undefined", "2", "3"]);
  });

  it("keeps a write visible through a refetch that began before it", async () => {
    const server = todoServer();
    const api = server.utils();
    const { create } = writes(api);
    const { view, total } = await h.mount(api);
    // Polling, focus or another component started a read. The server answers it after the write.
    const read = server.hold("list");
    const write = server.holdReply("create");
    await h.step(() => void h.qc.invalidateQueries(api.todos.list.queryFilter()));
    await h.step(() => h.write(create(), { title: "c" }));
    expect(view.at(-1)).toBe("1:a 2:b tmp:c");
    await h.step(read);
    expect(show(cached(api.todos.list.queryKey()) as Todo[])).toBe("1:a 2:b 100:c");
    await h.step(write);
    expect(view.slice(1)).toEqual(["1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);
    expect(total).toEqual(["undefined", "2", "3"]);
  });
}
