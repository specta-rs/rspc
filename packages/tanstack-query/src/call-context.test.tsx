// @vitest-environment happy-dom
// Regression tests for call context semantics agreed in the CallContext design review.

import {
  type ContextProvider,
  createClient,
  type FetchLike,
  httpTransport,
  type RouterContext,
  RspcFrameworkError,
  withContext,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import {
  dehydrate,
  hydrate,
  MutationObserver,
  onlineManager,
  QueryClient,
  QueryObserver,
  skipToken,
} from "@tanstack/query-core";
import {
  QueryClientProvider,
  useMutation,
  type UseMutationResult,
  useQuery,
  useSuspenseQuery,
} from "@tanstack/react-query";
import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { createTanstackQueryUtils, pending } from "./index";
import { useSubscription } from "./react";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

type Procedures = {
  ping: { kind: "query"; input: null; output: string; error: never };
  item: {
    kind: "query";
    input: string;
    output: string;
    error: never;
    context: { session: "secret"; org: "public" };
  };
  save: {
    kind: "mutation";
    input: string;
    output: string;
    error: never;
    context: { session: "secret" };
  };
  visit: {
    kind: "mutation";
    input: string;
    output: string;
    error: never;
    context: { session?: "secret" };
  };
  feed: {
    kind: "subscription";
    input: null;
    output: string;
    error: never;
    context: { session: "secret" };
  };
  reset: { kind: "mutation"; input: null; output: string; error: never };
  rename: { kind: "mutation"; input: string | null; output: string; error: never };
};

const context: RouterContext = {
  keys: {
    session: { secret: true, http: "authorization", bearer: true },
    org: { secret: false, http: "x-org" },
  },
  procedures: [
    [["item"], { session: true, org: true }],
    [["save"], { session: true }],
    [["visit"], { session: false }],
    [["feed"], { session: true }],
  ],
};

const reply = (data: unknown) =>
  new Response(JSON.stringify({ type: "ok", data }), {
    headers: { "Content-Type": "application/json" },
  });
const user = (id: string, value: ContextProvider["value"] = () => id): ContextProvider => ({
  id,
  value,
});

function setup(fetch: FetchLike = async () => reply("ok")) {
  const spy = vi.fn(fetch);
  const root = createTanstackQueryUtils(
    createClient<Procedures>({
      context,
      transport: httpTransport({ url: "/rspc", fetch: spy, subscriptions: subscriptions() }),
    }),
  );
  const cache = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retryDelay: 0 } },
  });
  onTestFinished(() => cache.clear());
  const sent = () =>
    spy.mock.calls.map(([, init]) => [
      init?.headers?.get("authorization"),
      init?.headers?.get("x-batch"),
    ]);
  return { root, cache, fetch: spy, sent };
}

/** Run `fn`, then let TanStack's batched notifications reach React. */
const step = (fn: () => unknown) =>
  act(async () => {
    await fn();
    await new Promise((resolve) => setTimeout(resolve, 0));
  });

async function mount(cache: QueryClient, node: ReactNode) {
  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container);
  const render = (next: ReactNode) =>
    step(() => root.render(<QueryClientProvider client={cache}>{next}</QueryClientProvider>));
  onTestFinished(async () => {
    await step(() => root.unmount());
    container.remove();
  });
  await render(node);
  return render;
}

beforeEach(() => onlineManager.setOnline(true));
afterEach(() => onlineManager.setOnline(true));

describe("paused writes", () => {
  it("resume after re-renders that rebuild the view, its provider and inline headers", async () => {
    const { root, cache, sent } = setup();
    let write!: UseMutationResult<string, unknown, string>;
    function Editor({ token }: { token: string }) {
      // Everything here is a new object on every render, as in application code.
      const api = withContext(root, { session: user("alice", () => token) });
      write = useMutation(
        api.save.mutationOptions({ rspc: { headers: { "X-Batch": "7" } }, retry: false }),
      );
      return null;
    }
    onlineManager.setOnline(false);
    const render = await mount(cache, <Editor token="issued" />);
    await step(() => write.mutate("draft"));
    expect(write.isPaused).toBe(true);
    await render(<Editor token="later" />);
    await render(<Editor token="latest" />);
    await step(() => {
      onlineManager.setOnline(true);
      return cache.resumePausedMutations();
    });
    expect(write.data).toBe("ok");
    // The provider that issued the write answers for it, whatever the latest render bound.
    expect(sent()).toEqual([["Bearer issued", "7"]]);
  });

  it("are rejected when the headers changed, or when only a hydrated key is left", async () => {
    const { root, cache, fetch } = setup();
    const options = (batch: string) =>
      withContext(root, { session: user("alice") }).save.mutationOptions({
        rspc: { headers: { "x-batch": batch } },
      });
    onlineManager.setOnline(false);
    const observer = new MutationObserver(cache, options("1"));
    const write = observer.mutate("draft").catch((error: unknown) => error);
    await vi.waitFor(() => expect(observer.getCurrentResult().isPaused).toBe(true));

    const restored = new QueryClient();
    onTestFinished(() => restored.clear());
    restored.setMutationDefaults([], { mutationFn: options("1").mutationFn });
    hydrate(restored, JSON.parse(JSON.stringify(dehydrate(cache))));

    observer.setOptions(options("2"));
    onlineManager.setOnline(true);
    await Promise.all([cache.resumePausedMutations(), restored.resumePausedMutations()]);
    expect(await write).toMatchObject({ write: "rejected" });
    expect(restored.getMutationCache().getAll()[0]?.state.error).toMatchObject({
      write: "rejected",
    });
    expect(fetch).not.toHaveBeenCalled();
  });

  it("send nothing when the issuing session ended and its provider says so", async () => {
    const { root, cache, fetch } = setup();
    let active: string | undefined = "alice";
    // The guard the auth examples use: a token of whoever is signed in now is not Alice's.
    const session = user("alice", () => (active === "alice" ? "alice-token" : null));
    onlineManager.setOnline(false);
    const write = new MutationObserver(
      cache,
      withContext(root, { session }).save.mutationOptions(),
    ).mutate("draft");
    active = "bob";
    onlineManager.setOnline(true);
    await expect(write).rejects.toMatchObject({ write: "rejected", code: "BadContext" });
    expect(fetch).not.toHaveBeenCalled();
  });
});

describe("write certainty", () => {
  it("survives a TanStack retry that fails before dispatch", async () => {
    const { root, cache, fetch } = setup(async () => {
      throw new TypeError("connection reset");
    });
    const value = vi.fn().mockResolvedValueOnce("token").mockResolvedValue(null);
    const api = withContext(root, { session: user("alice", value) });
    await expect(
      new MutationObserver(cache, api.save.mutationOptions({ retry: 1 })).mutate("draft"),
    ).rejects.toMatchObject({ write: "unknown", code: "BadContext" });
    expect(value).toHaveBeenCalledTimes(2);
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("stays with its own call when equal calls retry out of order", async () => {
    // The first call is sent and never answered. The second never leaves the client.
    const { root, cache } = setup(async () => {
      throw new TypeError("connection reset");
    });
    const value = vi.fn().mockResolvedValueOnce("token").mockResolvedValue(null);
    const api = withContext(root, { session: user("alice", value) });
    const start = (retryDelay: number) =>
      new MutationObserver(cache, api.save.mutationOptions({ retry: 1, retryDelay }))
        .mutate("id1")
        .catch((error: { write: string }) => error.write);
    // Its retry comes last, so by position alone it would look like the second call.
    await expect(Promise.all([start(30), start(0)])).resolves.toEqual(["unknown", "rejected"]);
  });

  it("is rejected when a bound provider has no value, never an anonymous call", async () => {
    const { root, cache, fetch } = setup();
    for (const missing of [null, undefined, ""]) {
      const api = withContext(root, { session: user("alice", () => missing), org: "acme" });
      await expect(
        new MutationObserver(cache, api.visit.mutationOptions()).mutate("home"),
      ).rejects.toMatchObject({ write: "rejected", code: "BadContext", reason: "missing" });
      await expect(cache.fetchQuery(api.item.queryOptions({ input: "1" }))).rejects.toBeInstanceOf(
        RspcFrameworkError,
      );
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  it("stays unknown when a hydrated mutation had already failed an attempt", async () => {
    const { root, cache, fetch } = setup(async () => {
      onlineManager.setOnline(false);
      throw new TypeError("connection reset");
    });
    const options = () =>
      withContext(root, { session: user("alice") }).save.mutationOptions({ retry: 1 });
    const observer = new MutationObserver(cache, options());
    void observer.mutate("draft").catch(() => {});
    await vi.waitFor(() => expect(observer.getCurrentResult().isPaused).toBe(true));

    const restored = new QueryClient();
    onTestFinished(() => restored.clear());
    restored.setMutationDefaults([], { mutationFn: options().mutationFn });
    hydrate(restored, JSON.parse(JSON.stringify(dehydrate(cache))));

    onlineManager.setOnline(true);
    await restored.resumePausedMutations();
    expect(restored.getMutationCache().getAll()[0]?.state.error).toMatchObject({
      write: "unknown",
    });
    expect(fetch).toHaveBeenCalledOnce();
  });
});

it("tells concurrent calls with equal primitive inputs apart", async () => {
  const gates: PromiseWithResolvers<Response>[] = [];
  const { root, cache } = setup(() => {
    const gate = Promise.withResolvers<Response>();
    gates.push(gate);
    return gate.promise;
  });
  const api = withContext(root, { session: user("alice") });
  const shown = () => {
    const { filters, select } = pending({ save: api.save });
    return cache.getMutationCache().findAll(filters).map(select);
  };
  const options = api.save.mutationOptions();
  const first = new MutationObserver(cache, options).mutate("id1");
  const second = new MutationObserver(cache, options).mutate("id1");
  await vi.waitFor(() => expect(gates).toHaveLength(2));
  expect(new Set(shown().map((p) => p.seq)).size).toBe(2);
  gates[1].resolve(reply("second"));
  await expect(second).resolves.toBe("second");
  expect(shown()).toHaveLength(1);
  gates[0].resolve(reply("first"));
  await expect(first).resolves.toBe("first");
  expect(shown()).toHaveLength(0);
});

describe("waiting reads", () => {
  it("return to idle when a bound key becomes unknown again", async () => {
    const { root, cache, fetch } = setup();
    const ready = withContext(root, { session: user("alice"), org: "acme" });
    const loading = withContext(ready, { org: undefined });
    const options = loading.item.queryOptions({ input: "1" });
    expect(options.queryFn).toBe(skipToken);
    expect(options.queryKey.at(-1)).toMatchObject({ skipped: true, waitingFor: ["org"] });

    const statuses: string[] = [];
    function Item({ api }: { api: typeof loading }) {
      statuses.push(useQuery(api.item.queryOptions({ input: "1" })).fetchStatus);
      statuses.push(useSubscription(withContext(api, { session: undefined }).feed).status);
      return null;
    }
    await mount(cache, <Item api={loading} />);
    expect(new Set(statuses)).toEqual(new Set(["idle"]));
    expect(fetch).not.toHaveBeenCalled();
  });

  it("keep one entry per input and known identity, so initialData cannot leak", () => {
    const { root, cache } = setup();
    const show = (org: string, input: string) =>
      new QueryObserver(
        cache,
        withContext(root, { session: undefined, org }).item.queryOptions({
          input,
          initialData: `${org}/${input}`,
        }),
      ).getCurrentResult().data;
    const cases = [
      ["acme", "1"],
      ["acme", "2"],
      ["globex", "1"],
    ] as const;
    expect(cases.map(([org, input]) => show(org, input))).toEqual(["acme/1", "acme/2", "globex/1"]);
  });
});

it("keeps an in-flight mutation while an unrelated key loads or switches", async () => {
  const response = Promise.withResolvers<Response>();
  const { root, cache } = setup(() => response.promise);
  let write!: UseMutationResult<string, unknown, string>;
  function Editor({ id = "alice", org }: { id?: string; org: string | undefined }) {
    write = useMutation(withContext(root, { session: user(id), org }).save.mutationOptions());
    return null;
  }
  const render = await mount(cache, <Editor org={undefined} />);
  await step(() => write.mutate("draft"));
  for (const org of ["acme", "globex", undefined]) {
    await render(<Editor org={org} />);
    expect(write).toMatchObject({ status: "pending", variables: "draft" });
  }
  await step(() => response.resolve(reply("saved")));
  await vi.waitFor(() => expect(write.data).toBe("saved"));
  // A declared key is part of the mutation's identity: another user starts clean.
  await render(<Editor id="bob" org="acme" />);
  expect(write.status).toBe("idle");
});

it("rejects calls that cannot be sent without throwing during render or in handlers", async () => {
  const { root, cache, fetch } = setup();
  const views = [
    root,
    withContext(root, { session: undefined, org: undefined }),
    withContext(root, { session: null, org: "acme" }),
  ] as any[];
  for (const api of views) {
    const onError = vi.fn();
    const call = new MutationObserver(cache, api.save.mutationOptions({ onError })).mutate(
      "x" as never,
    );
    expect(onError).not.toHaveBeenCalled();
    await expect(call).rejects.toMatchObject({ write: "rejected", code: "BadContext" });
    expect(onError).toHaveBeenCalledOnce();
  }
  const unbound = views[0].item.queryOptions({ input: "1" });
  await expect(cache.fetchQuery(unbound)).rejects.toMatchObject({ code: "BadContext" });
  expect(fetch).not.toHaveBeenCalled();
});

it("types inputs strictly and views by which keys are bound, not by whom", () => {
  // Never rendered. Type checks only.
  function Check() {
    const { root } = setup();
    const reset = useMutation(root.reset.mutationOptions());
    const rename = useMutation(root.rename.mutationOptions());
    const org1 = withContext(root, {
      session: { id: "u", value: async ({ signal }) => (signal?.aborted ? null : "t") },
      org: "org_1",
    });
    const load = (api: typeof org1) => api.item.queryOptions({ input: "1" });
    load(withContext(root, { session: user("bob"), org: "org_2" }));
    // @ts-expect-error a view that may still wait for its org is another type
    load(withContext(root, { session: user("bob"), org: undefined }));
    useSuspenseQuery(load(org1));

    reset.mutate();
    // @ts-expect-error a unit input takes no variables, not even null
    reset.mutate(null);
    rename.mutate(null);
    rename.mutate("Ada");
    // @ts-expect-error a nullable input needs an explicit null
    rename.mutate();
    return (
      <>
        <button onClick={() => reset.mutate()} />
        {/* @ts-expect-error the click event is not an input */}
        <button onClick={reset.mutate} />
      </>
    );
  }
  expect(Check).toBeTypeOf("function");
});
