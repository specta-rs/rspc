// @vitest-environment happy-dom

import { onlineManager, type QueryClient } from "@tanstack/query-core";
import {
  type InfiniteData,
  QueryClientProvider,
  useInfiniteQuery,
  useMutationState,
  useQuery,
  useSuspenseQuery,
} from "@tanstack/react-query";
import { act, type ReactNode, StrictMode, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it } from "vitest";

import { freshness } from "./freshness";
import { changeEv, freshOk, mockTransport, mutOk, setupFreshness } from "./freshness.test-helpers";
import { pending, type PendingIntent } from "./index";
import { type PendingEntry, projectPending } from "./pending-view";
import {
  countRules,
  newQueryClient,
  record,
  sharedScenarios,
  show,
  startMutation,
  tick,
  type Todo,
  type TodoApi,
  type TodoPage,
  todoRules,
  todoServer,
  type ViewHarness,
} from "./pending-view.test-helpers";
import { usePendingView } from "./react";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const useTodoView = (api: TodoApi, data: Todo[] | undefined) =>
  usePendingView(data, todoRules(api));

/** The todo list of `api` through a pending view. Each render records what it shows. */
function Todos({ api, into }: { api: TodoApi; into: string[] }) {
  const list = useQuery(api.todos.list.queryOptions());
  record(into, show(useTodoView(api, list.data)));
  return null;
}

/** The count: a second query that catches up at its own moment, through its own view. */
function Count({ api, into = [] }: { api: TodoApi; into?: string[] }) {
  const count = useQuery(api.todos.count.queryOptions());
  record(into, String(usePendingView(count.data, countRules(api))));
  return null;
}

/** The same fold over every pending mutation, as documented before this helper existed. */
function Naive({ api, into }: { api: TodoApi; into: string[] }) {
  const list = useQuery(api.todos.list.queryOptions());
  const intents = useMutationState(pending({ create: api.todos.create }));
  const drafts = intents.map(({ input, seq }) => ({ id: -seq, title: input.title, done: false }));
  record(into, show(list.data && [...list.data, ...drafts]));
  return null;
}

describe("@rspc/tanstack-query/react usePendingView", () => {
  let container: HTMLDivElement;
  let root: Root;
  let qc: QueryClient;

  // React defers all work to the end of an `act` scope, so each step is its own scope: what a
  // step leaves on screen is one frame, and server gates decide what has arrived by then.
  const run = (fn?: () => unknown) =>
    act(async () => {
      fn?.();
      await tick();
    });
  const render = async (node: ReactNode, client = qc) => {
    await act(async () =>
      root.render(
        <StrictMode>
          <QueryClientProvider client={client}>{node}</QueryClientProvider>
        </StrictMode>,
      ),
    );
    await run();
  };
  /** Start a mutation from outside React. */
  const mutate = (options: Parameters<typeof startMutation>[1], variables?: unknown) =>
    startMutation(qc, options, variables);
  const harness: ViewHarness = {
    get qc() {
      return qc;
    },
    step: run,
    write: mutate,
    async mount(api) {
      const seen = { view: [], total: [], naive: [] };
      await render(
        <>
          <Todos api={api} into={seen.view} />
          <Count api={api} into={seen.total} />
          <Naive api={api} into={seen.naive} />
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
    qc.clear();
    container.remove();
  });

  sharedScenarios(harness);

  it("keeps a write visible through an awaited onSuccess and through a single-flight update that lands before a slower read", async () => {
    // 1. Plain tier: `onSuccess` keeps the mutation pending long after the list has caught up.
    const server = todoServer();
    const api = server.utils();
    const view: string[] = [];
    const done = Promise.withResolvers<void>();
    const onSuccess = () => done.promise;

    await render(<Todos api={api} into={view} />);
    const write = server.hold("create");
    await run(() =>
      mutate({ ...api.todos.create.mutationOptions(), onSuccess }, { input: { title: "c" } }),
    );
    await run(write);
    expect(qc.isMutating()).toBe(1);
    await run(() => done.resolve());
    expect(qc.isMutating()).toBe(0);
    expect(view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);

    // 2. Freshness tier: the list is updated inline by the mutation response, the count refetches.
    type P = {
      list: { kind: "query"; input: null; output: string[]; error: never };
      count: { kind: "query"; input: null; output: number; error: never };
      add: { kind: "mutation"; input: string; output: null; error: never };
    };
    const rows = ["a"];
    const slow: { count?: PromiseWithResolvers<void>; write?: PromiseWithResolvers<void> } = {};
    let rev = 0;
    const { transport } = mockTransport({
      queryFresh: async (path) => {
        if (path[0] === "count") {
          await slow.count?.promise;
          return freshOk(rows.length, `e1:${rev}`, ["Rows"], `c${rev}`);
        }
        return freshOk([...rows], `e1:${rev}`, ["Rows"], `l${rev}`);
      },
      mutation: async (_path, input, opts) => {
        await slow.write?.promise;
        rows.push(input as string);
        const from = `e1:${rev}`;
        rev++;
        const index = opts?.refresh?.findIndex((r) => r.path[0] === "list") ?? -1;
        return mutOk(
          changeEv(from, `e1:${rev}`, ["Rows"]),
          index < 0
            ? []
            : [
                {
                  index,
                  data: [...rows],
                  fresh: { scope: "s1", rev: `e1:${rev}`, tags: ["Rows"], etag: `l${rev}` },
                },
              ],
        );
      },
    });
    const fresh = setupFreshness<P>(transport, {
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
      utils: { freshness: freshness({ singleFlight: true }) },
    });
    const inline: string[] = [];

    function Rows() {
      const list = useQuery(fresh.utils.list.queryOptions());
      useQuery(fresh.utils.count.queryOptions());
      const shown = usePendingView(list.data, [
        [fresh.utils.add, (shownRows, { input }) => [...shownRows, `${input}?`]],
      ]);
      record(inline, shown?.join(" ") ?? "loading");
      return null;
    }
    await render(<Rows />, fresh.qc);
    const slowWrite = (slow.write = Promise.withResolvers<void>());
    const slowCount = (slow.count = Promise.withResolvers<void>());
    await run(() => startMutation(fresh.qc, fresh.utils.add.mutationOptions(), { input: "b" }));
    expect(inline.at(-1)).toBe("a b?");
    // One response carries both the write and the list; only the count is still on its way.
    await run(() => slowWrite.resolve());
    expect(fresh.qc.isMutating()).toBe(1);
    expect(inline.at(-1)).toBe("a b");
    await run(() => slowCount.resolve());
    expect(fresh.qc.isMutating()).toBe(0);
    expect(inline).toEqual(["loading", "a", "a b?", "a b"]);
    fresh.qc.clear();
  });

  it("hands off through an awaited invalidation when the server sends no receipt, and only then", async () => {
    const server = todoServer(["a", "b"], false);
    const api = server.utils();
    const view: string[] = [];
    await render(<Todos api={api} into={view} />);

    // `onSuccess` returns the invalidation, so the mutation is pending until the list has the row.
    let write = server.hold("create");
    const read = server.hold("list");
    const done = Promise.withResolvers<void>();
    const onSuccess = async () => {
      await qc.invalidateQueries({ queryKey: api.todos.pathKey() });
      await done.promise;
    };
    await run(() =>
      mutate({ ...api.todos.create.mutationOptions(), onSuccess }, { input: { title: "c" } }),
    );
    await run(write);
    expect(view.at(-1)).toBe("1:a 2:b tmp:c");
    await run(read);
    expect(qc.isMutating()).toBe(1);
    expect(view.at(-1)).toBe("1:a 2:b 100:c");
    await run(() => done.resolve());
    expect(view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);

    // Nothing brings the list up to date: the row goes with its mutation until the next refetch.
    write = server.hold("create");
    await run(() => mutate(api.todos.create.mutationOptions(), { input: { title: "d" } }));
    await run(write);
    expect(view.slice(3)).toEqual(["1:a 2:b 100:c", "1:a 2:b 100:c tmp:d", "1:a 2:b 100:c"]);
    await run(() => qc.invalidateQueries({ queryKey: api.todos.pathKey() }));
    expect(view.at(-1)).toBe("1:a 2:b 100:c 101:d");
  });

  it("applies queued and offline writes in submission order and moves on as each one lands", async () => {
    const server = todoServer();
    const api = server.utils();
    const view: string[] = [];
    const intents: PendingIntent<typeof api.todos.rename>[] = [];

    function Queue() {
      const list = useQuery(api.todos.list.queryOptions());
      const todos = usePendingView(list.data, [
        [
          api.todos.rename,
          (rows, intent) => {
            intents.push(intent);
            return rows.map((t) =>
              t.id === intent.input.id ? { ...t, title: intent.input.title } : t,
            );
          },
        ],
        [
          api.todos.create,
          (rows, { input, paused }) => [
            ...rows,
            { id: -1, title: paused ? `${input.title}(queued)` : input.title, done: false },
          ],
        ],
      ]);
      record(view, show(todos));
      return null;
    }
    await render(<Queue />);

    // Two renames of one row in one `scope`: the second waits for the first.
    const scoped = { ...api.todos.rename.mutationOptions(), scope: { id: "todos" } };
    const first = server.hold("rename");
    const second = server.hold("rename");
    const before = Date.now();
    await run(() => {
      void mutate(scoped, { input: { id: 1, title: "x" } });
      void mutate(scoped, { input: { id: 1, title: "y" } });
    });
    expect(view.at(-1)).toBe("1:y 2:b");
    const [running, queued] = intents.slice(-2);
    expect([running.input.title, running.paused]).toEqual(["x", false]);
    expect([queued.input.title, queued.paused]).toEqual(["y", true]);
    expect(running.seq).toBeLessThan(queued.seq);
    expect(running.submittedAt).toBeGreaterThanOrEqual(before);
    expect(queued.submittedAt).toBeGreaterThanOrEqual(running.submittedAt);

    // The first lands as "x" on the server; the second is still shown on top of it.
    await run(first);
    expect(show(server.rows(""))).toBe("1:x 2:b");
    expect(qc.isMutating()).toBe(1);
    await run(second);
    expect(qc.isMutating()).toBe(0);
    expect(view).toEqual(["loading", "1:a 2:b", "1:y 2:b"]);

    // Offline: the write is queued, shown as such, and sent on reconnect.
    onlineManager.setOnline(false);
    await run(() => mutate(api.todos.create.mutationOptions(), { input: { title: "o" } }));
    expect(view.at(-1)).toBe("1:y 2:b tmp:o(queued)");
    const write = server.hold("create");
    await run(() => onlineManager.setOnline(true));
    expect(view.at(-1)).toBe("1:y 2:b tmp:o");
    await run(write);
    expect(view.slice(2)).toEqual([
      "1:y 2:b",
      "1:y 2:b tmp:o(queued)",
      "1:y 2:b tmp:o",
      "1:y 2:b 100:o",
    ]);
  });

  it("shows only the writes of its own client view, across recreated views and identity switches", async () => {
    const server = todoServer();
    const loaded = ["loading", "1:a 2:b"];
    const acme: string[] = [];
    const globex: string[] = [];
    const switching: string[] = [];
    let setOrg!: (org: string) => void;

    // A new view object on every render: writes are matched by identity, not by object.
    const Board = ({ org, into }: { org: string; into: string[] }) => (
      <Todos api={server.utils(org)} into={into} />
    );
    function Switching() {
      const [org, set] = useState("globex");
      setOrg = set;
      return <Board org={org} into={switching} />;
    }
    await render(
      <>
        <Board org="acme" into={acme} />
        <Board org="globex" into={globex} />
        <Switching />
      </>,
    );
    expect([acme, globex, switching]).toEqual([loaded, loaded, loaded]);

    const write = server.hold("create");
    const { create, rename } = server.utils("acme").todos;
    await run(() => {
      void mutate(create.mutationOptions(), { input: { title: "acme-only" } });
      // A per-call identity override is not part of the key, so no view claims it.
      void mutate(rename.mutationOptions(), {
        input: { id: 1, title: "override" },
        context: { org: null },
      });
    });
    expect(acme.at(-1)).toBe("1:a 2:b tmp:acme-only");
    expect(globex).toEqual(loaded);

    await run(() => setOrg("acme"));
    expect(switching.at(-1)).toBe("1:a 2:b tmp:acme-only");
    await run(() => setOrg("globex"));
    expect(switching.at(-1)).toBe("1:a 2:b");
    await run(() => setOrg("acme"));

    await run(write);
    expect(acme).toEqual([...loaded, "1:a 2:b tmp:acme-only", "1:a 2:b 100:acme-only"]);
    expect(switching.at(-1)).toBe("1:a 2:b 100:acme-only");
    expect(globex).toEqual(loaded);
    expect(show(server.rows("globex"))).toBe("1:a 2:b");
  });

  it("stays undefined while loading, accepts a fallback, and compares rebuilt data by structure", async () => {
    const server = todoServer();
    const api = server.utils();
    const strict: string[] = [];
    const eager: string[] = [];
    let rerender!: () => void;

    function Both() {
      const [, bump] = useState(0);
      rerender = () => bump((n) => n + 1);
      const list = useQuery(api.todos.list.queryOptions());
      record(strict, show(useTodoView(api, list.data)));
      // A fallback and a filter build a new array on every render.
      const open = (list.data ?? []).filter((t) => !t.done);
      record(eager, show(useTodoView(api, open)));
      return null;
    }
    const firstRead = server.hold("list");
    const write = server.hold("create");
    await render(<Both />);
    await run(() => mutate(api.todos.create.mutationOptions(), { input: { title: "n" } }));
    expect(strict).toEqual(["loading"]);
    expect(eager).toEqual(["", "tmp:n"]);

    await run(firstRead);
    expect(strict.at(-1)).toBe("1:a 2:b tmp:n");
    expect(eager.at(-1)).toBe("1:a 2:b tmp:n");

    // The write is over and its read is slow. Unrelated renders must not end the projection.
    const read = server.hold("list");
    await run(write);
    await run(() => rerender());
    await run(() => rerender());
    expect(qc.isMutating()).toBe(1);
    expect(eager.at(-1)).toBe("1:a 2:b tmp:n");
    await run(read);
    expect(strict).toEqual(["loading", "1:a 2:b tmp:n", "1:a 2:b 100:n"]);
    expect(eager).toEqual(["", "tmp:n", "1:a 2:b tmp:n", "1:a 2:b 100:n"]);
  });

  it("projects onto a detail, an infinite list, a selected shape and a suspense query", async () => {
    const server = todoServer(["a", "b", "c"]);
    const api = server.utils();
    const detail: string[] = [];
    const pages: string[] = [];
    const flat: string[] = [];
    const suspended: string[] = [];
    let more!: () => void;

    function Detail() {
      const todo = useQuery(api.todos.byId.queryOptions({ input: 3 }));
      const shown = usePendingView(todo.data, [
        [
          api.todos.rename,
          (one, { input }) => (one?.id === input.id ? { ...one, title: input.title } : one),
        ],
        [api.todos.remove, (one, { input }) => (one?.id === input.id ? null : one)],
      ]);
      record(detail, shown === undefined ? "loading" : shown === null ? "gone" : show([shown]));
      return null;
    }
    function Pages() {
      const list = useInfiniteQuery(api.todos.page.infiniteQueryOptions());
      more = () => void list.fetchNextPage();
      const shown = usePendingView(list.data, [
        [
          api.todos.rename,
          (data, { input }) => ({
            ...data,
            pages: data.pages.map((page) => ({
              ...page,
              items: page.items.map((t) => (t.id === input.id ? { ...t, title: input.title } : t)),
            })),
          }),
        ],
      ]);
      record(pages, shown?.pages.map((page) => show(page.items)).join(" | ") ?? "loading");
      return null;
    }
    function Flat() {
      const list = useInfiniteQuery({
        ...api.todos.page.infiniteQueryOptions(),
        select: (data) => data.pages.flatMap((page) => page.items),
      });
      record(flat, show(useTodoView(api, list.data)));
      return null;
    }
    function Suspended() {
      const list = useSuspenseQuery(api.todos.list.queryOptions());
      record(suspended, show(useTodoView(api, list.data)));
      return null;
    }
    await render(
      <>
        <Detail />
        <Pages />
        <Flat />
        <Suspended />
      </>,
    );
    await run(() => more());
    expect(pages.at(-1)).toBe("1:a 2:b | 3:c");

    const write = server.hold("rename");
    await run(() => mutate(api.todos.rename.mutationOptions(), { input: { id: 3, title: "z" } }));
    expect([detail, pages, flat, suspended].map((seen) => seen.at(-1))).toEqual([
      "3:z",
      "1:a 2:b | 3:z",
      "1:a 2:b 3:z",
      "1:a 2:b 3:z",
    ]);
    await run(write);
    await run(() => mutate(api.todos.remove.mutationOptions(), { input: { id: 3 } }));
    expect(detail).toEqual(["loading", "3:c", "3:z", "gone"]);
    expect(pages).toEqual(["loading", "1:a 2:b", "1:a 2:b | 3:c", "1:a 2:b | 3:z", "1:a 2:b"]);
    expect(flat).toEqual(["loading", "1:a 2:b", "1:a 2:b 3:c", "1:a 2:b 3:z", "1:a 2:b"]);
    expect(suspended).toEqual(["1:a 2:b 3:c", "1:a 2:b 3:z", "1:a 2:b"]);
  });

  it("shows data as is in a view mounted while a write is settling, and tells identical calls apart", async () => {
    const server = todoServer();
    const api = server.utils();
    const early: string[] = [];
    const late: string[] = [];
    let showLate!: () => void;

    function App() {
      const [mounted, setMounted] = useState(false);
      showLate = () => setMounted(true);
      return (
        <>
          <Count api={api} />
          <Todos api={api} into={early} />
          {mounted && <Todos api={api} into={late} />}
        </>
      );
    }
    await render(<App />);

    // Two calls share one variables object. Each is handed off when its own read lands.
    const variables = { input: { title: "twin" } };
    const firstWrite = server.hold("create");
    const secondWrite = server.hold("create");
    await run(() => {
      void mutate(api.todos.create.mutationOptions(), variables);
      void mutate(api.todos.create.mutationOptions(), variables);
    });
    expect(early.at(-1)).toBe("1:a 2:b tmp:twin tmp:twin");
    const read = server.hold("count");
    await run(firstWrite);
    expect(early.at(-1)).toBe("1:a 2:b 100:twin tmp:twin");

    // The first write is over and the list has it. A view mounted now has nothing to preserve.
    await run(() => showLate());
    expect(qc.isMutating()).toBe(2);
    expect(late).toEqual(["1:a 2:b 100:twin tmp:twin"]);

    await run(secondWrite);
    await run(read);
    expect(qc.isMutating()).toBe(0);
    expect(early).toEqual([
      "loading",
      "1:a 2:b",
      "1:a 2:b tmp:twin tmp:twin",
      "1:a 2:b 100:twin tmp:twin",
      "1:a 2:b 100:twin 101:twin",
    ]);
    expect(late).toEqual(["1:a 2:b 100:twin tmp:twin", "1:a 2:b 100:twin 101:twin"]);
  });

  it("returns the data itself when nothing applies and keeps the view and untouched rows stable while something does", async () => {
    const server = todoServer();
    const api = server.utils();
    const views: (Todo[] | undefined)[] = [];
    let rerender!: () => void;

    function Raw() {
      const [, bump] = useState(0);
      rerender = () => bump((n) => n + 1);
      const list = useQuery(api.todos.list.queryOptions());
      views.push(useTodoView(api, list.data));
      return null;
    }
    await render(<Raw />);
    const data = qc.getQueryData(api.todos.list.queryKey())!;
    expect(views.at(-1)).toBe(data);

    const write = server.hold("toggle");
    await run(() => mutate(api.todos.toggle.mutationOptions(), { input: { id: 1, done: true } }));
    const shown = views.at(-1)!;
    expect(show(shown)).toBe("1:a+ 2:b");
    expect(shown[1]).toBe(data[1]);

    // The reducer builds a new array and a new row on every render; the view does not change.
    const rendered = views.length;
    await run(() => rerender());
    await run(() => rerender());
    expect(views.length).toBeGreaterThan(rendered);
    expect(views.slice(rendered).every((view) => view === shown)).toBe(true);

    await run(write);
    expect(views.at(-1)).toBe(qc.getQueryData(api.todos.list.queryKey()));
  });

  it("ignores mutations it did not issue and rejects a procedure listed twice", async () => {
    const server = todoServer();
    const api = server.utils();
    const view: string[] = [];
    await render(<Todos api={api} into={view} />);
    const gate = Promise.withResolvers<null>();
    await run(() => {
      // A foreign function under an rspc key, and an rspc function under a foreign key.
      void mutate({ mutationKey: api.todos.clear.mutationKey(), mutationFn: () => gate.promise });
      void mutate({ ...api.todos.clear.mutationOptions(), mutationKey: ["mine"] });
    });
    expect(view).toEqual(["loading", "1:a 2:b"]);
    await run(() => gate.resolve(null));

    function Twice() {
      usePendingView([] as Todo[], [
        [api.todos.clear, () => []],
        [api.todos.clear, () => []],
      ]);
      return null;
    }
    const reportError = console.error;
    console.error = () => {};
    try {
      await expect(render(<Twice />)).rejects.toThrow(/each mutation procedure once/);
    } finally {
      console.error = reportError;
    }
  });
});

// Compile-time checks: everything is inferred from the data and the procedures.
function usePendingViewTypeChecks(api: TodoApi) {
  const list = useQuery(api.todos.list.queryOptions());
  const todos = usePendingView(list.data, [
    [
      api.todos.create,
      (rows, intent) => {
        expectTypeOf(rows).toEqualTypeOf<Todo[]>();
        expectTypeOf(intent).toEqualTypeOf<PendingIntent<typeof api.todos.create>>();
        expectTypeOf(intent.input).toEqualTypeOf<{ title: string }>();
        expectTypeOf(intent.seq).toEqualTypeOf<number>();
        expectTypeOf(intent.paused).toEqualTypeOf<boolean>();
        expectTypeOf(intent.submittedAt).toEqualTypeOf<number>();
        return rows;
      },
    ],
    [
      api.todos.clear,
      (rows, { input }) => {
        // A procedure without input can be called with no variables at all.
        expectTypeOf(input).toEqualTypeOf<null | undefined>();
        return rows;
      },
    ],
  ]);
  expectTypeOf(todos).toEqualTypeOf<Todo[] | undefined>();

  // Defined data in, defined data out.
  const suspense = useSuspenseQuery(api.todos.list.queryOptions());
  expectTypeOf(usePendingView(suspense.data, [[api.todos.clear, () => []]])).toEqualTypeOf<
    Todo[]
  >();

  const detail = useQuery(api.todos.byId.queryOptions({ input: 1 }));
  expectTypeOf(
    usePendingView(detail.data, [
      [
        api.todos.remove,
        (todo) => {
          expectTypeOf(todo).toEqualTypeOf<Todo | null>();
          return null;
        },
      ],
    ]),
  ).toEqualTypeOf<Todo | null | undefined>();

  const infinite = useInfiniteQuery(api.todos.page.infiniteQueryOptions());
  expectTypeOf(
    usePendingView(infinite.data, [
      [
        api.todos.toggle,
        (data, { input }) => {
          expectTypeOf(data).toEqualTypeOf<InfiniteData<TodoPage, number | null>>();
          expectTypeOf(input).toEqualTypeOf<{ id: number; done: boolean }>();
          return data;
        },
      ],
    ]),
  ).toEqualTypeOf<InfiniteData<TodoPage, number | null> | undefined>();

  usePendingView(list.data, [
    // @ts-expect-error a reducer must return the data's own type
    [api.todos.create, (rows) => rows.length],
  ]);
  usePendingView(list.data, [
    // @ts-expect-error query procedures have no pending calls
    [api.todos.list, (rows: Todo[]) => rows],
  ]);
  usePendingView(list.data, [
    [
      api.todos.rename,
      // @ts-expect-error the input is the procedure's own
      (rows, { input }) => rows.filter((t) => t.title !== input.name),
    ],
  ]);
}

describe("@rspc/tanstack-query/react usePendingView type checks", () => {
  it("infers the data and every pending input without annotations", () => {
    expect(typeof usePendingViewTypeChecks).toBe("function");
  });

  it("orders an out-of-order snapshot by ascending seq without mutating it or the base", () => {
    const base: readonly string[] = Object.freeze(["a"]);
    const client = newQueryClient();
    const entry = (seq: number, rule: number, input: string, paused = false): PendingEntry => ({
      mutation: client.getMutationCache().build<unknown, Error, unknown, unknown>(client, {}),
      rule,
      intent: { input, seq, paused, submittedAt: seq * 10 },
    });
    const entries = Object.freeze([
      entry(3, 0, "third"),
      entry(1, 0, "first", true),
      entry(2, 1, "second"),
    ]);
    const append = (verb: string) => (items: readonly string[], intent: PendingIntent) => [
      ...items,
      `${verb}:${String(intent.input)}`,
    ];
    const rules = [
      [null, append("add")],
      [null, append("edit")],
    ];

    const view = projectPending(base, entries, rules as never, () => false, undefined);
    expect(view).toEqual(["a", "add:first", "edit:second", "add:third"]);
    expect(entries.map(({ intent }) => intent.seq)).toEqual([3, 1, 2]);
    client.clear();
  });
});
