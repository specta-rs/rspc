import {
  contextHeader,
  createClient,
  httpTransport,
  isRspcError,
  RspcError,
  RspcMiddlewareError,
} from "@rspc/client";
import { MutationObserver, QueryClient, QueryObserver } from "@tanstack/query-core";
import { describe, expect, it } from "vitest";

import {
  type AppError,
  type AuthError,
  type ContextE2eProcedures,
  type E2eProcedures,
  e2eContextHeaders,
  setupE2eServer,
} from "../../client/test/e2e-server";
import { createTanstackQueryUtils } from "./index";
import { runSubscription, type SubscribableUtils } from "./subscription";

const server = setupE2eServer();

it("reconnects a truncated HTTP stream by default with fresh headers and stops on done", async ({
  onTestFinished,
}) => {
  let connections = 0;
  const attempts: string[] = [];
  const api = createTanstackQueryUtils(
    createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        headers: () => ({ "x-attempt": String(++connections) }),
        async fetch(url, init) {
          attempts.push(init!.headers!.get("x-attempt")!);
          const response = await fetch(url, init);
          if (attempts.length !== 1) return response;
          // Simulate a proxy dropping the connection before the terminal frame.
          const text = await response.text();
          return new Response(text.slice(0, text.lastIndexOf("data:")), {
            headers: response.headers,
          });
        },
      }),
    }),
  );
  const values: unknown[] = [];
  const errors: unknown[] = [];
  const done = Promise.withResolvers<void>();
  const stop = runSubscription(
    api.events.ticks as unknown as SubscribableUtils,
    () => ({
      input: 2,
      onData: (value) => values.push(value),
      onError: (error) => errors.push(error),
      onComplete: done.resolve,
    }),
    () => {},
  );
  onTestFinished(stop);
  await done.promise;
  expect(errors).toMatchObject([{ kind: "transport", reconnectable: true }]);
  expect(attempts).toEqual(["1", "2"]);
  expect(values).toEqual([0, 1, 0, 1]);
});

describe("E2E: @rspc/tanstack-query + QueryClient against real rspc-axum server", () => {
  it("refetches the exact active input on a committed write and preserves onSuccess", async () => {
    let reads = 0;
    const client = createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        fetch: (url, init) => {
          if (url.includes("/users.get")) reads++;
          return fetch(url, init);
        },
      }),
    });
    const rspc = createTanstackQueryUtils(client, { baseKey: ["demo", 1] });
    const cache = new QueryClient();
    const get = rspc.users.get;
    const opts = get.queryOptions({ input: 7, staleTime: Infinity });
    cache.setQueryData(opts.queryKey, { id: 7, name: "old" });
    const other = get.queryKey({ input: 8 });
    cache.setQueryData(other, { id: 8, name: "other" });
    const pages = [0, 1].map((input) => rspc.users.list.queryKey({ input }));
    for (const page of pages) cache.setQueryData(page, []);
    const observer = new QueryObserver(cache, opts);
    const unsubscribe = observer.subscribe(() => {});
    try {
      const seen: string[] = [];
      const mutation = new MutationObserver(
        cache,
        rspc.users.create.mutationOptions({
          onSuccess: (user) => {
            seen.push(user.name);
          },
        }),
      );
      await expect(mutation.mutate({ input: { name: "" } })).rejects.toMatchObject({
        kind: "domain",
      });
      expect(reads).toBe(0);
      for (const page of pages) expect(cache.getQueryState(page)?.isInvalidated).toBe(false);
      await mutation.mutate({ input: { name: "Ada" } });
      expect(reads).toBe(1);
      expect(seen).toEqual(["Ada"]);
      for (const page of pages) expect(cache.getQueryState(page)?.isInvalidated).toBe(true);
      expect(cache.getQueryData(opts.queryKey)?.name).toBe("user-7");
      expect(cache.getQueryState(other)?.isInvalidated).toBe(false);
      unsubscribe();
      await mutation.mutate({ input: { name: "Grace" } });
      expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);
      expect(reads).toBe(1);
    } finally {
      unsubscribe();
      cache.clear();
    }
  });

  it("runs queryOptions, mutationOptions, domain errors, and subscribe against real Rust server", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        headers: async () => ({ Authorization: "Bearer tq-token" }),
      }),
    });
    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();

    // QueryClient.prefetchQuery + fetchQuery
    await queryClient.prefetchQuery(rspc.whoami.queryOptions());
    expect(queryClient.getQueryData(rspc.whoami.queryKey())).toBe("Bearer tq-token");
    const whoami = await queryClient.fetchQuery(rspc.whoami.queryOptions());
    expect(whoami).toBe("Bearer tq-token");

    const user = await queryClient.fetchQuery(rspc.users.get.queryOptions({ input: 11 }));
    expect(user).toEqual({ id: 11, name: "user-11" });
    expect(queryClient.getQueryData(rspc.users.get.queryKey({ input: 11 }))).toEqual(user);

    // MutationObserver + typed domain error
    const mut = new MutationObserver(queryClient, rspc.users.create.mutationOptions());
    expect(await mut.mutate({ input: { name: "Grace" } })).toEqual({
      id: 7,
      name: "Grace",
    });

    try {
      await mut.mutate({ input: { name: "" } });
      expect.unreachable("should fail with domain error");
    } catch (err) {
      expect(err instanceof RspcError && err.kind === "domain").toBe(true);
    }

    // Subscription via utils
    const ticks: number[] = [];
    await new Promise<void>((resolve, reject) => {
      rspc.events.ticks.subscribe({
        input: 3,
        onData: (n) => ticks.push(n),
        onComplete: () => resolve(),
        onError: (e) => reject(e),
      });
    });
    expect(ticks).toEqual([0, 1, 2]);

    // Streamed subscription via TanStack Query `experimental_streamedQuery`
    const streamed = await queryClient.fetchQuery(
      rspc.events.ticks.streamedQueryOptions({ input: 4 }),
    );
    expect(streamed).toEqual([0, 1, 2, 3]);
    expect(queryClient.getQueryData(rspc.events.ticks.streamedQueryKey({ input: 4 }))).toEqual([
      0, 1, 2, 3,
    ]);
  });

  it("isolates TanStack Query caches by ContextHeader identity and propagates real RspcMiddlewareError", async () => {
    const client = createClient<ContextE2eProcedures>({
      contextHeaders: e2eContextHeaders,
      transport: httpTransport({ url: server.url }),
    });
    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();

    const alice = contextHeader("auth", {
      id: "user_alice",
      value: async () => "Bearer alice",
    });
    const bob = contextHeader("auth", {
      id: "user_bob",
      value: async () => "Bearer bob",
    });

    const pAlice = await queryClient.fetchQuery(
      rspc.ctx.profile.queryOptions({
        context: { auth: alice, tenant: contextHeader("tenant", "org_a") },
      }),
    );
    const pBob = await queryClient.fetchQuery(
      rspc.ctx.profile.queryOptions({
        context: { auth: bob, tenant: null },
      }),
    );
    expect(pAlice).toBe("alice@org_a");
    expect(pBob).toBe("bob@default");

    const mut = new MutationObserver(queryClient, rspc.ctx.update.mutationOptions());
    expect(await mut.mutate({ input: { name: "Ada" }, context: { auth: alice } })).toBe(
      "alice:Ada",
    );

    try {
      await mut.mutate({
        input: { name: "Ada" },
        context: {
          auth: contextHeader("auth", {
            id: "u_exp",
            value: async () => "Bearer expired",
          }),
        },
      });
      expect.unreachable("should fail with middleware error");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcMiddlewareError);
      if (isRspcError<AppError, AuthError>(err) && err.kind === "middleware") {
        expect(err.status).toBe(401);
        expect(err.error).toEqual({ code: "Expired" });
      }
    }
  });
});
