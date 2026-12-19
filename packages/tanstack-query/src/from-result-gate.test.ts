import { createClient, type FetchLike, httpTransport } from "@rspc/client";
import { MutationObserver, QueryClient, QueryObserver } from "@tanstack/query-core";
import { describe, expect, it } from "vitest";

import { freshness } from "./freshness";
import { createTanstackQueryUtils } from "./index";

type Procs = {
  todos: {
    byId: { kind: "query"; input: number; output: { id: number; title: string }; error: never };
    list: { kind: "query"; input: null; output: { id: number; title: string }[]; error: never };
    create: { kind: "mutation"; input: { title: string }; output: { id: number }; error: never };
  };
};

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

const singleFlight = {
  queries: [
    ["todos", "byId"],
    ["todos", "list"],
  ],
  mutations: [["todos", "create"]],
};

describe("fromResult runtime gate on stock unpatched @tanstack/query-core", () => {
  it("fails fast at mutationOptions({ refresh }) when @tanstack/query-core does not expose ctx.mutationId", () => {
    const fetch: FetchLike = async () => json({ type: "ok", data: { id: 1 } });
    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, {
      freshness: freshness({ singleFlight: true }),
    });

    expect(() =>
      api.todos.create.mutationOptions({
        refresh: [client.todos.byId.fromResult("id")],
      }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.create.mutationOptions({
        refresh: [client.todos.byId.fromResult("id")],
      }),
    ).toThrow(/MutationFunctionContext.*mutationId|TanStack\/query\/discussions\/12870/);
    expect(() =>
      api.todos.create.mutationOptions({
        refresh: [client.todos.byId.fromResult("id")],
      }),
    ).toThrow(/specta-rs\/rspc\/issues\/411/);

    // Compile-time check: mutationOptions({ refresh }) rejects `.at(...)` descriptors.
    if (false as boolean) {
      // @ts-expect-error -- .at() is not a .fromResult() offer
      api.todos.create.mutationOptions({ refresh: [client.todos.byId.at(1)] });
    }
  });

  it("leaves normal mutations, empty refresh: [], and automatic warm SFM unaffected on unpatched @tanstack/query-core", async () => {
    const seenRefresh: unknown[] = [];
    const fetch: FetchLike = async (url, init) => {
      if (url.includes("todos.list")) {
        return json({
          type: "ok",
          data: [{ id: 1, title: "a" }],
          fresh: { tags: ["Todos"], etag: "e1" },
        });
      }
      seenRefresh.push(JSON.parse(String(init?.body)).refresh);
      return json({
        type: "ok",
        data: { id: 2 },
        change: { tags: ["Todos"], evict: [] },
        refreshed: [
          {
            index: 0,
            data: [
              { id: 1, title: "a" },
              { id: 2, title: "b" },
            ],
            fresh: { tags: ["Todos"], etag: "e2" },
          },
        ],
      });
    };
    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, {
      freshness: freshness({ singleFlight: true }),
    });
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });

    const listOpts = api.todos.list.queryOptions();
    const unsub = new QueryObserver(qc, listOpts).subscribe(() => {});
    await qc.fetchQuery(listOpts);
    const opts = api.todos.create.mutationOptions({ refresh: [] });
    const created = await new MutationObserver(qc, opts).mutate({ input: { title: "b" } });
    unsub();
    expect(created).toEqual({ id: 2 });
    expect(seenRefresh).toEqual([
      [{ path: ["todos", "list"], input: null, etag: "e1", tags: ["Todos"] }],
    ]);
    expect(qc.getQueryData(api.todos.list.queryKey())).toEqual([
      { id: 1, title: "a" },
      { id: 2, title: "b" },
    ]);
    qc.clear();
  });
});
