/// <reference types="node" />
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { resolve } from "node:path";
import { createClient, httpTransport, RspcError } from "@rspc/client";
import { MutationObserver, QueryClient } from "@tanstack/query-core";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { createTanstackQueryUtils } from "./index";

type AppError =
	| { code: "EmptyName" }
	| { code: "MidStream"; detail: { reason: string } };

type E2eProcedures = {
	whoami: {
		kind: "query";
		input: null;
		output: string | null;
		error: AppError;
	};
	users: {
		get: {
			kind: "query";
			input: number;
			output: { id: number; name: string };
			error: AppError;
		};
		create: {
			kind: "mutation";
			input: { name: string };
			output: { id: number; name: string };
			error: AppError;
		};
	};
	events: {
		ticks: {
			kind: "subscription";
			input: number;
			output: number;
			error: AppError;
		};
	};
};

const repoRoot = resolve(import.meta.dirname, "../../..");
let serverProc: ChildProcess | undefined;
let baseUrl = "";

function resolveTargetDir(): string {
	if (process.env.CARGO_TARGET_DIR) {
		return resolve(repoRoot, process.env.CARGO_TARGET_DIR);
	}
	const raw = execFileSync(
		"cargo",
		["metadata", "--format-version", "1", "--no-deps"],
		{ cwd: repoRoot, encoding: "utf8" },
	);
	const parsed = JSON.parse(raw) as { target_directory: string };
	return parsed.target_directory;
}

beforeAll(async () => {
	execFileSync(
		"cargo",
		["build", "-p", "rspc-axum", "--example", "e2e_server"],
		{
			cwd: repoRoot,
			stdio: "inherit",
		},
	);

	const ext = process.platform === "win32" ? ".exe" : "";
	const bin = resolve(resolveTargetDir(), `debug/examples/e2e_server${ext}`);
	serverProc = spawn(bin, [], {
		cwd: repoRoot,
		stdio: ["pipe", "pipe", "inherit"],
	});

	baseUrl = await new Promise<string>((resolveUrl, rejectUrl) => {
		let buf = "";
		const timer = setTimeout(
			() => rejectUrl(new Error("timed out waiting for e2e_server")),
			10_000,
		);
		serverProc!.stdout!.on("data", (chunk: Buffer) => {
			buf += chunk.toString("utf8");
			const nl = buf.indexOf("\n");
			if (nl !== -1) {
				clearTimeout(timer);
				resolveUrl(buf.slice(0, nl).trim());
			}
		});
		serverProc!.once("exit", (code) => {
			clearTimeout(timer);
			rejectUrl(new Error(`e2e_server exited early with code ${code}`));
		});
	});
}, 180_000);

afterAll(() => {
	serverProc?.stdin?.end();
	serverProc?.kill("SIGTERM");
	serverProc = undefined;
});

describe("E2E: @rspc/tanstack-query + QueryClient against real rspc-axum server", () => {
	it("runs queryOptions, mutationOptions, domain errors, and subscribe against real Rust server", async () => {
		const client = createClient<E2eProcedures>({
			transport: httpTransport({
				url: baseUrl,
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

		const user = await queryClient.fetchQuery(rspc.users.get.queryOptions(11));
		expect(user).toEqual({ id: 11, name: "user-11" });
		expect(queryClient.getQueryData(rspc.users.get.queryKey(11))).toEqual(user);

		// MutationObserver + typed domain error
		const mut = new MutationObserver(
			queryClient,
			rspc.users.create.mutationOptions(),
		);
		expect(await mut.mutate({ name: "Grace" })).toEqual({
			id: 7,
			name: "Grace",
		});

		try {
			await mut.mutate({ name: "" });
			expect.unreachable("should fail with domain error");
		} catch (err) {
			expect(err instanceof RspcError && err.kind === "domain").toBe(true);
		}

		// Subscription via utils
		const ticks: number[] = [];
		await new Promise<void>((resolve, reject) => {
			rspc.events.ticks.subscribe(3, {
				onData: (n) => ticks.push(n),
				onComplete: () => resolve(),
				onError: (e) => reject(e),
			});
		});
		expect(ticks).toEqual([0, 1, 2]);

		// Streamed subscription via TanStack Query `experimental_streamedQuery`
		const streamed = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions(4),
		);
		expect(streamed).toEqual([0, 1, 2, 3]);
		expect(
			queryClient.getQueryData(rspc.events.ticks.streamedQueryKey(4)),
		).toEqual([0, 1, 2, 3]);
	});
});
