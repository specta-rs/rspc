/// <reference types="node" />
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { resolve } from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { createClient, httpTransport, isRspcError, RspcError } from "./index";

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
	"space key": {
		kind: "query";
		input: null;
		output: string;
		error: AppError;
	};
	panic: {
		kind: "query";
		input: null;
		output: null;
		error: AppError;
	};
	missing: {
		kind: "query";
		input: null;
		output: null;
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
		error: {
			kind: "subscription";
			input: null;
			output: number;
			error: AppError;
		};
		panic: {
			kind: "subscription";
			input: null;
			output: number;
			error: AppError;
		};
		idle: {
			kind: "subscription";
			input: null;
			output: number;
			error: AppError;
		};
		droppedCount: {
			kind: "query";
			input: null;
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
	// Keep stdin piped so closing it (or parent exit) signals e2e_server to exit cleanly.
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

describe("E2E: @rspc/client against real rspc-axum server", () => {
	it("executes GET/POST queries, percent-encoded keys, async headers, and mutations", async () => {
		const client = createClient<E2eProcedures>({
			transport: httpTransport({
				url: baseUrl,
				headers: async () => ({ Authorization: "Bearer secret-jwt" }),
			}),
		});

		expect(await client.whoami.query()).toBe("Bearer secret-jwt");
		expect(await client["space key"].query()).toBe("spaced-ok");
		expect(await client.users.get.query(42)).toEqual({
			id: 42,
			name: "user-42",
		});
		expect(await client.users.get.query(7, { method: "POST" })).toEqual({
			id: 7,
			name: "user-7",
		});
		expect(await client.users.create.mutate({ name: "Ada" })).toEqual({
			id: 7,
			name: "Ada",
		});
	});

	it("surfaces domain errors (422), 404 NotFound, 400 BadInput, and 500 Internal without leaks", async () => {
		const client = createClient<E2eProcedures>({
			transport: httpTransport({ url: baseUrl }),
		});

		// 422 domain error
		try {
			await client.users.create.mutate({ name: "" });
			expect.unreachable("should throw domain error");
		} catch (err) {
			expect(err).toBeInstanceOf(RspcError);
			if (isRspcError<AppError>(err) && err.kind === "domain") {
				expect(err.status).toBe(422);
				expect(err.error).toEqual({ code: "EmptyName" });
			} else {
				expect.unreachable("expected domain error");
			}
		}

		// 404 NotFound
		try {
			await client.missing.query();
			expect.unreachable("should throw NotFound");
		} catch (err) {
			if (err instanceof RspcError && err.kind === "framework") {
				expect(err.status).toBe(404);
				expect(err.code).toBe("NotFound");
			} else {
				expect.unreachable("expected framework error");
			}
		}

		// 400 BadInput (runtime wrong type)
		try {
			await (client.users.get.query as any)("not-a-number");
			expect.unreachable("should throw BadInput");
		} catch (err) {
			if (err instanceof RspcError && err.kind === "framework") {
				expect(err.status).toBe(400);
				expect(err.code).toBe("BadInput");
			} else {
				expect.unreachable("expected framework error");
			}
		}

		// 500 Internal (panic never leaks)
		try {
			await client.panic.query();
			expect.unreachable("should throw Internal");
		} catch (err) {
			if (err instanceof RspcError && err.kind === "framework") {
				expect(err.status).toBe(500);
				expect(err.code).toBe("Internal");
				expect(err.message).not.toContain("SECRET_UNARY_PANIC");
			} else {
				expect.unreachable("expected framework error");
			}
		}
	});

	it("rejects immediately without hanging when a unary query hits a subscription endpoint (B2 / CLIENT-03)", async () => {
		const client = createClient<E2eProcedures>({
			transport: httpTransport({ url: baseUrl }),
		});

		const beforeDrops = await client.events.droppedCount.query();
		try {
			await (client.events.idle as any).query();
			expect.unreachable("unary call to subscription must reject");
		} catch (err) {
			expect(err instanceof RspcError && err.kind === "transport").toBe(true);
			if (err instanceof RspcError && err.kind === "transport") {
				expect(err.status).toBe(200);
			}
		}

		const deadline = Date.now() + 2_000;
		let afterDrops = beforeDrops;
		while (Date.now() < deadline) {
			afterDrops = await client.events.droppedCount.query();
			if (afterDrops >= beforeDrops + 1) break;
			await new Promise((r) => setTimeout(r, 40));
		}
		expect(afterDrops).toBe(beforeDrops + 1);
	});

	it("streams SSE subscriptions over GET and POST, handles terminal errors/panics, and drops idle stream on unsubscribe", async () => {
		const client = createClient<E2eProcedures>({
			transport: httpTransport({ url: baseUrl }),
		});

		// GET subscription
		const getItems: number[] = [];
		await new Promise<void>((resolve, reject) => {
			client.events.ticks.subscribe(3, {
				onData: (n) => getItems.push(n),
				onComplete: () => resolve(),
				onError: (e) => reject(e),
			});
		});
		expect(getItems).toEqual([0, 1, 2]);

		// POST subscription
		const postItems: number[] = [];
		await new Promise<void>((resolve, reject) => {
			client.events.ticks.subscribe(2, {
				method: "POST",
				onData: (n) => postItems.push(n),
				onComplete: () => resolve(),
				onError: (e) => reject(e),
			});
		});
		expect(postItems).toEqual([0, 1]);

		// Pre-stream 400 BadInput on subscription (RES-03 / CLIENT-03)
		const badInputErr = await new Promise<unknown>((resolve) => {
			(client.events.ticks.subscribe as any)("bad", {
				onError: (e: unknown) => resolve(e),
			});
		});
		expect(
			badInputErr instanceof RspcError && badInputErr.kind === "framework",
		).toBe(true);
		if (badInputErr instanceof RspcError && badInputErr.kind === "framework") {
			expect(badInputErr.status).toBe(400);
			expect(badInputErr.code).toBe("BadInput");
		}

		// Mid-stream domain error (SSE-05)
		const errItems: number[] = [];
		const midErr = await new Promise<unknown>((resolve) => {
			client.events.error.subscribe(undefined, {
				onData: (n) => errItems.push(n),
				onError: (e) => resolve(e),
				onComplete: () => resolve("unexpected-complete"),
			});
		});
		expect(errItems).toEqual([1]);
		expect(isRspcError<AppError>(midErr) && midErr.kind === "domain").toBe(
			true,
		);
		if (isRspcError<AppError>(midErr) && midErr.kind === "domain") {
			expect(midErr.error).toEqual({
				code: "MidStream",
				detail: { reason: "boom" },
			});
		}

		// Mid-stream panic (SSE-06)
		const panicItems: number[] = [];
		const panicErr = await new Promise<unknown>((resolve) => {
			client.events.panic.subscribe(undefined, {
				onData: (n) => panicItems.push(n),
				onError: (e) => resolve(e),
				onComplete: () => resolve("unexpected-complete"),
			});
		});
		expect(panicItems).toEqual([42]);
		expect(panicErr instanceof RspcError && panicErr.kind === "framework").toBe(
			true,
		);
		if (panicErr instanceof RspcError && panicErr.kind === "framework") {
			expect(panicErr.code).toBe("Internal");
			expect(panicErr.message).not.toContain("SECRET_E2E_PANIC");
		}

		// Unsubscribe cancels TCP stream and drops Rust IdleDropStream (CANCEL-01 / CANCEL-02)
		const beforeDrops = await client.events.droppedCount.query();
		await new Promise<void>((resolve, reject) => {
			const sub = client.events.idle.subscribe(undefined, {
				onStarted: () => {
					sub.unsubscribe();
					resolve();
				},
				onError: (e) => reject(e),
			});
		});

		const deadline = Date.now() + 2_000;
		let afterDrops = beforeDrops;
		while (Date.now() < deadline) {
			afterDrops = await client.events.droppedCount.query();
			if (afterDrops >= beforeDrops + 1) break;
			await new Promise((r) => setTimeout(r, 40));
		}
		expect(afterDrops).toBe(beforeDrops + 1);
	});
});
