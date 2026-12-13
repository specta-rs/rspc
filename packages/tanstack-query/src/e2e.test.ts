import {
	contextHeader,
	createClient,
	httpTransport,
	isRspcError,
	RspcError,
	RspcMiddlewareError,
} from "@rspc/client";
import { MutationObserver, QueryClient } from "@tanstack/query-core";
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

const server = setupE2eServer();

describe("E2E: @rspc/tanstack-query + QueryClient against real rspc-axum server", () => {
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
		expect(queryClient.getQueryData(rspc.whoami.queryKey())).toBe(
			"Bearer tq-token",
		);
		const whoami = await queryClient.fetchQuery(rspc.whoami.queryOptions());
		expect(whoami).toBe("Bearer tq-token");

		const user = await queryClient.fetchQuery(
			rspc.users.get.queryOptions({ input: 11 }),
		);
		expect(user).toEqual({ id: 11, name: "user-11" });
		expect(
			queryClient.getQueryData(rspc.users.get.queryKey({ input: 11 })),
		).toEqual(user);

		// MutationObserver + typed domain error
		const mut = new MutationObserver(
			queryClient,
			rspc.users.create.mutationOptions(),
		);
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
		expect(
			queryClient.getQueryData(
				rspc.events.ticks.streamedQueryKey({ input: 4 }),
			),
		).toEqual([0, 1, 2, 3]);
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

		const mut = new MutationObserver(
			queryClient,
			rspc.ctx.update.mutationOptions(),
		);
		expect(
			await mut.mutate({ input: { name: "Ada" }, context: { auth: alice } }),
		).toBe("alice:Ada");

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
