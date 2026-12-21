import {
  type InfiniteData,
  type QueryClient,
  QueryObserver,
  type QueryObserverOptions,
} from "@tanstack/query-core";
import {
  action,
  createEffect,
  createRoot,
  createSignal,
  createStore,
  flush,
  reconcile,
} from "solid-js";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it } from "vitest";

import type { PendingIntent } from "./index";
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
import { createPendingView } from "./solid";

type MutationOptions = Parameters<typeof startMutation>[1];

describe("@rspc/tanstack-query/solid createPendingView", () => {
  let qc: QueryClient;
  let cleanups: (() => void)[];

  beforeEach(() => {
    qc = newQueryClient();
    cleanups = [];
  });
  afterEach(() => {
    for (const cleanup of cleanups) cleanup();
    qc.clear();
  });

  const options = () => ({ queryClient: qc });

  /** A query's data as an accessor, the way a Solid query result exposes it. */
  function queryData<T>(query: QueryObserverOptions<any, any, any, any, any>) {
    const observer = new QueryObserver<T>(qc, query);
    // The observer reports its first result while subscribing, inside the owner.
    const [data, setData] = createSignal<T | undefined>(undefined, { ownedWrite: true });
    cleanups.push(observer.subscribe((result) => setData(() => result.data)));
    return data;
  }

  /**
   * Runs a mutation the way `@tanstack/solid-query` does: built inside an `action`, so the
   * `pending` cache event lands in a transaction, with the round trip awaited outside it.
   */
  function inAction(mutation: MutationOptions, variables?: unknown) {
    const result = action(async function* () {
      const built = qc.getMutationCache().build(qc, mutation);
      try {
        await built.execute(variables);
      } finally {
        yield;
      }
    })();
    result.catch(() => {});
    return result;
  }
  /** Starts a mutation outside any action. */
  const mutate = (mutation: MutationOptions, variables?: unknown) =>
    startMutation(qc, mutation, variables);

  const todoView = (api: () => TodoApi, data: () => Todo[] | undefined) =>
    createPendingView(data, () => todoRules(api()), options);

  /** Mount under an owner and record every value an accessor takes. */
  function mount<T extends Record<string, () => string>>(setup: () => T) {
    const seen = {} as { [K in keyof T]: string[] };
    cleanups.push(
      createRoot((dispose) => {
        const views = setup();
        for (const name of Object.keys(views) as (keyof T)[]) {
          const frames = (seen[name] = []);
          createEffect(views[name], (frame) => record(frames, frame));
        }
        return dispose;
      }),
    );
    return seen;
  }

  /** Run `fn`, then let the round trips it releases land and Solid render them. */
  const step = async (fn?: () => unknown) => {
    fn?.();
    await tick();
    flush();
  };

  const harness: ViewHarness = {
    get qc() {
      return qc;
    },
    step,
    write: inAction,
    async mount(api) {
      const seen = mount(() => {
        const todos = todoView(() => api, queryData<Todo[]>(api.todos.list.queryOptions()));
        const count = queryData<number>(api.todos.count.queryOptions());
        const size = createPendingView(count, () => countRules(api), options);
        return { view: () => show(todos()), total: () => String(size()) };
      });
      await step();
      return seen;
    },
  };

  sharedScenarios(harness);

  it("tracks a changing client view, reducers that read signals, and data that is not there yet", async () => {
    const server = todoServer();
    const [org, setOrg] = createSignal("acme");
    const [suffix, setSuffix] = createSignal("?");
    const views = { acme: server.utils("acme"), globex: server.utils("globex") };
    const intents: PendingIntent<typeof views.acme.todos.create>[] = [];
    const firstRead = server.hold("list");

    const seen = mount(() => {
      const api = () => views[org() as "acme" | "globex"];
      const list = queryData<Todo[]>(views.acme.todos.list.queryOptions());
      const strict = createPendingView(
        list,
        () => [
          [
            api().todos.create,
            (todos, intent) => {
              intents.push(intent);
              return [
                ...todos,
                { id: -intent.seq, title: `${intent.input.title}${suffix()}`, done: false },
              ];
            },
          ],
        ],
        options,
      );
      // A fallback and a filter build a new array on every run.
      const eager = todoView(api, () => (list() ?? []).filter((t) => !t.done));
      return { strict: () => show(strict()), eager: () => show(eager()) };
    });
    const write = server.hold("create");
    const before = Date.now();
    await step(() => mutate(views.acme.todos.create.mutationOptions(), { input: { title: "n" } }));
    expect(seen.strict).toEqual(["loading"]);
    expect(seen.eager).toEqual(["", "tmp:n"]);

    await step(firstRead);
    expect(seen.strict.at(-1)).toBe("1:a 2:b tmp:n?");
    expect(intents.at(-1)).toMatchObject({ input: { title: "n" }, paused: false });
    expect(intents.at(-1)!.submittedAt).toBeGreaterThanOrEqual(before);

    // The reducer reads a signal, so the view follows it.
    await step(() => setSuffix("!"));
    expect(seen.strict.at(-1)).toBe("1:a 2:b tmp:n!");

    // Another identity has no such write. Switching back shows it again.
    await step(() => setOrg("globex"));
    expect([seen.strict.at(-1), seen.eager.at(-1)]).toEqual(["1:a 2:b", "1:a 2:b"]);
    await step(() => setOrg("acme"));
    expect([seen.strict.at(-1), seen.eager.at(-1)]).toEqual(["1:a 2:b tmp:n!", "1:a 2:b tmp:n"]);

    await step(write);
    expect(seen.strict.at(-1)).toBe("1:a 2:b 100:n");
    expect(seen.eager).toEqual([
      "",
      "tmp:n",
      "1:a 2:b tmp:n",
      "1:a 2:b",
      "1:a 2:b tmp:n",
      "1:a 2:b 100:n",
    ]);
  });

  it("returns the data itself when nothing applies and notifies only when the view changes", async () => {
    const server = todoServer();
    const api = server.utils();
    let todos!: () => Todo[] | undefined;
    let runs = 0;
    // A view of toggles only, so that a rename is a mutation it has no rule for.
    const [, toggles] = todoRules(api);
    cleanups.push(
      createRoot((dispose) => {
        const list = queryData<Todo[]>(api.todos.list.queryOptions());
        todos = createPendingView(list, () => [toggles], options);
        createEffect(todos, () => {
          runs++;
        });
        return dispose;
      }),
    );
    await step();
    const data = qc.getQueryData(api.todos.list.queryKey())!;
    expect(todos()).toBe(data);

    const write = server.hold("toggle");
    await step(() => mutate(api.todos.toggle.mutationOptions(), { input: { id: 1, done: true } }));
    const shown = todos()!;
    expect(show(shown)).toBe("1:a+ 2:b");
    expect(shown[1]).toBe(data[1]);

    // Mutations the view has no rule for change the cache, not the view.
    const before = runs;
    const unrelated = server.hold("rename");
    await step(() => mutate(api.todos.rename.mutationOptions(), { input: { id: 2, title: "b" } }));
    expect(runs).toBe(before);
    expect(todos()).toBe(shown);

    await step(() => {
      unrelated();
      write();
    });
    expect(todos()).toBe(qc.getQueryData(api.todos.list.queryKey()));
  });

  it("hands off over a store that is reconciled in place, as Solid Query exposes its data", async () => {
    const server = todoServer();
    const api = server.utils();
    let patch!: (data: Todo[] | undefined) => void;
    const seen = mount(() => {
      // One proxy for the life of the query: rows are patched into it, never replaced.
      const [store, setStore] = createStore<{ rows: Todo[] | undefined }>({ rows: undefined });
      patch = (data) =>
        setStore((draft) => {
          if (data && draft.rows) reconcile(data, "id")(draft.rows);
          else draft.rows = data;
        });
      queryData<number>(api.todos.count.queryOptions());
      const todos = todoView(
        () => api,
        () => store.rows,
      );
      return { view: () => show(todos()) };
    });
    const list = new QueryObserver(qc, api.todos.list.queryOptions());
    cleanups.push(list.subscribe((result) => patch(result.data)));
    await step();

    const write = server.hold("create");
    // The second write restarts the count read the first one is waiting for.
    const reads = [server.hold("count"), server.hold("count")];
    await step(() => inAction(api.todos.create.mutationOptions(), { input: { title: "c" } }));
    await step(() => mutate(api.todos.toggle.mutationOptions(), { input: { id: 1, done: true } }));
    expect(seen.view.at(-1)).toBe("1:a+ 2:b tmp:c");

    // The list has both writes while their mutations still wait for the count.
    await step(write);
    expect(qc.isMutating()).toBeGreaterThan(0);
    expect(seen.view.at(-1)).toBe("1:a+ 2:b 100:c");
    await step(() => reads.forEach((read) => read()));
    expect(qc.isMutating()).toBe(0);
    expect(seen.view).toEqual([
      "loading",
      "1:a 2:b",
      "1:a 2:b tmp:c",
      "1:a+ 2:b tmp:c",
      "1:a+ 2:b 100:c",
    ]);
  });

  it("stops listening to the mutation cache when its owner is disposed", async () => {
    const server = todoServer();
    const api = server.utils();
    const cache = qc.getMutationCache();
    const [data] = createSignal<Todo[] | undefined>([]);
    let reads = 0;
    const counting = (rows: Todo[]) => {
      reads++;
      return rows;
    };
    const dispose = createRoot((disposeOwner) => {
      const todos = createPendingView(data, () => [[api.todos.create, counting]], options);
      createEffect(todos, () => {});
      return disposeOwner;
    });
    await step();
    expect(cache.hasListeners()).toBe(true);

    dispose();
    expect(cache.hasListeners()).toBe(false);
    const write = server.hold("create");
    await step(() => mutate(api.todos.create.mutationOptions(), { input: { title: "late" } }));
    expect(reads).toBe(0);
    await step(write);
  });
});

// Compile-time checks: everything is inferred from the data and the procedures.
function createPendingViewTypeChecks(api: TodoApi, queryClient: QueryClient) {
  const [list] = createSignal<Todo[] | undefined>(undefined);
  const todos = createPendingView(
    list,
    () => [
      [
        api.todos.create,
        (rows, intent) => {
          expectTypeOf(rows).toEqualTypeOf<Todo[]>();
          expectTypeOf(intent).toEqualTypeOf<PendingIntent<typeof api.todos.create>>();
          expectTypeOf(intent.input).toEqualTypeOf<{ title: string }>();
          return rows;
        },
      ],
      [
        api.todos.clear,
        (rows, { input }) => {
          expectTypeOf(input).toEqualTypeOf<null | undefined>();
          return rows;
        },
      ],
    ],
    () => ({ queryClient }),
  );
  expectTypeOf(todos).toEqualTypeOf<() => Todo[] | undefined>();

  const [defined] = createSignal<Todo[]>([]);
  expectTypeOf(
    createPendingView(
      defined,
      () => [[api.todos.clear, () => []]],
      () => ({ queryClient }),
    ),
  ).toEqualTypeOf<() => Todo[]>();

  const [pages] = createSignal<InfiniteData<TodoPage, number | null> | undefined>(undefined);
  createPendingView(
    pages,
    () => [
      [
        api.todos.toggle,
        (data, { input }) => {
          expectTypeOf(data).toEqualTypeOf<InfiniteData<TodoPage, number | null>>();
          expectTypeOf(input).toEqualTypeOf<{ id: number; done: boolean }>();
          return data;
        },
      ],
    ],
    () => ({ queryClient }),
  );

  createPendingView(
    list,
    // @ts-expect-error a reducer must return the data's own type
    () => [[api.todos.create, (rows) => rows.length]],
    () => ({ queryClient }),
  );
  createPendingView(
    list,
    // @ts-expect-error query procedures have no pending calls
    () => [[api.todos.list, (rows: Todo[]) => rows]],
    () => ({ queryClient }),
  );
  // Static `{ queryClient }` options work alongside reactive `() => ({ queryClient })`.
  expectTypeOf(
    createPendingView(list, () => [[api.todos.clear, () => []]], { queryClient }),
  ).toEqualTypeOf<() => Todo[] | undefined>();

  // @ts-expect-error the target QueryClient is required
  createPendingView(list, () => [[api.todos.clear, () => []]]);
}

describe("@rspc/tanstack-query/solid createPendingView type checks", () => {
  it("infers the data and every pending input without annotations", () => {
    expect(typeof createPendingViewTypeChecks).toBe("function");
  });
});
