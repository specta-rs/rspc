// @vitest-environment happy-dom

import {
  type QueryClient,
  QueryObserver,
  type QueryObserverOptions,
  type MutationFunctionContext,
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
  todoServer,
  type ViewHarness,
  writes,
} from "./optimistic.test-helpers";
import { optimisticReads } from "./solid";

type MutationOptions = Parameters<typeof startMutation>[1];
type AnyQuery = QueryObserverOptions<any, any, any, any, any>;

// `examples/optimistic-todos` runs the real `@tanstack/solid-query`. These stand-ins do what matters
// here: data in a store that is reconciled in place, and mutations inside an `action`.
describe("optimistic writes in Solid", () => {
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

  function plainUseQuery(options: () => AnyQuery, _queryClient?: () => QueryClient) {
    const [store, setStore] = createStore<{ value: any }>({ value: undefined });
    createEffect(options, (query) => {
      const observer = new QueryObserver<any>(qc, query);
      return observer.subscribe(({ data }) =>
        setStore((draft) => {
          if (Array.isArray(data) && Array.isArray(draft.value)) reconcile(data, "id")(draft.value);
          else draft.value = data;
        }),
      );
    });
    return {
      get data() {
        return store.value;
      },
      status: "whatever else a result has",
    };
  }
  const useQuery = optimisticReads(plainUseQuery);
  const useQueries = optimisticReads(
    (options: () => { queries: AnyQuery[]; combine?: (results: any[]) => any }) => {
      const results = options().queries.map((_, i) => plainUseQuery(() => options().queries[i]));
      return {
        get combined() {
          const { combine } = options();
          return combine ? combine(results) : results;
        },
      };
    },
  );

  /** Runs a mutation as `useMutation` of `@tanstack/solid-query` does. */
  function inAction(mutation: MutationOptions, variables?: unknown) {
    const { onMutate, onSuccess, ...options } = mutation;
    const result = action(async function* () {
      // Its own context object, before the mutation exists.
      const { mutationKey } = mutation;
      const context = { client: qc, meta: undefined, mutationKey } as MutationFunctionContext;
      void onMutate?.(variables, context);
      const built = qc.getMutationCache().build(qc, options);
      try {
        const data = await built.execute(variables);
        yield;
        yield onSuccess?.(data, variables, undefined, context);
      } finally {
        yield;
      }
    })();
    result.catch(() => {});
    return result;
  }

  /** Mount under an owner and record every value an accessor takes. */
  function mount<T extends Record<string, () => string>>(setup: () => T) {
    const seen = {} as { [K in keyof T]: string[] };
    cleanups.push(
      createRoot((dispose) => {
        const views = setup();
        for (const name of Object.keys(views) as (keyof T)[]) {
          const frames: string[] = (seen[name] = []);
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
        const list = useQuery(() => api.todos.list.queryOptions());
        const count = useQuery(() => api.todos.count.queryOptions());
        return { view: () => show(list.data), total: () => String(count.data) };
      });
      await step();
      return seen;
    },
  };

  sharedScenarios(harness);

  it("follows changing options, and passes every other field and unrelated queries through", async () => {
    const server = todoServer();
    const [org, setOrg] = createSignal("acme");
    const views = { acme: server.utils("acme"), globex: server.utils("globex") };
    let status!: string;
    const seen = mount(() => {
      const list = useQuery(() =>
        views[org() as "acme" | "globex"].todos.list.queryOptions({
          select: (rows) => rows.toReversed(),
        }),
      );
      const plain = useQuery(() => ({ queryKey: ["mine"], queryFn: async () => "x" }));
      status = list.status;
      return { list: () => show(list.data), plain: () => String(plain.data) };
    });
    await step();
    expect(status).toBe("whatever else a result has");
    const write = server.hold("create");
    await step(() => inAction(writes(views.acme).create(), { title: "n" }));
    expect(seen.list.at(-1)).toBe("tmp:n 2:b 1:a");
    await step(() => setOrg("globex"));
    expect(seen.list.at(-1)).toBe("2:b 1:a");
    await step(() => setOrg("acme"));
    expect(seen.list.at(-1)).toBe("tmp:n 2:b 1:a");
    await step(write);
    expect(seen.list.at(-1)).toBe("100:n 2:b 1:a");
    expect(seen.plain).toEqual(["undefined", "x"]);
  });

  it("refetches from `onSuccess`, which Solid Query runs after the mutation has settled", async () => {
    const server = todoServer(["a", "b"], false);
    const api = server.utils();
    const { view } = await harness.mount(api);
    const read = server.hold("list");
    const onSuccess = () => qc.invalidateQueries(api.todos.pathFilter());
    await step(() => inAction({ ...writes(api).create(), onSuccess }, { title: "c" }));
    expect(qc.isMutating()).toBe(0);
    expect(view.at(-1)).toBe("1:a 2:b tmp:c");
    await step(read);
    expect(view).toEqual(["loading", "1:a 2:b", "1:a 2:b tmp:c", "1:a 2:b 100:c"]);
  });

  // solidjs/solid#5472: with `createOptimistic(fn)`, a guess equal to one already shown did not keep
  // the value on screen when the earlier action settled.
  it("keeps showing a write that repeats an earlier one, after the earlier one settles", async () => {
    const server = todoServer();
    const api = server.utils();
    const { view } = await harness.mount(api);
    const { rename } = writes(api);
    const gates = [0, 1, 2].map(() => server.hold("rename"));
    const to = (title: string) => inAction(rename(), { id: 1, title });
    await step(() => to("x"));
    await step(() => to("y"));
    await step(gates[0]);
    await step(() => to("y"));
    server.fail("rename", "reject");
    await step(gates[1]);
    expect(qc.isMutating()).toBe(1);
    await step(gates[2]);
    expect(qc.isMutating()).toBe(0);
    expect(view).toEqual(["loading", "1:a 2:b", "1:x 2:b", "1:y 2:b"]);
    expect(show(server.rows(""))).toBe("1:y 2:b");
  });

  it("wraps useQueries, with and without combine", async () => {
    const server = todoServer();
    const api = server.utils();
    const seen = mount(() => {
      const queries = [api.todos.list.queryOptions(), api.todos.count.queryOptions()] as AnyQuery[];
      const each = useQueries(() => ({ queries }));
      const one = useQueries(() => ({
        queries,
        combine: ([list, count]) => `${show(list.data)} (${count.data})`,
      }));
      return {
        each: () => `${show(each.combined[0].data)} (${each.combined[1].data})`,
        one: () => one.combined as string,
      };
    });
    await step();
    const write = server.hold("remove");
    await step(() => inAction(writes(api).remove(), { id: 1 }));
    expect([seen.each.at(-1), seen.one.at(-1)]).toEqual(["2:b (1)", "2:b (1)"]);
    await step(write);
    for (const frames of [seen.each, seen.one]) {
      expect(frames.slice(-2)).toEqual(["1:a 2:b (2)", "2:b (1)"]);
    }
  });

  it("keeps the identity of rows, so that <For> renders only the ones that changed", async () => {
    const server = todoServer(["a", "b", "c"]);
    const api = server.utils();
    let rows!: () => Todo[];
    mount(() => {
      const list = useQuery(() => api.todos.list.queryOptions());
      rows = () => list.data;
      return { list: () => show(list.data) };
    });
    await step();
    const before = [...rows()];
    const write = server.hold("remove");
    await step(() => inAction(writes(api).remove(), { id: 1 }));
    // Positions moved, and the page has the same two rows.
    expect(rows().map((row) => before.indexOf(row))).toEqual([1, 2]);
    await step(write);
    expect(rows().map((row) => before.indexOf(row))).toEqual([1, 2]);
    await step(() => inAction(writes(api).rename(), { id: 2, title: "z" }));
    expect(show(rows())).toBe("2:z 3:c");
    expect(rows()[1]).toBe(before[2]);
  });

  it("follows the given QueryClient and stops with its owner", async () => {
    const server = todoServer();
    const api = server.utils(null, optimistic());
    const reads: unknown[] = [];
    const dispose = createRoot((disposeOwner) => {
      const list = useQuery(
        () => api.todos.list.queryOptions({ select: (rows) => (reads.push(rows), rows) }),
        () => qc,
      );
      createEffect(
        () => list.data,
        () => {},
      );
      return disposeOwner;
    });
    await step();
    dispose();
    const before = reads.length;
    const write = server.hold("create");
    await step(() => startMutation(qc, writes(api).create(), { title: "late" }));
    expect(reads.length).toBe(before);
    await step(write);
  });
});

// The wrapper keeps the hook's own type, overloads and generics included.
function optimisticReadsTypeChecks(api: TodoApi) {
  const hook = <T>(options: () => { select?: (data: any) => T }): { data: T | undefined } =>
    options() as never;
  const wrapped = optimisticReads(hook);
  expectTypeOf(wrapped).toEqualTypeOf(hook);
  expectTypeOf(wrapped(() => ({ select: () => 1 })).data).toEqualTypeOf<number | undefined>();
  // @ts-expect-error only hooks can be wrapped
  optimisticReads(api);
}

it("keeps the type of the hook", () => {
  expect(optimisticReadsTypeChecks).toBeTypeOf("function");
});
