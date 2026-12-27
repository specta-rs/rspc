// @vitest-environment happy-dom

import { createClient, httpTransport, withContext } from "@rspc/client";
import {
  dehydrate,
  hydrate,
  onlineManager,
  type QueryClient,
  QueryObserver,
} from "@tanstack/query-core";
import {
  type InfiniteData,
  QueryClientProvider,
  useInfiniteQuery,
  useMutation,
  useMutationState,
  useQueries,
  useQuery,
  useSuspenseInfiniteQuery,
  useSuspenseQuery,
} from "@tanstack/react-query";
import { act, type ReactNode, StrictMode, Suspense, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import { freshness } from "./freshness";
import { changeEv, freshOk, mockTransport, mutOk, setupFreshness } from "./freshness.test-helpers";
import { createTanstackQueryUtils, pending } from "./index";
import { applyChangeFeedEvent } from "./invalidation";
import { optimistic } from "./optimistic";
import {
  newQueryClient,
  record,
  sharedScenarios,
  show,
  startMutation,
  tick,
  type Todo,
  type TodoApi,
  type TodoPage,
  type TodoProcedures,
  todoServer,
  type ViewHarness,
  writes,
} from "./optimistic.test-helpers";
import { createRspcContext } from "./react";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function Todos({ api, into }: { api: TodoApi; into: string[] }) {
  record(into, show(useQuery(api.todos.list.queryOptions()).data));
  return null;
}
function Count({ api, into = [] }: { api: TodoApi; into?: string[] }) {
  record(into, String(useQuery(api.todos.count.queryOptions()).data));
  return null;
}

describe("optimistic writes in React", () => {
  let container: HTMLDivElement;
  let root: Root;
  let qc: QueryClient;

  // React defers all work to the end of an `act` scope, so each step is its own scope: what a
  // step leaves on screen is one frame, and server gates decide what has arrived by then.
  const run = (fn?: () => unknown, until?: Promise<unknown>) =>
    act(async () => {
      fn?.();
      await until;
      await tick();
    });
  const render = async (node: ReactNode, client = qc) => {
    await act(async () =>
      root.render(
        <StrictMode>
          <QueryClientProvider client={client}>
            <Suspense>{node}</Suspense>
          </QueryClientProvider>
        </StrictMode>,
      ),
    );
    await run();
  };
  const mutate = (options: Parameters<typeof startMutation>[1], variables?: unknown) =>
    startMutation(qc, options, variables);
  const harness: ViewHarness = {
    get qc() {
      return qc;
    },
    step: run,
    write: mutate,
    async mount(api) {
      const seen = { view: [], total: [] };
      await render(
        <>
          <Todos api={api} into={seen.view} />
          <Count api={api} into={seen.total} />
        </>,
      );
      return seen;
    },
  };

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    qc = newQueryClient();
  });
  afterEach(async () => {
    await act(async () => root.unmount());
    onlineManager.setOnline(true);
    vi.restoreAllMocks();
    qc.clear();
    container.remove();
  });

  sharedScenarios(harness);

  it("reaches every hook, over details, pages, selected shapes and options created once", async () => {
    const server = todoServer(["a", "b", "c"]);
    const api = server.utils();
    const frames: Record<string, string[]> = {};
    const see = (name: string, value: unknown) => {
      record((frames[name] ??= []), typeof value === "string" ? value : JSON.stringify(value));
    };
    const constant = api.todos.list.queryOptions();
    const pages = (data?: InfiniteData<TodoPage>) =>
      data?.pages.map((page) => show(page.items)).join(" | ") ?? "loading";
    let more!: () => void;

    function Everything() {
      const titles = (list: Todo[]) => list.map((todo) => todo.title).join("");
      see("query", show(useQuery(api.todos.list.queryOptions()).data));
      see("constant", show(useQuery(constant).data));
      see("select", useQuery(api.todos.list.queryOptions({ select: titles })).data ?? "loading");
      see("detail", useQuery(api.todos.byId.queryOptions({ input: 3 })).data?.title ?? "loading");
      see("other", useQuery(api.todos.byId.queryOptions({ input: 1 })).data?.title ?? "loading");
      const queries = useQueries({
        queries: [api.todos.list.queryOptions(), api.todos.count.queryOptions()],
        combine: ([list, count]) => `${show(list.data)} (${count.data})`,
      });
      see("queries", queries);
      const infinite = useInfiniteQuery(api.todos.page.infiniteQueryOptions());
      more = () => void infinite.fetchNextPage();
      see("infinite", pages(infinite.data));
      const flat = useInfiniteQuery(
        api.todos.page.infiniteQueryOptions({
          select: (data) => data.pages.flatMap((page) => page.items),
        }),
      );
      see("flat", show(flat.data));
      return null;
    }
    function Suspending() {
      see("suspense", show(useSuspenseQuery(api.todos.list.queryOptions()).data));
      see(
        "suspenseInfinite",
        pages(useSuspenseInfiniteQuery(api.todos.page.infiniteQueryOptions()).data),
      );
      return null;
    }
    await render(
      <>
        <Everything />
        <Suspending />
      </>,
    );
    await run(() => more());
    const last = () => Object.fromEntries(Object.entries(frames).map(([k, v]) => [k, v.at(-1)]));
    const before = last();
    expect(before.infinite).toBe("1:a 2:b | 3:c");
    for (const seen of Object.values(frames)) seen.length = 0;

    const write = server.hold("rename");
    await run(() => mutate(writes(api).rename(), { id: 3, title: "z" }));
    const after = {
      query: "1:a 2:b 3:z",
      constant: "1:a 2:b 3:z",
      select: "abz",
      detail: "z",
      queries: "1:a 2:b 3:z (3)",
      infinite: "1:a 2:b | 3:z",
      flat: "1:a 2:b 3:z",
      suspense: "1:a 2:b 3:z",
      suspenseInfinite: "1:a 2:b | 3:z",
    };
    expect(last()).toMatchObject(after);
    await run(write);
    expect(qc.isMutating()).toBe(0);
    // The server's data replaces the projection without another frame.
    for (const [name, value] of Object.entries(after)) {
      expect(
        frames[name].filter((f) => f !== before[name]),
        name,
      ).toEqual([value]);
    }
    expect(frames.other.every((frame) => frame === "a")).toBe(true);
  });

  it("keeps a write visible through an awaited onSuccess and through a refresh that brings an equal value", async () => {
    const server = todoServer();
    const api = server.utils();
    const seen = await harness.mount(api);
    const done = Promise.withResolvers<void>();
    const onSuccess = () => done.promise;
    const context: unknown[] = [];
    const { create, remove } = writes(api);

    // The application's own `onMutate` runs too, and its result reaches the other callbacks.
    const options = api.todos.create.mutationOptions({
      optimistic: ({ input }, update) => {
        update(api.todos.list, (list) => [...list, { id: -1, title: input.title, done: false }]);
      },
      onMutate: ({ title }) => ({ started: title }),
      onSuccess: (_data, _input, result) => {
        expectTypeOf(result).toEqualTypeOf<{ started: string }>();
        context.push(result);
        return done.promise;
      },
    });
    const write = server.hold("create");
    await run(() => mutate(options, { title: "c" }));
    await run(write);
    expect(qc.isMutating()).toBe(1);
    expect(context).toEqual([{ started: "c" }]);
    await run(() => done.resolve());
    expect(qc.isMutating()).toBe(0);
    expect(seen.view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);
    expect(seen.total).toEqual(["undefined", "2", "3"]);

    // One row leaves and another person adds one: the count goes from 3 to 3. The new value is
    // equal to the old one, yet it has the write in it.
    const reply = server.holdReply("remove");
    await run(() => mutate({ ...remove(), onSuccess }, { id: 1 }));
    expect(seen.total.at(-1)).toBe("2");
    server.rows("").push({ id: 50, title: "else", done: false });
    await run(reply);
    expect(qc.getQueryData(api.todos.count.queryKey())).toBe(3);
    expect(seen.total).toEqual(["undefined", "2", "3", "2", "3"]);
    await run(() => mutate(create(), { title: "d" }));
    expect(seen.total.at(-1)).toBe("4");
  });

  it("follows an invalidation of the application when the server sends no receipt", async () => {
    const server = todoServer(["a", "b"], false);
    const api = server.utils();
    const { view } = await harness.mount(api);
    let write = server.hold("create");
    const read = server.hold("list");
    // Not awaited: the mutation settles while the refetch it started is still under way.
    const onSuccess = () => void qc.invalidateQueries(api.todos.pathFilter());
    await run(() => mutate({ ...writes(api).create(), onSuccess }, { title: "c" }));
    await run(write);
    expect(qc.isMutating()).toBe(0);
    expect(view.at(-1)).toBe("1:a 2:b tmp:c");
    await run(read);
    expect(view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);

    // Nothing asks for new data, so the page goes back to what the server last said.
    write = server.hold("create");
    await run(() => mutate(writes(api).create(), { title: "d" }));
    await run(write);
    expect(view.slice(3)).toEqual(["1:a 2:b 100:c", "1:a 2:b 100:c tmp:d", "1:a 2:b 100:c"]);
    await run(() => qc.invalidateQueries(api.todos.pathFilter()));
    expect(view.at(-1)).toBe("1:a 2:b 100:c 101:d");
  });

  it("shows queued and offline writes in submission order, on top of data that arrives meanwhile", async () => {
    const server = todoServer();
    const api = server.utils();
    const { view } = await harness.mount(api);
    const { create, rename } = writes(api);

    const scoped = { ...rename(), scope: { id: "todos" } };
    const first = server.hold("rename");
    const second = server.hold("rename");
    await run(() => {
      void mutate(scoped, { id: 1, title: "x" });
      void mutate(scoped, { id: 1, title: "y" });
    });
    expect(view.at(-1)).toBe("1:y 2:b");
    await run(first);
    expect(show(server.rows(""))).toBe("1:x 2:b");
    await run(second);
    expect(view).toEqual(["loading", "1:a 2:b", "1:y 2:b"]);

    onlineManager.setOnline(false);
    await run(() => mutate(create(), { title: "o" }));
    expect(view.at(-1)).toBe("1:y 2:b tmp:o");
    // A write that was never sent is in no data, however new. Other people's changes show at once.
    await run(() => qc.setQueryData(api.todos.list.queryKey(), (l) => l?.slice(1)));
    expect(view.at(-1)).toBe("2:b tmp:o");
    const write = server.hold("create");
    await run(() => onlineManager.setOnline(true));
    await run(write);
    expect(view.slice(3)).toEqual(["1:y 2:b tmp:o", "2:b tmp:o", "1:y 2:b 100:o"]);
  });

  it("shows a write only under the identity that issued it, whichever view its rules name", async () => {
    const server = todoServer();
    const seen: Record<string, string[]> = { acme: [], globex: [], none: [] };
    const byOrg = { acme: "acme", globex: "globex", none: null };
    let setOrg!: (org: string) => void;
    function Create() {
      const [org, set] = useState("acme");
      setOrg = set;
      const scoped = server.utils(org);
      const mutation = useMutation(
        scoped.todos.create.mutationOptions({
          // A slip that must be harmless: the root view, and one of another tenant.
          optimistic: ({ input, seq }, update) => {
            const add = (list: Todo[]) => [...list, { id: -seq, title: input.title, done: false }];
            update(server.utils(null).todos.list, add);
            update(server.utils("globex").todos.count, (n) => n + 10);
          },
        }),
      );
      return <button type="button" onClick={() => mutation.mutate({ title: org })} />;
    }
    const boards = Object.entries(byOrg).map(([name, org]) => (
      <Todos key={name} api={server.utils(org)} into={seen[name]} />
    ));
    const totals: string[] = [];
    await render(
      <>
        {boards}
        <Count api={server.utils("globex")} into={totals} />
        <Create />
      </>,
    );
    const write = server.hold("create");
    await run(() => container.querySelector("button")!.click());
    expect(seen.acme.at(-1)).toBe("1:a 2:b tmp:acme");
    // The component moves on to another tenant while the write is pending. Its rules do not.
    await run(() => setOrg("globex"));
    await run(write);
    expect(seen).toEqual({
      acme: ["loading", "1:a 2:b", "1:a 2:b tmp:acme", "1:a 2:b 100:acme"],
      globex: ["loading", "1:a 2:b"],
      none: ["loading", "1:a 2:b"],
    });
    expect(totals).toEqual(["undefined", "2"]);
  });

  it("drops everything about a query that is evicted, reset or cleared", async () => {
    const server = todoServer();
    const api = server.utils();
    const { view } = await harness.mount(api);
    const reply = server.holdReply("create");
    await run(() => mutate(writes(api).create(), { title: "c" }));
    expect(view.at(-1)).toBe("1:a 2:b tmp:c");
    // What a server's `evict` does while the replacement refetch is still blocked.
    const blocked = server.hold("list");
    server.rows("").length = 0;
    await run(() => {
      const query = qc.getQueryCache().find({ queryKey: api.todos.list.queryKey() })!;
      query.setState({ ...query.state, data: undefined, status: "pending" });
      void query.fetch();
    });
    // Evicted data must disappear immediately rather than staying on screen while blocked.
    expect(view.at(-1)).toBe("loading");
    await run(blocked);
    expect(view.at(-1)).toBe("");
    await run(reply);
    expect(view.at(-1)).toBe("");

    const second = server.holdReply("create");
    await run(() => mutate(writes(api).create(), { title: "d" }));
    expect(view.at(-1)).toBe("tmp:d");
    // Signing out empties both caches, whatever is still in flight.
    await run(() => qc.clear());
    await run(second);
    await run(() => qc.fetchQuery(api.todos.list.queryOptions()));
    expect(view.filter((frame) => frame.includes("tmp:d")).length).toBe(1);
  });

  it("shows a query mounted during a write as the server returned it, without a duplicate", async () => {
    const server = todoServer();
    const api = server.utils();
    const early: string[] = [];
    const late: string[] = [];
    const fresh: string[] = [];
    let showLate!: () => void;
    function App() {
      const [mounted, setMounted] = useState(false);
      showLate = () => setMounted(true);
      return (
        <>
          <Todos api={api} into={early} />
          {mounted && <Todos api={api} into={late} />}
          {mounted && <Count api={api} into={fresh} />}
        </>
      );
    }
    await render(<App />);
    // Two equal calls, also equal by reference. Each is tracked on its own.
    const variables = { title: "twin" };
    const options = writes(api).create();
    const replies = [server.holdReply("create"), server.holdReply("create")];
    await run(() => {
      void mutate(options, variables);
      void mutate(options, variables);
    });
    expect(early.at(-1)).toBe("1:a 2:b tmp:twin tmp:twin");
    await run(() => showLate());
    await run();
    // The list was cached, so its first frame has the writes. The count was fetched after both
    // reached the server, and adding them again would show 6.
    expect(late).toEqual(["1:a 2:b tmp:twin tmp:twin"]);
    expect(fresh).toEqual(["undefined", "4"]);
    await run(replies[0]);
    await run(replies[1]);
    expect(late).toEqual(["1:a 2:b tmp:twin tmp:twin", "1:a 2:b 100:twin 101:twin"]);
    expect(fresh).toEqual(["undefined", "4"]);
  });

  it("opts out per query, and warns about a select that was replaced after queryOptions()", async () => {
    const server = todoServer();
    const api = server.utils();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const plain: string[] = [];
    const spread: string[] = [];
    function App() {
      record(plain, show(useQuery(api.todos.list.queryOptions({ optimistic: false })).data));
      const select = (list: Todo[]) => list.length;
      record(
        spread,
        String(useQuery({ ...api.todos.byId.queryOptions({ input: 1 }), select: () => 7 }).data),
      );
      useQuery({ ...api.todos.list.queryOptions({ optimistic: false }), select });
      return null;
    }
    await render(<App />);
    const write = server.hold("rename");
    await run(() => mutate(writes(api).rename(), { id: 1, title: "z" }));
    expect(plain).toEqual(["loading", "1:a 2:b"]);
    await run(write);
    expect(plain).toEqual(["loading", "1:a 2:b", "1:z 2:b"]);
    expect(warn).toHaveBeenCalledOnce();
    expect(warn.mock.calls[0][0]).toMatch(/byId.*`select` was replaced/);
  });

  it("trusts revisions and inline refreshes of a freshness engine", async () => {
    type P = {
      list: { kind: "query"; input: null; output: string[]; error: never };
      count: { kind: "query"; input: null; output: number; error: never };
      add: { kind: "mutation"; input: string; output: null; error: never };
    };
    const rows = ["a"];
    let rev = 0;
    let gates: Partial<Record<string, PromiseWithResolvers<void>>> = {};
    const hold = (name: string) => (gates[name] = Promise.withResolvers<void>()).resolve;
    const read = (name: string) => ({
      data: name === "list" ? [...rows] : rows.length,
      fresh: { scope: "s1", rev: `e1:${rev}`, tags: ["Rows"], etag: `${name}${rows.length}` },
    });
    const { transport } = mockTransport({
      queryFresh: async (path) => {
        const answer = read(path[0]);
        await gates[path[0]]?.promise;
        return answer;
      },
      mutation: async (_path, input, opts) => {
        const from = `e1:${rev}`;
        if (input !== "nothing") rows.push(input as string);
        const change = changeEv(from, `e1:${++rev}`, ["Rows"]);
        const index = opts?.refresh?.findIndex((r) => r.path[0] === "list") ?? -1;
        const slot = input === "nothing" ? { ...read("list"), unchanged: true } : read("list");
        await gates.add?.promise;
        return mutOk(change, index < 0 ? [] : [{ index, ...slot }]);
      },
    });
    const engine = optimistic();
    const {
      client,
      utils,
      qc: fresh,
    } = setupFreshness<P>(transport, {
      client: {
        features: { freshness: true },
        singleFlight: { queries: [["list"]], mutations: [["add"]] },
        freshness: {
          queries: [
            { path: ["list"], reads: ["Rows"] },
            { path: ["count"], reads: ["Rows"] },
          ],
        },
      },
      utils: { freshness: freshness({ singleFlight: true }), optimistic: engine },
    });
    const list: string[] = [];
    const count: string[] = [];
    function App() {
      record(list, useQuery(utils.list.queryOptions()).data?.join(" ") ?? "loading");
      record(count, String(useQuery(utils.count.queryOptions()).data));
      return null;
    }
    await render(<App />, fresh);
    const add = (input: string) =>
      startMutation(
        fresh,
        utils.add.mutationOptions({
          optimistic: (write, update) => {
            update(utils.list, (l) => [...l, `${write.input}?`]);
            update(utils.count, (n) => n + 1);
          },
        }),
        input,
      );

    // The reply carries the list, and only the count is still on its way.
    let reply = hold("add");
    let slow = hold("count");
    await run(() => add("b"));
    expect(list.at(-1)).toBe("a b?");
    await run(() => reply());
    expect(fresh.isMutating()).toBe(1);
    expect(list.at(-1)).toBe("a b");
    gates = {};
    await run(() => slow());
    expect(list).toEqual(["loading", "a", "a b?", "a b"]);
    expect(count).toEqual(["undefined", "1", "2"]);

    // "Unchanged" is an answer too: this write turned out to add nothing.
    slow = hold("count");
    reply = hold("add");
    await run(() => add("nothing"));
    expect(list.at(-1)).toBe("a b nothing?");
    await run(() => reply());
    expect(fresh.isMutating()).toBe(1);
    expect(list.at(-1)).toBe("a b");
    gates = {};
    await run(() => slow());

    // A read that began before the write, but is certified at or past its revision, has it.
    reply = hold("add");
    const began = Promise.withResolvers<void>();
    const other = transport.queryFresh!.bind(transport);
    transport.queryFresh = async (...args) => {
      await began.promise;
      return other(...args);
    };
    await run(() => {
      void fresh.invalidateQueries(utils.list.queryFilter());
      void add("c");
    });
    await run(() => began.resolve());
    expect(fresh.getQueryData(utils.list.queryKey())).toEqual(["a", "b", "c"]);
    expect(list.at(-1)).toBe("a b c?");
    transport.queryFresh = async (path) => freshOk(read(path[0]).data, `e1:${rev}`, ["Rows"], "x");
    await run(() => reply());
    expect(list.at(-1)).toBe("a b c");

    // An eviction from the feed clears the page at once, with a write still in flight.
    reply = hold("add");
    await run(() => add("d"));
    expect(list.at(-1)).toBe("a b c d?");
    transport.queryFresh = async () => freshOk([], "e1:9", ["Rows"], "gone");
    const { clientRuntime } = await import("@rspc/client");
    const evicted = changeEv(`e1:${rev}`, "e1:9", [], ["Rows"]);
    await run(() =>
      applyChangeFeedEvent(fresh, clientRuntime(client), ["rspc"], {
        type: "change",
        event: evicted,
      }),
    );
    expect(list.at(-1)).toBe("");
    await run(() => reply());
    expect(list.at(-1)).toBe("");
    fresh.clear();
  });

  it("keeps the identity of data and rows that a write does not change", async () => {
    const server = todoServer();
    const api = server.utils();
    const seen: (Todo[] | undefined)[] = [];
    let rerender!: () => void;
    function Raw() {
      const [, bump] = useState(0);
      rerender = () => bump((n) => n + 1);
      seen.push(useQuery(api.todos.list.queryOptions()).data);
      return null;
    }
    await render(<Raw />);
    const data = qc.getQueryData(api.todos.list.queryKey())!;
    expect(seen.at(-1)).toBe(data);
    const write = server.hold("toggle");
    await run(() => mutate(writes(api).toggle(), { id: 1, done: true }));
    const shown = seen.at(-1)!;
    expect(show(shown)).toBe("1:a+ 2:b");
    expect(shown[1]).toBe(data[1]);
    const rendered = seen.length;
    await run(() => rerender());
    expect(seen.length).toBeGreaterThan(rendered);
    expect(seen.slice(rendered).every((view) => view === shown)).toBe(true);
    await run(write);
    expect(seen.at(-1)).toEqual(qc.getQueryData(api.todos.list.queryKey()));
  });

  it("prefers `ctx.mutationId` once TanStack provides it", async () => {
    const server = todoServer();
    const api = server.utils();
    const { view } = await harness.mount(api);
    const options = writes(api).create();
    const variables = { title: "twin" };
    // What TanStack/query#12870 proposes, from an adapter that builds its own context object. The
    // calls are started in reverse, so matching equal calls in order would pick the wrong one.
    const starts: (() => void)[] = [];
    const mutationFn: typeof options.mutationFn = (input, context) => {
      const { mutationId } = qc.getMutationCache().getAll()[starts.length];
      return new Promise((resolve, reject) => {
        starts.push(() => {
          const own = { ...context!, mutationId };
          options.mutationFn(input, own).then(resolve, reject);
        });
      });
    };
    await run(() => {
      void mutate({ ...options, mutationFn }, variables);
      void mutate({ ...options, mutationFn }, variables);
    });
    expect(view.at(-1)).toBe("1:a 2:b tmp:twin tmp:twin");
    server.fail("create", "reject");
    await run(() => starts[1]());
    // Only the second call was refused. The first one was never sent and stays.
    expect(
      qc
        .getMutationCache()
        .getAll()
        .map((m) => m.state.status),
    ).toEqual(["pending", "error"]);
    expect(view.at(-1)).toBe("1:a 2:b tmp:twin");
    await run(() => starts[0]());
    expect(view.at(-1)).toBe("1:a 2:b 100:twin");
  });

  it("projects a primitive only into the QueryClient that has the write", async () => {
    const server = todoServer();
    const other = newQueryClient();
    const hydrated = newQueryClient();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const watch = async (
      options: ReturnType<TodoApi["todos"]["count"]["queryOptions"]>,
      client: QueryClient,
    ) => {
      const observer = new QueryObserver<number>(client, options as never);
      const stop = observer.subscribe(() => {});
      await tick();
      return { observer, stop };
    };
    // Distinct options per observer identify their own QueryClient even without pinning, and an
    // unregistered hydrated QueryClient never displays another client's pending write.
    const shared = server.utils();
    const mine = await watch(shared.todos.count.queryOptions(), qc);
    const theirs = await watch(shared.todos.count.queryOptions(), other);
    hydrated.setQueryData(shared.todos.count.queryKey(), 2);
    const guest = new QueryObserver<number>(
      hydrated,
      shared.todos.count.queryOptions({ staleTime: Infinity }) as never,
    );
    const stopGuest = guest.subscribe(() => {});
    const write = server.hold("create");
    void mutate(writes(shared).create(), { title: "c" });
    await tick();
    expect(mine.observer.getCurrentResult().data).toBe(3);
    expect(theirs.observer.getCurrentResult().data).toBe(2);
    expect(guest.getCurrentResult().data).toBe(2);
    write();
    await tick();
    expect(mine.observer.getCurrentResult().data).toBe(3);
    expect(guest.getCurrentResult().data).toBe(2);
    mine.stop();
    theirs.stop();
    stopGuest();
    qc.clear();
    other.clear();
    hydrated.clear();

    // Sharing one identical options instance across two live QueryClients is ambiguous and warns.
    const sharedOpts = shared.todos.count.queryOptions();
    const [ambA, ambB] = [await watch(sharedOpts, qc), await watch(sharedOpts, other)];
    const ambWrite = server.hold("create");
    void mutate(writes(shared).create(), { title: "c2" });
    await tick();
    expect(ambB.observer.getCurrentResult().data).toBe(3);
    // Calling the unbound selector directly cannot distinguish qc from other and warns.
    expect(sharedOpts.select?.(3)).toBe(3);
    expect(warn.mock.calls.join()).toMatch(/Two QueryClients hold the same value/);
    ambWrite();
    await tick();
    ambA.stop();
    ambB.stop();
    qc.clear();
    other.clear();

    // One engine per client removes the doubt.
    const [a, b] = [qc, other].map((queryClient) =>
      server.utils(null, optimistic({ queryClient })),
    );
    const [first, second] = [
      await watch(a.todos.count.queryOptions(), qc),
      await watch(b.todos.count.queryOptions(), other),
    ];
    const held = server.hold("create");
    void mutate(writes(a).create(), { title: "d" });
    await tick();
    expect(first.observer.getCurrentResult().data).toBe(5);
    expect(second.observer.getCurrentResult().data).toBe(4);
    held();
    await tick();
    first.stop();
    second.stop();
    other.clear();
  });

  it("supports per-query custom queryKeyHashFn with optimistic projection", async () => {
    const server = todoServer();
    const api = server.utils(null, optimistic({ queryClient: qc }));
    const customHash = (key: readonly unknown[]) => `custom:${JSON.stringify(key)}`;
    const seen: string[] = [];
    function CustomHashed() {
      const count = useQuery(api.todos.count.queryOptions({ queryKeyHashFn: customHash }));
      record(seen, String(count.data));
      return null;
    }
    await render(<CustomHashed />);
    const write = server.hold("create");
    await run(() => mutate(writes(api).create(), { title: "hashed" }));
    expect(seen.at(-1)).toBe("3");
    await run(write);
    expect(seen).toEqual(["undefined", "2", "3"]);
  });

  it("works through <RspcProvider>, which binds the nearest QueryClient", async () => {
    const server = todoServer();
    const { RspcProvider, useRspc } = createRspcContext<TodoProcedures>();
    const second = newQueryClient();
    const seen: Record<string, string[]> = { a: [], b: [] };
    let api!: TodoApi;
    function Board({ into, name }: { into: string[]; name: string }) {
      const view = withContext(useRspc(), { org: null }) as TodoApi;
      if (name === "a") api = view;
      record(into, String(useQuery(view.todos.count.queryOptions()).data));
      return null;
    }
    const tree = (
      <>
        {/* Inline engines are created on every render, and must not lose the writes. */}
        <RspcProvider client={server.root} optimistic={optimistic()}>
          <Board into={seen.a} name="a" />
        </RspcProvider>
        <QueryClientProvider client={second}>
          <RspcProvider client={server.root} optimistic={optimistic()}>
            <Board into={seen.b} name="b" />
          </RspcProvider>
        </QueryClientProvider>
      </>
    );
    await render(tree);
    const write = server.hold("create");
    await run(() => mutate(writes(api).create(), { title: "c" }));
    await render(tree);
    expect(seen).toEqual({ a: ["undefined", "2", "3"], b: ["undefined", "2"] });
    await run(write);
    expect(seen.a).toEqual(["undefined", "2", "3"]);
    second.clear();
  });

  it("is inert on the server and picks up hydrated data in the browser", async () => {
    const server = todoServer();
    const { environmentManager } = await import("@tanstack/query-core");
    const ssr = newQueryClient();
    environmentManager.setIsServer(() => true);
    try {
      const api = server.utils();
      const options = api.todos.list.queryOptions();
      expect(options.select).toBeUndefined();
      await ssr.fetchQuery(options);
      hydrate(qc, dehydrate(ssr));
      const caches = [ssr.getQueryCache(), ssr.getMutationCache()];
      await startMutation(ssr, writes(api).create(), { title: "c" });
      expect(caches.map((cache) => cache.hasListeners())).toEqual([false, false]);
      expect(show(ssr.getQueryData(options.queryKey))).toBe("1:a 2:b");
    } finally {
      environmentManager.setIsServer(() => false);
    }
    const api = server.utils();
    const view: string[] = [];
    await render(<Todos api={api} into={view} />);
    const write = server.hold("remove");
    await run(() => mutate(writes(api).remove(), { id: 1 }));
    await run(write);
    expect(view).toEqual(["1:a 2:b", "2:b", "2:b 100:c"]);
  });

  it("explains a missing engine, and leaves `pending()` for the process itself", async () => {
    const server = todoServer();
    const plain = createTanstackQueryUtils(withContext(server.root, { org: null }));
    expect(() => plain.todos.clear.mutationOptions({ optimistic: () => {} })).toThrow(
      /requires `optimistic: optimistic\(\)`/,
    );
    const api = server.utils();
    const saving: string[] = [];
    function Saving() {
      const writing = useMutationState(pending({ create: api.todos.create }));
      const list = useQuery(api.todos.list.queryOptions()).data ?? [];
      // `seq` is the same number in both, so a row knows its own write.
      const rows = list.filter((todo) => writing.some(({ seq }) => seq === -todo.id));
      record(saving, `${writing.length} ${show(rows)}`);
      return null;
    }
    await render(<Saving />);
    const write = server.hold("create");
    await run(() => mutate(writes(api).create(), { title: "c" }));
    expect(saving.at(-1)).toBe("1 tmp:c");
    await run(write);
    expect(saving.at(-1)).toBe("0 ");
  });
});

// Compile-time checks: everything is inferred from the procedures.
function optimisticTypeChecks(api: TodoApi) {
  type Pair = {
    pair: { kind: "query"; input: null; output: [string, number]; error: never };
    bump: { kind: "mutation"; input: null; output: null; error: never };
  };
  const pairs = createTanstackQueryUtils(
    createClient<Pair>({ transport: httpTransport({ url: "/" }) }),
  );
  // TypeScript widens a returned tuple literal unless the reducer says what it returns.
  pairs.bump.mutationOptions({
    optimistic: (_, update) => update(pairs.pair, ([name, n]): [string, number] => [name, n + 1]),
  });
  api.todos.rename.mutationOptions({
    optimistic: ({ input, seq }, update) => {
      expectTypeOf(input).toEqualTypeOf<{ id: number; title: string }>();
      expectTypeOf(seq).toEqualTypeOf<number>();
      update(api.todos.byId, (todo, id) => {
        expectTypeOf(todo).toEqualTypeOf<Todo | null>();
        expectTypeOf(id).toEqualTypeOf<number>();
        return null;
      });
      update.infinite(api.todos.page, (data, { cursor }) => {
        expectTypeOf(data).toEqualTypeOf<InfiniteData<TodoPage, number | null>>();
        expectTypeOf(cursor).toEqualTypeOf<number | null>();
        return data;
      });
      // @ts-expect-error a reducer returns the query's own type
      update(api.todos.count, () => "2");
      // @ts-expect-error a mutation has no data to change
      update(api.todos.create, () => null);
      // @ts-expect-error it is write-only: reading would miss later changes of what was read
      update.get(api.todos.list);
    },
  });
  // A procedure without input takes void.
  api.todos.clear.mutationOptions({
    optimistic: ({ input }) => expectTypeOf(input).toEqualTypeOf<void>(),
  });
  // The option does not change what the hook returns.
  expectTypeOf(useQuery(api.todos.list.queryOptions({ optimistic: false })).data).toEqualTypeOf<
    Todo[] | undefined
  >();
  const root = createTanstackQueryUtils(
    createClient<TodoProcedures>({
      transport: httpTransport({ url: "/" }),
      context: { keys: {}, procedures: [] },
    }),
  );
  // Naming a query needs no context, because the write brings its own.
  api.todos.clear.mutationOptions({
    optimistic: (_, update) => update(root.todos.list, () => []),
  });
}

it("infers rules without annotations", () => {
  expect(optimisticTypeChecks).toBeTypeOf("function");
});
