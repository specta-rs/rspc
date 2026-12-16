import {
	createClient,
	type FetchLike,
	httpTransport,
	type RspcError,
	RspcTransportError,
} from "@rspc/client";
import { skipToken } from "@tanstack/query-core";
import {
	afterEach,
	beforeEach,
	describe,
	expect,
	expectTypeOf,
	it,
	vi,
} from "vitest";
import { createTanstackQueryUtils } from "./index";
import { useSubscription } from "./react";
import { subscriptionToAsyncIterable } from "./stream";
import {
	runSubscription,
	type SubscribableUtils,
	type SubscribeOptions,
	type SubscriptionState,
	stateForHash,
	subscriptionHash,
	UTILS_CLIENT,
} from "./subscription";
import type { inferError, inferInput, inferOutput } from "./types";

type AppError = { code: "Boom" };
type Route<Kind, Input, Output> = {
	kind: Kind;
	input: Input;
	output: Output;
	error: AppError;
};
type TestProcedures = {
	version: Route<"query", null, string>;
	users: { create: Route<"mutation", { name: string }, { id: number }> };
	ticks: Route<"subscription", number, number>;
};

/** SSE body sending `count` values, then an error frame (`fail`), nothing (`hold`) or `done`. */
function sseFetch(opts: { fail?: boolean; hold?: boolean } = {}) {
	const aborted: string[] = [];
	const fetch: FetchLike = async (url, init) => {
		const count = JSON.parse(
			new URL(url, "http://test").searchParams.get("input")!,
		) as number;
		const enc = new TextEncoder();
		const body = new ReadableStream({
			start(controller) {
				for (let i = 0; i < count; i++) {
					controller.enqueue(enc.encode(`data: {"type":"ok","data":${i}}\n\n`));
				}
				if (opts.fail) {
					controller.enqueue(
						enc.encode('data: {"type":"error","error":{"code":"Boom"}}\n\n'),
					);
				}
				if (!opts.fail && !opts.hold) {
					controller.enqueue(enc.encode('data: {"type":"done"}\n\n'));
				}
				init?.signal?.addEventListener("abort", () => {
					aborted.push(url);
					try {
						controller.close();
					} catch {}
				});
				if (!opts.hold) controller.close();
			},
		});
		return new Response(body, {
			status: 200,
			headers: { "Content-Type": "text/event-stream" },
		});
	};
	return { fetch, aborted };
}

function utilsFor(fetch: FetchLike) {
	return createTanstackQueryUtils(
		createClient<TestProcedures>({
			transport: httpTransport({ url: "http://test/rspc", fetch }),
		}),
	);
}

function waitFor(check: () => boolean) {
	return new Promise<void>((resolve, reject) => {
		const started = Date.now();
		const tick = () => {
			if (check()) return resolve();
			if (Date.now() - started > 2000) return reject(new Error("timed out"));
			setTimeout(tick, 5);
		};
		tick();
	});
}

describe("subscription reconnect", () => {
	beforeEach(() => {
		vi.useFakeTimers();
	});
	afterEach(() => {
		vi.useRealTimers();
		vi.restoreAllMocks();
	});

	const offline = new RspcTransportError("lost", { reconnectable: true });

	function open(options: SubscribeOptions = {}, completeImmediately = false) {
		const calls: SubscribeOptions[] = [];
		const states: SubscriptionState<unknown, unknown>[] = [];
		const unsubscribe = vi.fn();
		const stop = runSubscription(
			{
				subscriptionKey: () => [],
				subscribe(call) {
					calls.push(call);
					if (completeImmediately) call.onComplete!();
					return { unsubscribe };
				},
			},
			() => options,
			(state) => states.push(state),
		);
		return { calls, states, stop, unsubscribe, options };
	}

	it("only retries connection failures, unexpected EOF and Unavailable by default", async () => {
		const stream = (body: BodyInit) =>
			new Response(body, {
				headers: { "content-type": "text/event-stream" },
			});
		const frame = (value: unknown) => async () =>
			stream(`data: ${JSON.stringify(value)}\n\n`);
		const failure = (code: string) =>
			frame({ type: "failure", code, message: "failed" });
		const reject = (error: Error) => () => Promise.reject(error);
		const reset = async () =>
			stream(
				new ReadableStream({
					start(c) {
						c.error(new Error("reset"));
					},
				}),
			);
		const denied = { type: "middleware_error", error: "denied" };
		const auth = async () =>
			new Response(JSON.stringify(denied), { status: 401 });
		const invalid = async () =>
			new Response("<html>error</html>", { status: 503 });
		const abort = new DOMException("cancelled", "AbortError");
		const cases: [string, FetchLike, boolean][] = [
			["network", reject(new TypeError("offline")), true],
			["read", reset, true],
			["truncated", async () => stream(": keepalive\n\n"), true],
			["shutdown", failure("Unavailable"), true],
			["complete", frame({ type: "done" }), false],
			["malformed", async () => stream("data: bad json\n\n"), false],
			["domain", frame({ type: "error", error: "gone" }), false],
			["middleware", frame(denied), false],
			["internal", failure("Internal"), false],
			["auth", auth, false],
			["invalid response", invalid, false],
			["abort", reject(abort), false],
		];
		for (const [name, response, retry] of cases) {
			const fetch = vi.fn(response);
			const ended = vi.fn();
			const stop = runSubscription(
				utilsFor(fetch).ticks as unknown as SubscribableUtils,
				() => ({ input: 1, onError: ended, onComplete: ended }),
				() => {},
			);
			await vi.advanceTimersByTimeAsync(999);
			expect(ended, name).toHaveBeenCalledTimes(1);
			expect(fetch, name).toHaveBeenCalledTimes(1);
			await vi.advanceTimersByTimeAsync(201);
			expect(fetch, name).toHaveBeenCalledTimes(retry ? 2 : 1);
			stop();
		}
	});

	it("jitters exponential backoff up to 30 seconds, resets on data and honors opt-out", () => {
		const random = vi.spyOn(Math, "random").mockReturnValue(0.5);
		const { calls, options, stop } = open();
		for (const delay of [1100, 2200, 4400, 8800, 17600, 27500, 27500]) {
			const count = calls.length;
			calls.at(-1)!.onStarted!();
			calls.at(-1)!.onError!(offline);
			vi.advanceTimersByTime(delay - 1);
			expect(calls).toHaveLength(count);
			vi.advanceTimersByTime(1);
			expect(calls).toHaveLength(count + 1);
		}
		random.mockReturnValue(0);
		calls.at(-1)!.onData!(5);
		calls.at(-1)!.onError!(offline);
		vi.advanceTimersByTime(1000);
		expect(calls).toHaveLength(9);
		calls.at(-1)!.onError!(offline);
		options.reconnect = false;
		vi.advanceTimersByTime(30000);
		expect(calls).toHaveLength(9);
		stop();
		const disabled = open({ reconnect: false });
		disabled.calls[0].onError!(offline);
		vi.advanceTimersByTime(30000);
		expect(disabled.calls).toHaveLength(1);
		disabled.stop();
	});

	it("reopens with fresh options, resets backoff on data and cancels pending retries", () => {
		const reconnect = vi.fn(() => 10);
		const { calls, states, options, stop } = open({ reconnect });
		calls[0].onError!(offline);
		options.headers = { version: 1 };
		vi.advanceTimersByTime(9);
		expect(calls).toHaveLength(1);
		vi.advanceTimersByTime(1);
		expect(calls[1].headers).toEqual({ version: 1 });
		expect(states.at(-1)).toMatchObject({
			status: "connecting",
			error: undefined,
		});
		calls[1].onStarted!();
		calls[1].onError!(offline);
		vi.advanceTimersByTime(10);
		calls[2].onData!(42);
		calls[0].onData!(1);
		calls[2].onComplete!();
		expect(states.at(-1)).toMatchObject({ status: "complete", data: 42 });
		expect(reconnect.mock.calls).toEqual([
			[0, offline],
			[1, offline],
			[0, null],
		]);
		stop();
		vi.advanceTimersByTime(100);
		expect(calls).toHaveLength(3);
	});

	it("stops when the policy declines a retry or is removed during backoff", () => {
		const removed = open({ reconnect: () => 10 }, true);
		delete removed.options.reconnect;
		const declined = open({ reconnect: () => false }, true);
		vi.advanceTimersByTime(10);
		expect(removed.calls).toHaveLength(1);
		expect(declined.calls).toHaveLength(1);
		removed.stop();
		declined.stop();
	});

	it("closes a retry disposed from a synchronous callback", () => {
		let count = 0;
		const { stop, unsubscribe } = open(
			{
				reconnect: () => 1,
				onComplete() {
					if (++count === 2) stop();
				},
			},
			true,
		);
		vi.advanceTimersByTime(10);
		expect(count).toBe(2);
		expect(unsubscribe).toHaveBeenCalledTimes(2);
		expect(vi.getTimerCount()).toBe(0);
	});
});

describe("runSubscription", () => {
	it("moves from connecting to active to complete and keeps the last value", async () => {
		const utils = utilsFor(sseFetch().fetch);
		const states: SubscriptionState<unknown, unknown>[] = [];
		const seen: unknown[] = [];
		runSubscription(
			utils.ticks as unknown as SubscribableUtils,
			() => ({ input: 3, onData: (v) => seen.push(v) }),
			(s) => states.push(s),
		);
		await waitFor(() => states.at(-1)?.status === "complete");
		expect(states[0]).toEqual({
			status: "connecting",
			data: undefined,
			error: undefined,
		});
		expect(states.at(-1)).toEqual({
			status: "complete",
			data: 2,
			error: undefined,
		});
		expect(seen).toEqual([0, 1, 2]);
	});

	it("reports stream errors and stops", async () => {
		const utils = utilsFor(sseFetch({ fail: true }).fetch);
		const states: SubscriptionState<unknown, unknown>[] = [];
		runSubscription(
			utils.ticks as unknown as SubscribableUtils,
			() => ({ input: 1 }),
			(s) => states.push(s),
		);
		await waitFor(() => states.at(-1)?.status === "error");
		const last = states.at(-1)!;
		expect(last.data).toBe(0);
		expect(last.error).toMatchObject({ error: { code: "Boom" } });
	});

	it("aborts the request when stopped and ignores later events", async () => {
		const { fetch, aborted } = sseFetch({ hold: true });
		const utils = utilsFor(fetch);
		const states: SubscriptionState<unknown, unknown>[] = [];
		const stop = runSubscription(
			utils.ticks as unknown as SubscribableUtils,
			() => ({ input: 1 }),
			(s) => states.push(s),
		);
		await waitFor(() => states.at(-1)?.data === 0);
		stop();
		await waitFor(() => aborted.length === 1);
		const count = states.length;
		await new Promise((r) => setTimeout(r, 20));
		expect(states.length).toBe(count);
	});

	it("reads the latest callbacks for each event", async () => {
		const utils = utilsFor(sseFetch().fetch);
		const first: unknown[] = [];
		const second: unknown[] = [];
		let opts = {
			input: 2,
			onData: (v: unknown) => {
				first.push(v);
				opts = { input: 2, onData: (w) => second.push(w) };
			},
		};
		let done = false;
		runSubscription(
			utils.ticks as unknown as SubscribableUtils,
			() => opts,
			(s) => {
				done = s.status === "complete";
			},
		);
		await waitFor(() => done);
		expect(first).toEqual([0]);
		expect(second).toEqual([1]);
	});

	it("ignores a signal so only the hook can close the stream", async () => {
		const utils = utilsFor(sseFetch().fetch);
		const states: SubscriptionState<unknown, unknown>[] = [];
		runSubscription(
			utils.ticks as unknown as SubscribableUtils,
			() => ({ input: 2, signal: AbortSignal.abort() }),
			(s) => states.push(s),
		);
		await waitFor(() => states.at(-1)?.status === "complete");
		expect(states.at(-1)?.data).toBe(1);
	});

	it("reports a throwing callback and keeps the stream open", async () => {
		const utils = utilsFor(sseFetch().fetch);
		const reported: unknown[] = [];
		const original = globalThis.reportError;
		globalThis.reportError = (err) => reported.push(err);
		try {
			const states: SubscriptionState<unknown, unknown>[] = [];
			const seen: unknown[] = [];
			runSubscription(
				utils.ticks as unknown as SubscribableUtils,
				() => ({
					input: 3,
					onData: (v) => {
						seen.push(v);
						if (v === 0) throw new Error("callback failed");
					},
				}),
				(s) => states.push(s),
			);
			await waitFor(() => states.at(-1)?.status === "complete");
			expect(seen).toEqual([0, 1, 2]);
			expect(states.at(-1)).toEqual({
				status: "complete",
				data: 2,
				error: undefined,
			});
			expect(reported).toEqual([new Error("callback failed")]);
		} finally {
			globalThis.reportError = original;
		}
	});
});

describe("utils client identity", () => {
	it("exposes the client behind every utils proxy", () => {
		const client = createClient<TestProcedures>({
			transport: httpTransport({ url: "http://test/rspc" }),
		});
		const utils = createTanstackQueryUtils(client);
		const proc = utils.ticks as unknown as SubscribableUtils;
		expect(proc[UTILS_CLIENT]).toBe(client);
		expect(
			(createTanstackQueryUtils(client).ticks as unknown as SubscribableUtils)[
				UTILS_CLIENT
			],
		).toBe(client);
	});
});

describe("subscriptionHash", () => {
	it("is null for skipToken and follows the input", () => {
		const utils = utilsFor(sseFetch().fetch);
		const proc = utils.ticks as unknown as SubscribableUtils;
		expect(subscriptionHash(proc, skipToken)).toBeNull();
		expect(subscriptionHash(proc, { input: 1 })).toBe(
			subscriptionHash(proc, { input: 1, onData() {} }),
		);
		expect(subscriptionHash(proc, { input: 1 })).not.toBe(
			subscriptionHash(proc, { input: 2 }),
		);
	});
});

describe("stateForHash", () => {
	const active: SubscriptionState<unknown, unknown> = {
		status: "active",
		data: 7,
		error: undefined,
	};
	const client = {};
	const connecting = {
		status: "connecting",
		data: undefined,
		error: undefined,
	};

	it("returns the stored state for the same subscription", () => {
		expect(
			stateForHash({ hash: "a", client, state: active }, "a", client),
		).toBe(active);
	});

	it("hides the previous stream's data when the input changes", () => {
		expect(
			stateForHash({ hash: "a", client, state: active }, "b", client),
		).toEqual(connecting);
	});

	it("hides the previous stream's data when the client changes", () => {
		expect(stateForHash({ hash: "a", client, state: active }, "a", {})).toEqual(
			connecting,
		);
	});

	it("reports idle as soon as skipToken is passed", () => {
		expect(
			stateForHash({ hash: "a", client, state: active }, null, client),
		).toEqual({
			status: "idle",
			data: undefined,
			error: undefined,
		});
	});
});

describe("types", () => {
	it("infers input, output and error from procedure utils", () => {
		const utils = utilsFor(sseFetch().fetch);
		expectTypeOf<inferInput<typeof utils.users.create>>().toEqualTypeOf<{
			name: string;
		}>();
		expectTypeOf<inferOutput<typeof utils.version>>().toEqualTypeOf<string>();
		expectTypeOf<inferOutput<typeof utils.ticks>>().toEqualTypeOf<number>();
		expectTypeOf<inferError<typeof utils.version>>().toEqualTypeOf<
			RspcError<AppError>
		>();
		// @ts-expect-error namespaces are not procedures
		type _ = inferInput<typeof utils.users>;
	});

	it("types useSubscription from the procedure", () => {
		const utils = utilsFor(sseFetch().fetch);
		const use = () => useSubscription(utils.ticks, { input: 1 });
		expectTypeOf<ReturnType<typeof use>["data"]>().toEqualTypeOf<
			number | undefined
		>();
		expectTypeOf<ReturnType<typeof use>["error"]>().toEqualTypeOf<
			RspcError<AppError> | undefined
		>();
		() => useSubscription(utils.ticks, skipToken);
		() => useSubscription(utils.ticks, { input: 1, reconnect: false });
		// @ts-expect-error input must be a number
		() => useSubscription(utils.ticks, { input: "nope" });
		const signal = AbortSignal.abort();
		// @ts-expect-error the hooks close the stream themselves
		() => useSubscription(utils.ticks, { input: 1, signal });
		// @ts-expect-error only subscriptions are accepted
		() => useSubscription(utils.version, {});
	});
});

describe("subscription iterator", () => {
	function setup() {
		let handlers!: Parameters<
			Parameters<typeof subscriptionToAsyncIterable<number>>[0]
		>[0];
		const unsubscribe = vi.fn();
		const controller = new AbortController();
		const iterator = subscriptionToAsyncIterable<number>((h) => {
			handlers = h;
			return { unsubscribe };
		}, controller.signal)[Symbol.asyncIterator]();
		return { iterator, handlers, unsubscribe, controller };
	}
	it("settles overlapping reads in order and reports a terminal error once", async () => {
		const { iterator, handlers, unsubscribe } = setup();
		const reads = [iterator.next(), iterator.next(), iterator.next()] as const;
		handlers.onData(7);
		handlers.onError("failure");
		handlers.onComplete();
		await expect(reads[0]).resolves.toEqual({ done: false, value: 7 });
		await expect(reads[1]).rejects.toBe("failure");
		await expect(reads[2]).resolves.toMatchObject({ done: true });
		await expect(iterator.next()).resolves.toMatchObject({ done: true });
		expect(unsubscribe).toHaveBeenCalledOnce();
	});
	it.each([
		["abort", false],
		["return", false],
		["abort", true],
		["return", true],
	] as const)(
		"drops buffered data on %s (already terminal %s)",
		async (action, terminal) => {
			const { iterator, handlers, unsubscribe, controller } = setup();
			handlers.onData(1);
			if (terminal) handlers.onError("failure");
			if (action === "abort") controller.abort();
			else await iterator.return?.();
			expect((await iterator.next()).done).toBe(true);
			expect(unsubscribe).toHaveBeenCalledOnce();
		},
	);
	it("cancels a synchronous overflowing producer exactly once", async () => {
		const unsubscribe = vi.fn();
		const iterator = subscriptionToAsyncIterable(({ onData }) => {
			for (let i = 0; i < 1025; i++) onData(i);
			return { unsubscribe };
		})[Symbol.asyncIterator]();
		await expect(iterator.next()).rejects.toMatchObject({
			kind: "transport",
			reconnectable: false,
		});
		expect((await iterator.next()).done).toBe(true);
		expect(unsubscribe).toHaveBeenCalledOnce();
	});
});
