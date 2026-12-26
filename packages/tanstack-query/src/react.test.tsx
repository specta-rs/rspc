import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

import {
  type ChangeFeedEvent,
  createClient,
  type FetchLike,
  httpTransport,
  type RspcError,
  type RspcMutationError,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import {
  dehydrate,
  HydrationBoundary,
  QueryClient,
  QueryClientProvider,
  useMutation,
  useQuery,
  useSuspenseQuery,
} from "@tanstack/react-query";
import { renderToString } from "react-dom/server";
import { describe, expect, expectTypeOf, it } from "vitest";

import { freshness } from "./freshness";
import { createTanstackQueryUtils } from "./index";
import { createRspcContext, type RspcContext, useChangeFeed } from "./react";

type AppError = { code: "NotFound" } | { code: "Unauthorized" };
type User = { id: number; name: string };

type PrimaryProcedures = {
  me: {
    kind: "query";
    input: null;
    output: User;
    error: AppError;
  };
  users: {
    create: {
      kind: "mutation";
      input: { name: string };
      output: User;
      error: AppError;
    };
  };
};

type SecondaryProcedures = {
  health: {
    kind: "query";
    input: null;
    output: string;
    error: never;
  };
};

function makeMockClient(label: string) {
  const fetchMock: FetchLike = async (url) => {
    const data = url.endsWith("/me") ? { id: 1, name: label } : `health:${label}`;
    return new Response(JSON.stringify({ type: "ok", data }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  };
  return createClient<PrimaryProcedures>({
    transport: httpTransport({ url: "http://test/rspc", fetch: fetchMock }),
  });
}

function CallUseRspc({ ctx }: { ctx: RspcContext<PrimaryProcedures> }) {
  ctx.useRspc();
  return null;
}

function CallUseRspcClient({ ctx }: { ctx: RspcContext<PrimaryProcedures> }) {
  ctx.useRspcClient();
  return null;
}

function Inspector({
  ctx,
  onInspect,
}: {
  ctx: RspcContext<PrimaryProcedures>;
  onInspect: (client: unknown, key: readonly unknown[]) => void;
}) {
  // oxlint-disable-next-line react/hooks -- test helper accepts a per-test context
  const client = ctx.useRspcClient();
  // oxlint-disable-next-line react/hooks -- test helper accepts a per-test context
  const rspc = ctx.useRspc();
  const key = rspc.me.queryKey();
  onInspect(client, key);
  return <span>{JSON.stringify(key)}</span>;
}

function UserBanner({ ctx }: { ctx: RspcContext<PrimaryProcedures> }) {
  // oxlint-disable-next-line react/hooks -- test helper accepts a per-test context
  const rspc = ctx.useRspc();
  const { data } = useQuery(rspc.me.queryOptions());
  return <div>{data ? `user:${data.name}` : "loading"}</div>;
}

function DualContextInspector({
  primary,
  secondary,
  onKeys,
}: {
  primary: RspcContext<PrimaryProcedures>;
  secondary: RspcContext<SecondaryProcedures>;
  onKeys: (primaryKey: readonly unknown[], secondaryKey: readonly unknown[]) => void;
}) {
  const p = primary.useRspc();
  const s = secondary.useRspc();
  onKeys(p.me.queryKey(), s.health.queryKey());
  return null;
}

describe("@rspc/tanstack-query/react", () => {
  it("throws clear errors when hooks are called outside <RspcProvider>", () => {
    const ctx = createRspcContext<PrimaryProcedures>();

    expect(() => renderToString(<CallUseRspc ctx={ctx} />)).toThrow(
      /useRspc must be used within an <RspcProvider>/,
    );
    expect(() => renderToString(<CallUseRspcClient ctx={ctx} />)).toThrow(
      /useRspcClient must be used within an <RspcProvider>/,
    );
  });

  it("provides client and query utils with default, custom, and empty baseKey", () => {
    const ctx = createRspcContext<PrimaryProcedures>();
    const { RspcProvider } = ctx;
    const client = makeMockClient("ada");
    let observedClient: unknown;
    let observedKey: readonly unknown[] | undefined;

    const record = (c: unknown, k: readonly unknown[]) => {
      observedClient = c;
      observedKey = k;
    };

    renderToString(
      <RspcProvider client={client}>
        <Inspector ctx={ctx} onInspect={record} />
      </RspcProvider>,
    );
    expect(observedClient).toBe(client);
    expect(observedKey).toEqual(["rspc", "me", { type: "query" }]);

    renderToString(
      <RspcProvider client={client} baseKey={["tenant-a"]}>
        <Inspector ctx={ctx} onInspect={record} />
      </RspcProvider>,
    );
    expect(observedKey).toEqual(["tenant-a", "me", { type: "query" }]);

    renderToString(
      <RspcProvider client={client} baseKey={[]}>
        <Inspector ctx={ctx} onInspect={record} />
      </RspcProvider>,
    );
    expect(observedKey).toEqual(["me", { type: "query" }]);
  });

  it("isolates concurrent per-request SSR prefetch + HydrationBoundary trees with distinct clients", async () => {
    const ctx = createRspcContext<PrimaryProcedures>();
    const { RspcProvider } = ctx;

    async function renderForTenant(name: string): Promise<string> {
      const client = makeMockClient(name);
      const serverRspc = createTanstackQueryUtils(client);
      const queryClient = new QueryClient();
      await queryClient.prefetchQuery(serverRspc.me.queryOptions());
      const state = dehydrate(queryClient);

      // Fresh client QueryClient hydrated from the server snapshot, matching Next.js App Router.
      const browserQueryClient = new QueryClient();
      return renderToString(
        <QueryClientProvider client={browserQueryClient}>
          <RspcProvider client={client}>
            <HydrationBoundary state={state}>
              <UserBanner ctx={ctx} />
            </HydrationBoundary>
          </RspcProvider>
        </QueryClientProvider>,
      );
    }

    const [htmlA, htmlB] = await Promise.all([renderForTenant("alice"), renderForTenant("bob")]);

    expect(htmlA).toContain("user:alice");
    expect(htmlA).not.toContain("bob");
    expect(htmlB).toContain("user:bob");
    expect(htmlB).not.toContain("alice");
  });

  it("supports multiple independent createRspcContext() routers in the same tree", () => {
    const primary = createRspcContext<PrimaryProcedures>();
    const secondary = createRspcContext<SecondaryProcedures>();

    const primaryClient = makeMockClient("p");
    const secondaryClient = createClient<SecondaryProcedures>({
      transport: httpTransport({
        url: "http://secondary/rspc",
        fetch: async () =>
          new Response(JSON.stringify({ type: "ok", data: "ok" }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
      }),
    });

    let primaryKey: readonly unknown[] | undefined;
    let secondaryKey: readonly unknown[] | undefined;

    renderToString(
      <primary.RspcProvider client={primaryClient} baseKey={["primary"]}>
        <secondary.RspcProvider client={secondaryClient} baseKey={["secondary"]}>
          <DualContextInspector
            primary={primary}
            secondary={secondary}
            onKeys={(pKey, sKey) => {
              primaryKey = pKey;
              secondaryKey = sKey;
            }}
          />
        </secondary.RspcProvider>
      </primary.RspcProvider>,
    );

    expect(primaryKey).toEqual(["primary", "me", { type: "query" }]);
    expect(secondaryKey).toEqual(["secondary", "health", { type: "query" }]);
  });

  it("emits 'use client' once at line 1 of dist/react.js, keeps dist/index.js free of React, and omits CJS outputs", () => {
    const distDir = resolve(import.meta.dirname, "../dist");
    const reactContent = readFileSync(resolve(distDir, "react.js"), "utf8");
    expect(reactContent.startsWith('"use client";\n')).toBe(true);
    expect(reactContent.match(/use client/g)).toHaveLength(1);

    const indexContent = readFileSync(resolve(distDir, "index.js"), "utf8");
    expect(indexContent).not.toContain("use client");
    expect(indexContent).not.toMatch(/from\s+["']react["']|require\(["']react["']\)/);

    expect(existsSync(resolve(distDir, "react.cjs"))).toBe(false);
    expect(existsSync(resolve(distDir, "index.cjs"))).toBe(false);
  });

  it("renders useChangeFeed safely on the server with idle status and zero network calls", () => {
    type SsrFeedProcedures = {
      me: PrimaryProcedures["me"];
      changes: {
        kind: "subscription";
        input: null;
        output: ChangeFeedEvent;
        error: never;
        resumable: true;
      };
    };
    let fetched = 0;
    const client = createClient<SsrFeedProcedures>({
      transport: httpTransport({
        url: "http://test/rspc",
        subscriptions: subscriptions(),
        fetch: async () => {
          fetched++;
          return new Response(JSON.stringify({ type: "ok", data: { id: 1, name: "ssr" } }));
        },
      }),
    });
    const utils = createTanstackQueryUtils(client, { freshness: freshness() });
    const qc = new QueryClient();

    function StatusBadge() {
      const feed = useChangeFeed(utils.changes);
      return <span>{`feed:${feed.status}:${feed.failureCount}`}</span>;
    }

    const html = renderToString(
      <QueryClientProvider client={qc}>
        <StatusBadge />
      </QueryClientProvider>,
    );
    expect(html).toContain("feed:idle:0");
    expect(fetched).toBe(0);
  });
});

// Compile-time type checks for React context hooks + TanStack Query v5 hooks.
function useContextTypeChecks() {
  const { useRspc, useRspcClient } = createRspcContext<PrimaryProcedures>();
  // oxlint-disable-next-line react/hooks -- compile-time-only type assertion
  const rspc = useRspc();
  // oxlint-disable-next-line react/hooks -- compile-time-only type assertion
  const client = useRspcClient();

  const q = useQuery(rspc.me.queryOptions());
  expectTypeOf(q.data).toEqualTypeOf<User | undefined>();
  expectTypeOf(q.error).toEqualTypeOf<RspcError<AppError> | null>();

  const sq = useSuspenseQuery(rspc.me.queryOptions());
  expectTypeOf(sq.data).toEqualTypeOf<User>();
  expectTypeOf(sq.error).toEqualTypeOf<RspcError<AppError> | null>();

  const m = useMutation(rspc.users.create.mutationOptions());
  expectTypeOf(m.data).toEqualTypeOf<User | undefined>();
  expectTypeOf(m.error).toEqualTypeOf<RspcMutationError<AppError> | null>();

  expectTypeOf(client.me.query).returns.toEqualTypeOf<Promise<User>>();
}

describe("@rspc/tanstack-query/react type checks", () => {
  it("preserves full input, output, and error inference through context hooks", () => {
    expect(typeof useContextTypeChecks).toBe("function");
  });
});
