import { describe, expect, expectTypeOf, it, vi } from "vitest";
import {
	manifest,
	type Procedures,
	request,
	response,
} from "../test/operations";
import {
	type ContextHeaderValue,
	clientRuntime,
	contextHeader,
	createClient,
	type FetchLike,
	type HttpTransportOptions,
	httpTransport,
	isRspcError,
	RspcDomainError,
	RspcError,
	RspcFrameworkError,
	RspcMiddlewareError,
	RspcTransportError,
} from "./index";

type AppError =
	{ code: "NotFound"; detail: { id: number } } | { code: "EmptyName" };

type Route<Kind, Input, Output> = {
	kind: Kind;
	input: Input;
	output: Output;
	error: AppError;
};

type TestProcedures = {
	search: Route<"query", string, string>;
	version: Route<"query", null, string>;
	"space key": Route<"query", null, string>;
	users: {
		get: Route<
			"query",
			{ id: number } | null,
			{ id: number; name: string } | null
		>;
		create: Route<"mutation", { name: string }, { id: number; name: string }>;
	};
	events: {
		ticks: Route<"subscription", number, string>;
		ping: Route<"subscription", null, string>;
	};
};

function testClient(options: Omit<HttpTransportOptions, "url">) {
	return createClient<TestProcedures>({
		transport: httpTransport({ url: "/rspc", ...options }),
	});
}

function jsonResponse(body: unknown, status = 200): Response {
	return new Response(typeof body === "string" ? body : JSON.stringify(body), {
		status,
		headers: { "Content-Type": "application/json" },
	});
}

function sseResponse(
	chunks: Uint8Array[],
	options?: {
		status?: number;
		contentType?: string;
		onCancel?: () => void;
		onPull?: (index: number) => void | Promise<void>;
	},
): Response {
	let idx = 0;
	const stream = new ReadableStream<Uint8Array>({
		async pull(controller) {
			if (idx < chunks.length) {
				await options?.onPull?.(idx);
				controller.enqueue(chunks[idx++]!);
			} else {
				controller.close();
			}
		},
		cancel() {
			options?.onCancel?.();
		},
	});

	return new Response(stream, {
		status: options?.status ?? 200,
		headers: {
			"Content-Type": options?.contentType ?? "text/event-stream",
		},
	});
}

function splitOneByteAtATime(text: string): Uint8Array[] {
	const bytes = new TextEncoder().encode(text);
	const out: Uint8Array[] = [];
	for (let i = 0; i < bytes.length; i++) {
		out.push(bytes.subarray(i, i + 1));
	}
	return out;
}

describe("CLIENT-01: URL construction, methods, inputs, headers", () => {
	it("omits ?input= on GET for null/undefined and encodes JSON otherwise", async () => {
		const calls: Array<{ url: string; init: RequestInit | undefined }> = [];
		const mockFetch: FetchLike = async (input, init) => {
			calls.push({ url: String(input), init });
			return jsonResponse({ type: "ok", data: "ok" });
		};

		const client = createClient<TestProcedures>({
			transport: httpTransport({
				url: "https://api.example.com/rspc/",
				fetch: mockFetch,
			}),
		});

		await client.version.query();
		await client.version.query(null);
		await client["space key"].query();
		await client.users.get.query({ id: 42 });

		expect(calls[0]!.url).toBe("https://api.example.com/rspc/version");
		expect(calls[0]!.init?.method).toBe("GET");
		expect(calls[1]!.url).toBe("https://api.example.com/rspc/version");
		expect(calls[2]!.url).toBe("https://api.example.com/rspc/space%20key");
		expect(calls[3]!.url).toBe(
			`https://api.example.com/rspc/users.get?input=${encodeURIComponent('{"id":42}')}`,
		);
	});

	it("sends POST with Content-Type: application/json and JSON body for mutations and POST queries", async () => {
		const calls: Array<{
			url: string;
			method?: string;
			ct: string | null;
			body: unknown;
		}> = [];
		const mockFetch: FetchLike = async (input, init) => {
			const headers = new Headers(init?.headers);
			calls.push({
				url: String(input),
				method: init?.method,
				ct: headers.get("content-type"),
				body: init?.body,
			});
			return jsonResponse({ type: "ok", data: { id: 1, name: "Ada" } });
		};

		const client = testClient({
			fetch: mockFetch,
			headers: async () => ({ Authorization: "Bearer tok" }),
		});

		await client.users.create.mutate({ name: "Ada" });
		await client.version.query(undefined, { method: "POST" });

		expect(calls[0]).toEqual({
			url: "/rspc/users.create",
			method: "POST",
			ct: "application/json",
			body: '{"input":{"name":"Ada"}}',
		});
		expect(calls[1]).toEqual({
			url: "/rspc/version",
			method: "POST",
			ct: "application/json",
			body: '{"input":null}',
		});
	});

	it("merges async transport headers with per-call headers and forces application/json on POST", async () => {
		let seenHeaders: Headers | undefined;
		const mockFetch: FetchLike = async (_input, init) => {
			seenHeaders = new Headers(init?.headers);
			return jsonResponse({ type: "ok", data: { id: 1, name: "Ada" } });
		};

		const client = testClient({
			fetch: mockFetch,
			headers: async () => ({
				"X-Shared": "from-transport",
				"X-Override": "old",
				"Content-Type": "text/plain",
			}),
		});

		await client.users.create.mutate(
			{ name: "Ada" },
			{ headers: { "X-Override": "new", "X-Call": "yes" } },
		);

		expect(seenHeaders?.get("x-shared")).toBe("from-transport");
		expect(seenHeaders?.get("x-override")).toBe("new");
		expect(seenHeaders?.get("x-call")).toBe("yes");
		expect(seenHeaders?.get("content-type")).toBe("application/json");
	});
});

describe("CLIENT-04 / CLIENT-05 / CLIENT-06: Error discrimination and envelope validation", () => {
	it("throws RspcDomainError on error envelope regardless of HTTP status", async () => {
		const mockFetch: FetchLike = async () =>
			jsonResponse({ type: "error", error: { code: "EmptyName" } }, 422);

		const client = testClient({ fetch: mockFetch });

		await expect(client.users.create.mutate({ name: "" })).rejects.toSatisfy(
			(err: unknown) => {
				expect(err).toBeInstanceOf(Error);
				expect(err).toBeInstanceOf(RspcError);
				expect(err).toBeInstanceOf(RspcDomainError);
				expect(isRspcError(err)).toBe(true);
				if (isRspcError<AppError>(err) && err.kind === "domain") {
					expect(err.error).toEqual({ code: "EmptyName" });
					expect(err.status).toBe(422);
					return true;
				}
				return false;
			},
		);
	});

	it("throws RspcFrameworkError and preserves unknown future codes (CLIENT-06)", async () => {
		const mockFetch: FetchLike = async () =>
			jsonResponse(
				{ type: "failure", code: "RateLimited", message: "slow down" },
				429,
			);

		const client = testClient({ fetch: mockFetch });

		try {
			await client.version.query();
			expect.unreachable("should have thrown");
		} catch (err) {
			expect(err).toBeInstanceOf(RspcError);
			expect(err).toBeInstanceOf(RspcFrameworkError);
			if (isRspcError(err) && err.kind === "framework") {
				expect(err.code).toBe("RateLimited");
				expect(err.message).toBe("slow down");
				expect(err.status).toBe(429);
			} else {
				expect.unreachable("expected framework error");
			}
		}
	});

	it("throws RspcTransportError for HTML proxy pages, invalid envelopes, done outside stream, and fetch rejection", async () => {
		const badBodies: Array<{ body: string; status: number }> = [
			{ body: "<html>502 Bad Gateway</html>", status: 502 },
			{ body: "null", status: 200 },
			{ body: '{"input":null}', status: 200 },
			{ body: "[]", status: 200 },
			{ body: '{"type":"ok"}', status: 200 },
			{ body: '{"type":"error"}', status: 422 },
			{ body: '{"type":"failure","code":"Internal"}', status: 500 },
			{ body: '{"type":"done"}', status: 200 },
			{ body: '{"type":"mystery"}', status: 200 },
		];

		for (const { body, status } of badBodies) {
			const client = testClient({
				fetch: async () => new Response(body, { status }),
			});

			try {
				await client.version.query();
				expect.unreachable(`body ${body} should fail`);
			} catch (err) {
				expect(err).toBeInstanceOf(RspcTransportError);
				if (isRspcError(err) && err.kind === "transport") {
					expect(err.status).toBe(status);
				} else {
					expect.unreachable("expected transport error");
				}
			}
		}

		const networkErr = new TypeError("Failed to fetch");
		const netClient = createClient<TestProcedures>({
			transport: httpTransport({
				url: "/rspc",
				fetch: async () => {
					throw networkErr;
				},
			}),
		});

		try {
			await netClient.version.query();
			expect.unreachable("should reject");
		} catch (err) {
			expect(err).toBeInstanceOf(RspcTransportError);
			if (isRspcError(err) && err.kind === "transport") {
				expect(err.cause).toBe(networkErr);
				expect(err.status).toBeUndefined();
			}
		}
	});

	it("follows CLIENT-05: envelope decides kind even with mismatched HTTP status", async () => {
		const client = testClient({
			fetch: async () => jsonResponse({ type: "ok", data: "weird-500" }, 500),
		});
		expect(await client.version.query()).toBe("weird-500");
	});
});

describe("CLIENT-02 / CLIENT-03 / CLIENT-08 / CLIENT-09 / CLIENT-10: SSE subscriptions", () => {
	it("parses 1-byte-split UTF-8 SSE frames, ignores comments/event/id/retry, and cancels reader on done", async () => {
		let canceled = false;
		const wire = [
			": keepalive\n\n",
			'event: custom\nid: 99\nretry: 5000\ndata: {"type":"ok","data":"hello 🚀 世界"}\n\n',
			'data: {"type":"ok","data":"second"}\n\n',
			'data: {"type":"done"}\n\n',
			'data: {"type":"ok","data":"TRAILING_MUST_BE_IGNORED"}\n\n',
		].join("");

		const fetchMock = vi.fn<FetchLike>(async () =>
			sseResponse(splitOneByteAtATime(wire), {
				contentType: "text/event-stream; charset=utf-8",
				onCancel: () => {
					canceled = true;
				},
			}),
		);

		const client = testClient({ fetch: fetchMock });

		const received: string[] = [];
		let started = 0;
		let completed = 0;
		let errorSeen: unknown = null;

		await new Promise<void>((resolve) => {
			client.events.ping.subscribe(undefined, {
				onStarted: () => {
					started++;
				},
				onData: (val) => {
					received.push(val);
				},
				onError: (err) => {
					errorSeen = err;
					resolve();
				},
				onComplete: () => {
					completed++;
					resolve();
				},
			});
		});

		expect(fetchMock).toHaveBeenCalledTimes(1);
		expect(started).toBe(1);
		expect(completed).toBe(1);
		expect(errorSeen).toBeNull();
		expect(received).toEqual(["hello 🚀 世界", "second"]);
		expect(canceled).toBe(true);
	});

	it("stops immediately when unsubscribe() is called synchronously inside onData with multiple frames in one chunk (CLIENT-08)", async () => {
		let canceled = false;
		const singleChunk = new TextEncoder().encode(
			'data: {"type":"ok","data":"first"}\n\n' +
				'data: {"type":"ok","data":"second"}\n\n' +
				'data: {"type":"done"}\n\n',
		);

		const client = testClient({
			fetch: async () =>
				sseResponse([singleChunk], {
					onCancel: () => {
						canceled = true;
					},
				}),
		});

		const received: string[] = [];
		let completed = false;
		let errored = false;

		await new Promise<void>((resolve) => {
			const sub = client.events.ping.subscribe(undefined, {
				onData(val) {
					received.push(val);
					sub.unsubscribe();
					queueMicrotask(resolve);
				},
				onComplete() {
					completed = true;
				},
				onError() {
					errored = true;
				},
			});
		});

		expect(received).toEqual(["first"]);
		expect(completed).toBe(false);
		expect(errored).toBe(false);
		expect(canceled).toBe(true);
	});

	it("reports SSE truncation (EOF without terminal frame) as RspcTransportError and never reconnects (SSE-08, CLIENT-10)", async () => {
		const fetchMock = vi.fn<FetchLike>(async () =>
			sseResponse([
				new TextEncoder().encode('data: {"type":"ok","data":"partial"}\n\n'),
			]),
		);

		const client = testClient({ fetch: fetchMock });

		const received: string[] = [];
		const err = await new Promise<unknown>((resolve) => {
			client.events.ping.subscribe(undefined, {
				onData: (v) => received.push(v),
				onError: (e) => resolve(e),
				onComplete: () => resolve("unexpected-complete"),
			});
		});

		expect(fetchMock).toHaveBeenCalledTimes(1);
		expect(received).toEqual(["partial"]);
		expect(err).toBeInstanceOf(RspcTransportError);
		if (isRspcError(err) && err.kind === "transport") {
			expect(err.reconnectable).toBe(true);
			expect(err.status).toBe(200);
		}
	});

	it("handles pre-stream non-SSE error/failure/HTML responses on subscriptions (CLIENT-03 / RES-03)", async () => {
		const cases: Array<{
			res: () => Response;
			kind: "framework" | "transport";
		}> = [
			{
				res: () =>
					jsonResponse(
						{ type: "failure", code: "BadInput", message: "bad" },
						400,
					),
				kind: "framework",
			},
			{
				res: () => new Response("<html>503</html>", { status: 503 }),
				kind: "transport",
			},
			{
				res: () => jsonResponse({ type: "ok", data: "wrong-ct" }, 200),
				kind: "transport",
			},
		];

		for (const c of cases) {
			const client = testClient({ fetch: async () => c.res() });
			let started = false;
			const err = await new Promise<unknown>((resolve) => {
				client.events.ticks.subscribe(1, {
					onStarted: () => {
						started = true;
					},
					onError: (e) => resolve(e),
				});
			});
			expect(started).toBe(false);
			expect(isRspcError(err) && err.kind === c.kind).toBe(true);
		}
	});
});

describe("CLIENT-07: AbortSignal semantics", () => {
	it("rethrows the exact abort reason on unary calls without wrapping in RspcError", async () => {
		const ac = new AbortController();
		const customReason = { tag: "MY_CUSTOM_ABORT" };

		const mockFetch: FetchLike = async (_url, init) => {
			expect(init?.signal).toBe(ac.signal);
			ac.abort(customReason);
			throw init?.signal?.reason;
		};

		const client = testClient({ fetch: mockFetch });

		try {
			await client.version.query(undefined, { signal: ac.signal });
			expect.unreachable("should have rejected");
		} catch (err) {
			expect(err).toBe(customReason);
			expect(isRspcError(err)).toBe(false);
		}
	});

	it("delivers nothing and does not call fetch when subscription signal is already aborted", () => {
		const ac = new AbortController();
		ac.abort();
		const fetchMock = vi.fn<FetchLike>();

		const client = testClient({ fetch: fetchMock });

		const onStarted = vi.fn();
		const onData = vi.fn();
		const onError = vi.fn();
		const onComplete = vi.fn();

		client.events.ping.subscribe(undefined, {
			signal: ac.signal,
			onStarted,
			onData,
			onError,
			onComplete,
		});

		expect(fetchMock).not.toHaveBeenCalled();
		expect(onStarted).not.toHaveBeenCalled();
		expect(onData).not.toHaveBeenCalled();
		expect(onError).not.toHaveBeenCalled();
		expect(onComplete).not.toHaveBeenCalled();
	});

	it("cancels reader and delivers nothing further when subscription signal aborts mid-stream", async () => {
		const ac = new AbortController();
		let canceled = false;
		let releaseSecond: (() => void) | undefined;

		const client = testClient({
			fetch: async () =>
				sseResponse(
					[
						new TextEncoder().encode('data: {"type":"ok","data":"one"}\n\n'),
						new TextEncoder().encode('data: {"type":"ok","data":"two"}\n\n'),
					],
					{
						onPull: async (idx) => {
							if (idx === 1) {
								await new Promise<void>((r) => {
									releaseSecond = r;
								});
							}
						},
						onCancel: () => {
							canceled = true;
							releaseSecond?.();
						},
					},
				),
		});

		const received: string[] = [];
		const onError = vi.fn();
		const onComplete = vi.fn();

		await new Promise<void>((resolve) => {
			client.events.ping.subscribe(undefined, {
				signal: ac.signal,
				onData(val) {
					received.push(val);
					ac.abort();
					setTimeout(resolve, 20);
				},
				onError,
				onComplete,
			});
		});

		expect(received).toEqual(["one"]);
		expect(canceled).toBe(true);
		expect(onError).not.toHaveBeenCalled();
		expect(onComplete).not.toHaveBeenCalled();
	});
});

describe("CLIENT-11 & Proxy hygiene", () => {
	it("looks up globalThis.fetch dynamically on each call", async () => {
		const origFetch = globalThis.fetch;
		try {
			const client = createClient<TestProcedures>({
				transport: httpTransport({ url: "http://example.test/rspc" }),
			});

			globalThis.fetch = (async () =>
				jsonResponse({ type: "ok", data: "v1" })) as typeof fetch;
			expect(await client.version.query()).toBe("v1");

			globalThis.fetch = (async () =>
				jsonResponse({ type: "ok", data: "v2" })) as typeof fetch;
			expect(await client.version.query()).toBe("v2");
		} finally {
			globalThis.fetch = origFetch;
		}
	});

	it("keeps proxy paths immutable across detached method reuse and does not trap Promise.resolve", async () => {
		const seen: string[] = [];
		const client = testClient({
			fetch: async (url) => {
				seen.push(String(url));
				return jsonResponse({ type: "ok", data: "ok" });
			},
		});

		// Must not hang when returned from an async function (`client.then` is undefined).
		const awaitedClient = await Promise.resolve(client);
		expect(awaitedClient).toBe(client);

		// Reusing a detached procedure method must not mutate its path array.
		const getVersion = client.version.query;
		await getVersion();
		await getVersion();
		expect(seen).toEqual(["/rspc/version", "/rspc/version"]);
	});
});

describe("Audit regressions: B2, I1–I8, and edge cases", () => {
	it("B2: unary call rejects immediately on text/event-stream and cancels body", async () => {
		let canceled = false;
		const client = testClient({
			fetch: async () =>
				sseResponse([new TextEncoder().encode(": keepalive\n\n")], {
					onCancel: () => {
						canceled = true;
					},
				}),
		});

		try {
			await client.version.query();
			expect.unreachable("should reject");
		} catch (err) {
			// I1: `instanceof RspcError` narrows directly to the union!
			if (err instanceof RspcError && err.kind === "transport") {
				expect(err.status).toBe(200);
			} else {
				expect.unreachable("expected RspcTransportError");
			}
		}
		expect(canceled).toBe(true);
	});

	it("I1 & I5: instanceof RspcError narrows union, works via global brand symbol, and omits cause when unset", () => {
		const errNoCause = new RspcTransportError("no cause", { status: 502 });
		expect("cause" in errNoCause).toBe(false);
		expect(Object.keys(errNoCause)).not.toContain("name");

		const errWithCause = new RspcTransportError("with cause", {
			cause: new Error("boom"),
		});
		expect("cause" in errWithCause).toBe(true);

		// Simulate an error created in another module realm (ESM vs CJS) with the same brand symbol.
		const foreignError = Object.assign(new Error("from cjs"), {
			[Symbol.for("rspc.error")]: true,
			kind: "framework",
			code: "NotFound",
			status: 404,
		});
		expect(isRspcError(foreignError)).toBe(true);
		expect(foreignError instanceof RspcError).toBe(true);
		expect(foreignError instanceof RspcFrameworkError).toBe(true);
		expect(foreignError instanceof RspcDomainError).toBe(false);
		expect(foreignError instanceof RspcTransportError).toBe(false);

		const unknownErr: unknown = new RspcFrameworkError("BadInput", "bad", 400);
		if (unknownErr instanceof RspcError) {
			if (unknownErr.kind === "framework") {
				expect(unknownErr.code).toBe("BadInput");
				expect(unknownErr.status).toBe(400);
			} else {
				expect.unreachable("expected framework");
			}
		}
	});

	it("I2: procedures with input: any accept arbitrary values", async () => {
		type AnyProcs = {
			dynamic: {
				kind: "query";
				input: any;
				output: string;
				error: null;
			};
			dynSub: {
				kind: "subscription";
				input: any;
				output: string;
				error: null;
			};
		};

		const urls: string[] = [];
		const client = createClient<AnyProcs>({
			transport: httpTransport({
				url: "/rspc",
				fetch: async (url) => {
					urls.push(url);
					return jsonResponse({ type: "ok", data: "ok" });
				},
			}),
		});

		await client.dynamic.query({ hello: 123 });
		await client.dynamic.query();
		expect(urls[0]).toContain("input=");
		expect(urls[1]).toBe("/rspc/dynamic");
	});

	it("I3: throwing subscription callback stops stream, aborts fetch, and reports via reportError without unhandledRejection", async () => {
		const reported: unknown[] = [];
		const origReportError = (globalThis as { reportError?: unknown })
			.reportError;
		(globalThis as { reportError?: (e: unknown) => void }).reportError = (
			e,
		) => {
			reported.push(e);
		};

		let canceled = false;
		let fetchSignalAborted = false;

		try {
			const client = testClient({
				fetch: async (_url, init) => {
					init?.signal?.addEventListener("abort", () => {
						fetchSignalAborted = true;
					});
					return sseResponse(
						[
							new TextEncoder().encode(
								'data: {"type":"ok","data":"first"}\n\ndata: {"type":"ok","data":"second"}\n\n',
							),
						],
						{
							onCancel: () => {
								canceled = true;
							},
						},
					);
				},
			});

			const boom = new Error("user callback exploded");
			const onError = vi.fn();
			const received: string[] = [];

			client.events.ping.subscribe(undefined, {
				onData(val) {
					received.push(val);
					throw boom;
				},
				onError,
			});

			await new Promise((r) => setTimeout(r, 30));

			expect(received).toEqual(["first"]);
			expect(reported).toEqual([boom]);
			expect(onError).not.toHaveBeenCalled();
			expect(canceled).toBe(true);
			expect(fetchSignalAborted).toBe(true);
		} finally {
			(globalThis as { reportError?: unknown }).reportError = origReportError;
		}
	});

	it("I4: onError fires asynchronously after subscribe() returns even for BigInt input", async () => {
		const client = testClient({
			fetch: async () => jsonResponse({ type: "ok", data: "unused" }),
		});

		const err = await new Promise<unknown>((resolve) => {
			// Accessing `sub` inside `onError` would throw TDZ ReferenceError if synchronous!
			const sub = (client.events.ticks.subscribe as any)(123n, {
				onError(e: unknown) {
					sub.unsubscribe();
					resolve(e);
				},
			});
		});

		expect(err instanceof RspcError && err.kind === "transport").toBe(true);
	});

	it("I7 & I8: detached .call/.apply/.bind work, clients do not share proxy targets, and coercion/constructor calls are safe", async () => {
		const urls: string[] = [];
		const transport = httpTransport({
			url: "/rspc",
			fetch: async (url) => {
				urls.push(url);
				return jsonResponse({ type: "ok", data: "ok" });
			},
		});
		const clientA = createClient<TestProcedures>({ transport });
		const clientB = createClient<TestProcedures>({ transport });

		// I8: freezing clientA must not affect clientB.
		Object.freeze(clientA);
		expect(await clientB.version.query()).toBe("ok");

		// I7: .call / .apply / .bind on detached procedure methods.
		const fn = clientB.users.get.query;
		await fn.call(null, { id: 1 });
		await fn.apply(null, [{ id: 2 }]);
		const bound = fn.bind(null, { id: 3 });
		await bound();

		expect(urls).toEqual([
			"/rspc/version",
			`/rspc/users.get?input=${encodeURIComponent('{"id":1}')}`,
			`/rspc/users.get?input=${encodeURIComponent('{"id":2}')}`,
			`/rspc/users.get?input=${encodeURIComponent('{"id":3}')}`,
		]);

		// Coercion & Object.prototype guardrails
		expect(String(clientB)).toContain("rspcClient");
		expect(JSON.stringify({ client: clientB })).toBe("{}");
		expect(() => (clientB.users as any).constructor()).toThrow(
			/Invalid rspc client call/,
		);
	});

	it("strips Content-Type on GET and handles already-aborted unary calls before BigInt/headers", async () => {
		let seenGetCt: string | null = "not-checked";
		const client = testClient({
			headers: { "Content-Type": "application/json", "X-Custom": "1" },
			fetch: async (_url, init) => {
				const h = new Headers(init?.headers as HeadersInit);
				seenGetCt = h.get("content-type");
				return jsonResponse({ type: "ok", data: "ok" });
			},
		});
		await client.version.query();
		expect(seenGetCt).toBeNull();

		// Already-aborted unary call rejects with abort reason even with BigInt input
		const ac = new AbortController();
		const reason = new Error("pre-aborted");
		ac.abort(reason);
		const headersSpy = vi.fn(() => ({}));
		const abortClient = testClient({
			headers: headersSpy,
			fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
		});
		await expect(
			(abortClient.users.create.mutate as any)(123n, { signal: ac.signal }),
		).rejects.toBe(reason);
		expect(headersSpy).not.toHaveBeenCalled();
	});

	it.each([
		["in a chunk", [0xff, 0xfe, 0x0a, 0x0a]],
		["at EOF", [0xe2, 0x82]],
	] as const)("rejects invalid SSE UTF-8 %s", async (_, bytes) => {
		const client = testClient({
			fetch: async () => sseResponse([new Uint8Array(bytes)]),
		});
		const err = await new Promise<unknown>((resolve) => {
			client.events.ping.subscribe(undefined, { onError: resolve });
		});
		expect(err).toBeInstanceOf(RspcTransportError);
		expect(err).toMatchObject({
			kind: "transport",
			message: expect.stringContaining("invalid UTF-8"),
		});
	});
});

describe("Base URL query/fragment handling and headers abort races", () => {
	it("preserves base query strings, drops fragments, and keeps relative URLs (CLIENT-01)", async () => {
		const urls: string[] = [];
		const mockFetch: FetchLike = async (input) => {
			urls.push(String(input));
			return jsonResponse({ type: "ok", data: "ok" });
		};
		const clientFor = (url: string) =>
			createClient<TestProcedures>({
				transport: httpTransport({ url, fetch: mockFetch }),
			});

		await clientFor("https://api/rspc?token=abc").users.get.query({ id: 1 });
		await clientFor("https://api/rspc?token=abc").users.get.query(
			{ id: 1 },
			{ method: "POST" },
		);
		await clientFor("https://api/rspc#frag").version.query();
		await clientFor("https://api/rspc/?a=1").version.query();
		await clientFor("/rspc?x=1").version.query();

		expect(urls).toEqual([
			`https://api/rspc/users.get?token=abc&input=${encodeURIComponent('{"id":1}')}`,
			"https://api/rspc/users.get?token=abc",
			"https://api/rspc/version",
			"https://api/rspc/version?a=1",
			"/rspc/version?x=1",
		]);
	});

	it("rejects with the exact abort reason when headers() rejects after the signal aborts (CLIENT-07)", async () => {
		const ac = new AbortController();
		const reason = { tag: "ABORTED_DURING_HEADERS" };
		const headersError = new Error("headers failed");

		const client = testClient({
			headers: async () => {
				ac.abort(reason);
				throw headersError;
			},
			fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
		});

		await expect(
			client.version.query(undefined, { signal: ac.signal }),
		).rejects.toBe(reason);
	});

	it("rejects promptly with the abort reason when headers() never settles (CLIENT-07)", async () => {
		const ac = new AbortController();
		const reason = new Error("aborted while headers pending");
		let markStarted: () => void = () => {};
		const started = new Promise<void>((resolve) => {
			markStarted = resolve;
		});

		const client = testClient({
			headers: () => {
				markStarted();
				return new Promise(() => {});
			},
			fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
		});

		const promise = client.version.query(undefined, { signal: ac.signal });
		await started;
		ac.abort(reason);

		const outcome = await Promise.race([
			promise.then(
				() => "resolved" as const,
				(err: unknown) => err,
			),
			new Promise<"timed-out">((resolve) => {
				setTimeout(() => resolve("timed-out"), 100);
			}),
		]);

		expect(outcome).toBe(reason);
	});

	it("logs callback errors with console.error when reportError is unavailable (CLIENT-11)", async () => {
		const holder = globalThis as { reportError?: unknown };
		const original = holder.reportError;
		delete holder.reportError;

		const consoleError = vi
			.spyOn(console, "error")
			.mockImplementation(() => {});

		try {
			const boom = new Error("onData exploded");
			let canceled = false;

			const client = testClient({
				fetch: async () =>
					sseResponse(
						[new TextEncoder().encode('data: {"type":"ok","data":"one"}\n\n')],
						{
							onCancel: () => {
								canceled = true;
							},
						},
					),
			});

			client.events.ping.subscribe(undefined, {
				onData: () => {
					throw boom;
				},
			});

			await new Promise((resolve) => setTimeout(resolve, 30));

			expect(consoleError.mock.calls.some((call) => call.includes(boom))).toBe(
				true,
			);
			expect(canceled).toBe(true);
		} finally {
			consoleError.mockRestore();
			if (original === undefined) {
				delete holder.reportError;
			} else {
				holder.reportError = original;
			}
		}
	});
});

type AuthMwError = { code: "Expired" } | { code: "Forbidden" };

type AuthProcedure<Kind, Input = null, Output = string> = {
	kind: Kind;
	input: Input;
	output: Output;
	error: AppError;
	context: { auth: ContextHeaderValue<"auth"> };
	middlewareError: AuthMwError;
};

type ContextProcedures = {
	publicPing: {
		kind: "query";
		input: null;
		output: string;
		error: never;
	};
	profile: {
		kind: "query";
		input: null;
		output: string;
		error: AppError;
		context: {
			auth: ContextHeaderValue<"auth">;
			tenant: ContextHeaderValue<"tenant"> | null;
		};
		middlewareError: AuthMwError;
	};
	update: AuthProcedure<"mutation", { name: string }>;
	feed: AuthProcedure<"subscription">;
};

const ctxHeaders = {
	auth: "authorization",
	tenant: "x-tenant-id",
} as const;

function contextClient(options: Omit<HttpTransportOptions, "url">) {
	return createClient<ContextProcedures>({
		contextHeaders: ctxHeaders,
		transport: httpTransport({ url: "/rspc", ...options }),
	});
}

describe("ContextHeader & RspcMiddlewareError (CTX-06, CTX-07, ENV-01)", () => {
	it("resolves static shorthand and dynamic value({ signal }) concurrently and strips contextHeaders from static/call headers", async () => {
		const seenHeaders: Headers[] = [];
		const seenSignals: (AbortSignal | undefined)[] = [];

		// Barrier proving headers() and both context value() callbacks start concurrently (Promise.all).
		let started = 0;
		let releaseBarrier: () => void = () => {};
		const barrier = new Promise<void>((resolve) => {
			releaseBarrier = resolve;
		});
		const bump = async () => {
			started += 1;
			if (started === 3) releaseBarrier();
			await barrier;
		};

		const client = contextClient({
			headers: async () => {
				await bump();
				return {
					Authorization: "Bearer STALE_STATIC_MUST_BE_STRIPPED",
					"X-Tenant-Id": "STALE_TENANT_MUST_BE_STRIPPED",
					"X-Custom": "keep-me",
				};
			},
			fetch: async (_url, init) => {
				seenHeaders.push(new Headers(init?.headers));
				return jsonResponse({ type: "ok", data: "ok" });
			},
		});

		const ac = new AbortController();
		const auth = contextHeader("auth", {
			id: "user_1",
			value: async ({ signal }) => {
				seenSignals.push(signal);
				await bump();
				return "Bearer fresh-token";
			},
		});
		const tenant = contextHeader("tenant", {
			id: "org_1",
			value: async ({ signal }) => {
				seenSignals.push(signal);
				await bump();
				return "org_1";
			},
		});

		await client.profile.query(null, {
			signal: ac.signal,
			headers: {
				authorization: "Bearer CALL_HEADER_MUST_BE_STRIPPED",
				"x-other": "yes",
			},
			context: { auth, tenant },
		});

		expect(seenSignals).toEqual([ac.signal, ac.signal]);
		expect(seenHeaders[0]?.get("authorization")).toBe("Bearer fresh-token");
		expect(seenHeaders[0]?.get("x-tenant-id")).toBe("org_1");
		expect(seenHeaders[0]?.get("x-custom")).toBe("keep-me");
		expect(seenHeaders[0]?.get("x-other")).toBe("yes");

		// Static shorthand + optional null: stripped even when tenant is null or procedure has no context!
		const simpleClient = contextClient({
			headers: {
				Authorization: "Bearer SMUGGLED",
				"X-Tenant-Id": "SMUGGLED_TENANT",
			},
			fetch: async (_url, init) => {
				seenHeaders.push(new Headers(init?.headers));
				return jsonResponse({ type: "ok", data: "ok" });
			},
		});

		await simpleClient.publicPing.query();
		expect(seenHeaders[1]?.get("authorization")).toBeNull();
		expect(seenHeaders[1]?.get("x-tenant-id")).toBeNull();

		await simpleClient.profile.query(null, {
			context: {
				auth: contextHeader("auth", "Bearer static-shorthand"),
				tenant: null,
			},
		});
		expect(seenHeaders[2]?.get("authorization")).toBe(
			"Bearer static-shorthand",
		);
		expect(seenHeaders[2]?.get("x-tenant-id")).toBeNull();
	});

	it("rethrows value() errors unchanged and rejects empty/non-string values locally with ContextHeader (CTX-07)", async () => {
		expect(() =>
			contextHeader("auth", { id: "", value: () => "Bearer x" }),
		).toThrow(TypeError);
		expect(() => contextHeader("tenant", "")).toThrow(TypeError);

		const fetchSpy = vi.fn(async () =>
			jsonResponse({ type: "ok", data: "never" }),
		);
		const client = contextClient({ fetch: fetchSpy });

		class SessionExpiredError extends Error {}
		const sessionErr = new SessionExpiredError("re-login required");
		const failingAuth = contextHeader("auth", {
			id: "user_1",
			value: async () => {
				throw sessionErr;
			},
		});

		await expect(
			client.profile.query(null, {
				context: { auth: failingAuth, tenant: null },
			}),
		).rejects.toBe(sessionErr);
		expect(fetchSpy).not.toHaveBeenCalled();

		const emptyAuth = contextHeader("auth", {
			id: "user_1",
			value: async () => "",
		});
		try {
			await client.profile.query(null, {
				context: { auth: emptyAuth, tenant: null },
			});
			expect.unreachable("empty context value must reject");
		} catch (err) {
			expect(err).toBeInstanceOf(RspcFrameworkError);
			if (err instanceof RspcFrameworkError) {
				expect(err.code).toBe("ContextHeader");
				expect(err.status).toBe(0);
			}
		}
		expect(fetchSpy).not.toHaveBeenCalled();
	});

	it("parses middleware_error into RspcMiddlewareError on unary and SSE calls", async () => {
		const unaryClient = contextClient({
			fetch: async () =>
				jsonResponse(
					{ type: "middleware_error", error: { code: "Forbidden" } },
					403,
				),
		});

		try {
			await unaryClient.profile.query(null, {
				context: {
					auth: contextHeader("auth", "Bearer tok"),
					tenant: null,
				},
			});
			expect.unreachable("should throw RspcMiddlewareError");
		} catch (err) {
			expect(err).toBeInstanceOf(RspcError);
			expect(err).toBeInstanceOf(RspcMiddlewareError);
			expect(isRspcError(err)).toBe(true);
			if (
				isRspcError<AppError, AuthMwError>(err) &&
				err.kind === "middleware"
			) {
				expect(err.status).toBe(403);
				expect(err.error).toEqual({ code: "Forbidden" });
			} else {
				expect.unreachable("expected middleware error");
			}
		}

		// SSE terminal middleware_error
		const sseClient = contextClient({
			fetch: async () =>
				sseResponse([
					new TextEncoder().encode(
						'data: {"type":"middleware_error","error":{"code":"Expired"}}\n\n',
					),
				]),
		});

		const sseErr = await new Promise<unknown>((resolve) => {
			sseClient.feed.subscribe(null, {
				context: { auth: contextHeader("auth", "Bearer expired") },
				onError: (e) => resolve(e),
			});
		});
		expect(sseErr).toBeInstanceOf(RspcMiddlewareError);
		if (
			isRspcError<AppError, AuthMwError>(sseErr) &&
			sseErr.kind === "middleware"
		) {
			expect(sseErr.error).toEqual({ code: "Expired" });
			expect(sseErr.status).toBe(200);
		} else {
			expect.unreachable("expected middleware error from SSE");
		}
	});

	it("enforces compile-time ContextHeader safety", () => {
		const transport = httpTransport({
			url: "/rspc",
			fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
		});

		function _typeChecks() {
			// @ts-expect-error contextHeaders is required when router declares context header
			createClient<ContextProcedures>({ transport });

			const client = createClient<ContextProcedures>({
				transport,
				contextHeaders: ctxHeaders,
			});

			const auth = contextHeader("auth", "Bearer ok");
			const tenant = contextHeader("tenant", "org_1");

			// @ts-expect-error missing context on context-requiring procedure
			client.profile.query(null);
			// @ts-expect-error raw string rejected instead of ContextHeaderValue
			client.profile.query(null, { context: { auth: "Bearer raw", tenant } });
			// @ts-expect-error wrong key brand rejected
			client.profile.query(null, { context: { auth: tenant, tenant: null } });
			// @ts-expect-error null rejected for required context key
			client.profile.query(null, { context: { auth: null, tenant: null } });
			// @ts-expect-error context rejected on procedure without context header
			client.publicPing.query(null, { context: { auth } });

			// Valid calls compile cleanly
			void client.profile.query(null, { context: { auth, tenant: null } });
			void client.update.mutate({ name: "Ada" }, { context: { auth } });
			void client.feed.subscribe(null, {
				context: { auth },
				onError: (err) => {
					if (err.kind === "middleware") {
						const _code: "Expired" | "Forbidden" = err.error.code;
						void _code;
					}
				},
			});
		}

		expect(typeof _typeChecks).toBe("function");
	});
});

async function expectMalformedHintIgnored(hint: unknown) {
	const transport = httpTransport({
		url: "/rspc",
		fetch: async () =>
			jsonResponse({
				type: "ok",
				data: 42,
				invalidations: [hint, { path: ["items"] }],
			}),
	});
	await expect(transport.mutation(["save"], null)).resolves.toEqual({
		data: 42,
		invalidations: [{ path: ["items"] }],
		refreshed: [],
	});
}

it("reports malformed hints without rejecting the write", async () => {
	const report = vi.fn();
	vi.stubGlobal("reportError", report);
	try {
		await expectMalformedHintIgnored({ path: [] });
		expect(report).toHaveBeenCalledOnce();
	} finally {
		vi.unstubAllGlobals();
	}
});

it("keeps a confirmed write when error reporting itself throws", async () => {
	const fail = () => {
		throw new Error("reporting failed");
	};
	const log = vi.spyOn(console, "error").mockImplementation(fail);
	try {
		for (const reporter of [fail, undefined]) {
			vi.stubGlobal("reportError", reporter);
			await expectMalformedHintIgnored(null);
		}
		expect(log).toHaveBeenCalled();
	} finally {
		log.mockRestore();
		vi.unstubAllGlobals();
	}
});

describe("single-flight mutations", () => {
	const input = { name: "Ada" };
	function budgetClient(envelope: unknown, index: number) {
		const bodies: unknown[] = [];
		const client = testClient({
			maxRequestBytes: new TextEncoder().encode(JSON.stringify(envelope))
				.length,
			fetch: async (_, init) => {
				bodies.push(JSON.parse(String(init?.body)));
				return jsonResponse({
					type: "ok",
					data: { id: 1, name: "Ada" },
					invalidations: [{ path: ["version"] }],
					refreshed: [{ index, data: "v2" }],
				});
			},
		});
		return { bodies, client };
	}

	it("budgets maxReads with the offers and preserves positions after matching", async () => {
		const refresh = [
			{ path: ["search"], input: "💡" },
			{ path: ["version"], input: null },
		];
		const { bodies, client } = budgetClient({ input, refresh, maxReads: 1 }, 1);
		const queries = [client.search.at("💡"), client.version.at(null)] as const;
		const execute = (maxReads: number) =>
			client.users.create.execute(input, { refresh: queries, maxReads });
		expect((await execute(1)).refreshed).toStrictEqual([undefined, "v2"]);
		expect((await execute(0)).refreshed).toStrictEqual([undefined, undefined]);
		expect((await execute(10)).refreshed).toStrictEqual([undefined, undefined]);
		for (const invalid of [-1, 0.1, NaN, Infinity]) {
			await expect(execute(invalid)).rejects.toThrow(/maxReads/);
		}
		expect(bodies).toEqual([
			{ input, refresh, maxReads: 1 },
			{ input },
			{ input, refresh: refresh.slice(0, 1), maxReads: 10 },
		]);
	});

	it("caps distinct offers locally, budgets the deadline and retains duplicate slots", async () => {
		const query = { path: ["version"], input: null };
		const { bodies, client } = budgetClient(
			{ input, refresh: [query], timeoutMs: 99 },
			0,
		);
		const version = client.version.at(null);
		const refresh = [version, client.search.at("private"), version] as const;
		const execute = (maxCandidates: number, timeoutMs: number) =>
			client.users.create.execute(input, { refresh, maxCandidates, timeoutMs });
		expect((await execute(1, 99)).refreshed).toStrictEqual([
			"v2",
			undefined,
			"v2",
		]);
		for (const [count, timeout] of [
			[0, 99],
			[1, 0],
			[1, 100],
		] as const) {
			expect((await execute(count, timeout)).refreshed).toStrictEqual([
				undefined,
				undefined,
				undefined,
			]);
		}
		await expect(execute(1, -1)).rejects.toThrow(/timeoutMs/);
		await expect(execute(0.1, 10)).rejects.toThrow(/maxCandidates/);
		expect(bodies).toEqual([
			{ input, refresh: [query], timeoutMs: 99 },
			{ input },
			{ input },
			{ input },
		]);
	});

	it("preserves tuple positions, skips oversized inputs and coalesces identical requests", async () => {
		const client = testClient({
			fetch: async (_, init) => {
				expect(JSON.parse(String(init?.body))).toEqual({
					input,
					refresh: [
						{ path: ["version"], input: null },
						{ path: ["users", "get"], input: { id: 1 } },
					],
				});
				return jsonResponse({
					type: "ok",
					data: { id: 1, name: "Ada" },
					invalidations: [
						{ path: ["users", "get"], input: { id: 1 } },
						{ path: ["version"] },
					],
					refreshed: [
						{ index: 1, data: null },
						{ index: 0, data: "v2" },
					],
				});
			},
		});
		const query = client.users.get.at({ id: 1 });
		const result = await client.users.create.execute(input, {
			refresh: [
				client.search.at("💡".repeat(3000)),
				client.version.at(null),
				query,
				query,
			],
		});
		expectTypeOf(result.refreshed[1]).toEqualTypeOf<string | undefined>();
		expectTypeOf(result.refreshed[2]).toEqualTypeOf<
			{ id: number; name: string } | null | undefined
		>();
		expect(result.refreshed).toStrictEqual([undefined, "v2", null, null]);
		expect(result.data).toEqual({ id: 1, name: "Ada" });
	});

	it("ignores malformed, duplicate and unhinted results without losing good slots", async () => {
		const client = testClient({
			fetch: async () =>
				jsonResponse({
					type: "ok",
					data: { id: 1, name: "Ada" },
					invalidations: [
						{ path: ["version"] },
						{ path: ["users", "get"], input: { id: 1 } },
					],
					refreshed: [
						null,
						{ index: 0, data: "stale" },
						{ index: 0 },
						{ index: "1", data: "invalid" },
						{ index: 1, data: null },
						{ index: 2, data: {} },
						{ index: 3, data: "missing hint" },
						{ index: 4, data: "out of range" },
					],
				}),
		});
		const result = await client.users.create.execute(input, {
			refresh: [
				client.version.at(null),
				client.users.get.at({ id: 1 }),
				client.users.get.at({ id: 2 }),
				client["space key"].at(null),
			],
		});
		expect(result.refreshed).toStrictEqual([
			undefined,
			null,
			undefined,
			undefined,
		]);
		expect(result.invalidations).toHaveLength(2);
	});

	it("rejects a copied descriptor whose path no longer matches its output type", () => {
		const fetch = vi.fn(async () => jsonResponse({ type: "ok", data: null }));
		const client = testClient({ fetch });
		const copy = {
			...client.version.at(null),
			path: ["users", "get"],
			input: { id: 1 },
		};
		expect(() =>
			client.users.create.execute(input, { refresh: [copy] }),
		).toThrow(/this rspc client/);
		expect(fetch).not.toHaveBeenCalled();
	});

	it("rejects foreign descriptors before dispatch and checks the query context", () => {
		const fetch = vi.fn();
		const a = testClient({ fetch });
		const b = testClient({ fetch });
		expect(() =>
			a.users.create.execute(input, { refresh: [b.version.at(null)] }),
		).toThrow(/this rspc client/);
		expect(fetch).not.toHaveBeenCalled();
		function types() {
			const c = contextClient({ fetch });
			const context = { auth: contextHeader("auth", "user") };
			void c.update.execute(
				input,
				// @ts-expect-error the mutation lacks the tenant key
				{ context, refresh: [c.profile.at(null)] },
			);
			void c.update.execute(
				input,
				// @ts-expect-error the mutation requires context
				{ refresh: [c.publicPing.at(null)] },
			);
			// @ts-expect-error only queries have descriptors
			a.users.create.at(input);
			// @ts-expect-error wrong external input
			a.users.get.at(1);
			void a.users.create.execute(
				input,
				// @ts-expect-error unbranded descriptor
				{ refresh: [{ path: ["version"], input: null }] },
			);
		}
		expect(typeof types).toBe("function");
	});
});

describe("application error messages", () => {
	for (const [type, kind, ctor] of [
		["error", "domain", RspcDomainError],
		["middleware_error", "middleware", RspcMiddlewareError],
	] as const) {
		it(`preserves the ${kind} payload and message in unary and SSE errors`, async () => {
			const fallback = `rspc ${kind} error`;
			for (const [error, message] of [
				["Unknown item", "Unknown item"],
				[{ code: 1, message: "Nope" }, "Nope"],
				[{ message: 5 }, fallback],
				[{ detail: { message: "private" } }, fallback],
				["  ", fallback],
				[null, fallback],
			] as const) {
				const frame = { type, error };
				const client = testClient({
					fetch: async (url) =>
						url.includes("events.ping")
							? sseResponse([
									new TextEncoder().encode(
										`data: ${JSON.stringify(frame)}\n\n`,
									),
								])
							: jsonResponse(frame, 422),
				});
				const unary = await client.version.query().catch((e) => e);
				const stream = await new Promise<unknown>((resolve) => {
					client.events.ping.subscribe(undefined, {
						onError: resolve,
						onData: () => {},
					});
				});
				for (const [actual, status] of [
					[unary, 422],
					[stream, 200],
				] as const) {
					expect(actual).toBeInstanceOf(ctor);
					expect(actual).toMatchObject({ kind, status, message, error });
				}
			}
		});
	}
});

describe("generated operation manifest", () => {
	it("uses Rust's Serde samples for typed calls and inline refreshes", async () => {
		const path = ["todos", "get.tree"];
		const transport = httpTransport({
			url: "/rspc",
			queryMethod: "POST",
			headers: { "x-tenant-id": "strip-me" },
			fetch: async (url, init) => {
				expect(init?.headers?.get("authorization")).toBe("Bearer alice");
				expect(init?.headers?.has("x-tenant-id")).toBe(false);
				const body = JSON.parse(String(init?.body));
				if (url === "/rspc/todos.get.tree") {
					expect(body).toEqual({ input: request });
					return jsonResponse({ type: "ok", data: response });
				}
				expect(url).toBe("/rspc/todos.save");
				expect(body).toEqual({
					input: null,
					refresh: [{ path, input: request }],
				});
				return jsonResponse({
					type: "ok",
					data: null,
					invalidations: [{ path }],
					refreshed: [{ index: 0, data: response }],
				});
			},
		});
		const client = createClient({ transport, manifest });
		const context = {
			auth: contextHeader("auth", { id: "alice", value: () => "Bearer alice" }),
			tenant: null,
		};
		const read = client.todos["get.tree"];
		type Read = Procedures["todos"]["get.tree"];
		expectTypeOf(response).toExtend<Read["output"]>();
		const result = await read.query(request, { context });
		expectTypeOf(result).toEqualTypeOf<Read["output"]>();
		expect(result).toEqual(response);
		const saved = await client.todos.save.execute(null, {
			context,
			refresh: [read.at(request)],
		});
		expect(saved.refreshed).toEqual([response]);
		expect(
			clientRuntime(client).operation?.(["todos", "save"], "mutation"),
		).toMatchObject({
			invalidatesAll: [path],
		});
		expect(clientRuntime(client).singleFlight).toEqual({
			queries: [path],
			mutations: [["todos", "save"]],
			nonInvalidatingMutations: [["plain"]],
		});
	});

	it("projects context before dispatching public subscriptions", () => {
		const subscription = vi.fn(() => ({ unsubscribe: vi.fn() }));
		const client = createClient({
			manifest,
			transport: { query: vi.fn(), mutation: vi.fn(), subscription },
		});
		client.events.subscribe(null, {
			// @ts-expect-error a dynamic caller supplied context to a public procedure
			context: { auth: contextHeader("auth", "alice") },
		});
		expect(subscription).toHaveBeenCalledWith(
			["events"],
			null,
			expect.objectContaining({ context: undefined }),
		);
	});

	it("rejects version, path, kind and context mismatches before dispatch", () => {
		const fetch = vi.fn();
		const transport = httpTransport({ url: "/rspc", fetch });
		const client = createClient({ transport, manifest });
		expect(() =>
			// @ts-expect-error unknown artifact version
			createClient({ transport, manifest: { ...manifest, schemaVersion: 2 } }),
		).toThrow(/version/);
		// @ts-expect-error a dot inside a segment is not a namespace boundary
		expect(() => client.todos.get.tree.query(request)).toThrow(/Unknown/);
		// @ts-expect-error only queries have .at()
		expect(() => client.todos.save.at(null)).toThrow(/Unknown/);
		// @ts-expect-error required context is missing
		expect(() => client.todos["get.tree"].query(request)).toThrow(/auth/);
		// @ts-expect-error the serialized output lacks the input-only draft
		expect(() => client.todos["get.tree"].at(response)).not.toThrow();
		expect(fetch).not.toHaveBeenCalled();
	});
});
