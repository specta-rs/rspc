import { createClient, type FetchLike, httpTransport } from "@rspc/client";
import { skipToken } from "@tanstack/query-core";
import { createRoot, createSignal } from "solid-js";
import { describe, expect, it } from "vitest";
import { createTanstackQueryUtils } from "./index";
import { createSubscription } from "./solid";

type Procedures = {
	ticks: {
		kind: "subscription";
		input: number;
		output: number;
		error: { code: "Boom" };
	};
	maybeTicks: {
		kind: "subscription";
		input: number | null;
		output: number;
		error: { code: "Boom" };
	};
};

function setup() {
	const requests: string[] = [];
	const aborted: string[] = [];
	const fetch: FetchLike = async (url, init) => {
		requests.push(url);
		const count = JSON.parse(
			new URL(url, "http://test").searchParams.get("input")!,
		) as number;
		const enc = new TextEncoder();
		const body = new ReadableStream({
			start(controller) {
				for (let i = 0; i < count; i++) {
					controller.enqueue(
						enc.encode(`data: {"type":"ok","data":${count * 10 + i}}\n\n`),
					);
				}
				init?.signal?.addEventListener("abort", () => {
					aborted.push(url);
					try {
						controller.close();
					} catch {}
				});
			},
		});
		return new Response(body, {
			status: 200,
			headers: { "Content-Type": "text/event-stream" },
		});
	};
	const utils = createTanstackQueryUtils(
		createClient<Procedures>({
			transport: httpTransport({ url: "http://test/rspc", fetch }),
		}),
	);
	return { utils, requests, aborted };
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

describe("createSubscription", () => {
	it("cancels a pending reconnect when the input changes", async () => {
		const calls: string[] = [];
		const utils = createTanstackQueryUtils(
			createClient<Procedures>({
				transport: httpTransport({
					url: "http://test/rspc",
					fetch: async (url) => {
						calls.push(new URL(url).searchParams.get("input")!);
						throw new Error("offline");
					},
				}),
			}),
		);
		const [input, setInput] = createSignal(1);
		const errors: number[] = [];
		const dispose = createRoot((dispose) => {
			createSubscription(utils.ticks, () => {
				const value = input();
				return {
					input: value,
					onError: () => errors.push(value),
					reconnect: () => (value === 1 ? 100 : false),
				};
			});
			return dispose;
		});
		try {
			await waitFor(() => errors.length === 1);
			setInput(2);
			await waitFor(() => errors.length === 2);
			await new Promise((resolve) => setTimeout(resolve, 150));
			expect(calls).toEqual(["1", "2"]);
			expect(errors).toEqual([1, 2]);
		} finally {
			dispose();
		}
	});
	it("follows the reactive input and closes the stream on dispose", async () => {
		const { utils, requests, aborted } = setup();
		const [input, setInput] = createSignal<number | typeof skipToken>(
			skipToken,
		);
		const seen: number[] = [];

		const { sub, dispose } = createRoot((dispose) => ({
			dispose,
			sub: createSubscription(utils.ticks, () => {
				const value = input();
				return value === skipToken
					? skipToken
					: { input: value, onData: (v) => seen.push(v) };
			}),
		}));

		await new Promise((r) => setTimeout(r, 10));
		expect(sub.status).toBe("idle");
		expect(requests).toHaveLength(0);

		setInput(2);
		await waitFor(() => sub.data === 21);
		expect(sub.status).toBe("active");
		expect(requests).toHaveLength(1);

		setInput(3);
		await waitFor(() => sub.data === 32);
		expect(aborted).toHaveLength(1);
		expect(requests).toHaveLength(2);

		dispose();
		await waitFor(() => aborted.length === 2);
		expect(seen).toEqual([20, 21, 30, 31, 32]);
	});

	it("reports connecting before the effect runs", () => {
		const { utils } = setup();
		// Read during setup, as a component body or SSR would, before effects flush.
		const { initial, dispose } = createRoot((dispose) => {
			const sub = createSubscription(utils.ticks, () => ({ input: 1 }));
			const skipped = createSubscription(utils.ticks, () => skipToken);
			return { dispose, initial: [sub.status, skipped.status] };
		});
		expect(initial).toEqual(["connecting", "idle"]);
		dispose();
	});

	it("drops the previous input when the options become undefined", async () => {
		const { utils, requests, aborted } = setup();
		const [input, setInput] = createSignal<number | undefined>(2);

		const { sub, dispose } = createRoot((dispose) => ({
			dispose,
			sub: createSubscription(utils.maybeTicks, () => {
				const value = input();
				return value === undefined ? undefined : { input: value };
			}),
		}));

		await waitFor(() => sub.data === 21);
		setInput(undefined);
		await waitFor(() => requests.length === 2);
		expect(aborted).toHaveLength(1);
		expect(
			new URL(requests[1]!, "http://test").searchParams.get("input"),
		).not.toBe("2");
		dispose();
	});

	it("does not resubscribe when only the callbacks change", async () => {
		const { utils, requests } = setup();
		const [label, setLabel] = createSignal("a");
		const seen: string[] = [];

		const { sub, dispose } = createRoot((dispose) => ({
			dispose,
			sub: createSubscription(utils.ticks, () => {
				const current = label();
				return { input: 2, onData: (v) => seen.push(`${current}${v}`) };
			}),
		}));

		await waitFor(() => sub.data === 21);
		setLabel("b");
		await new Promise((r) => setTimeout(r, 20));
		expect(requests).toHaveLength(1);
		expect(seen).toEqual(["a20", "a21"]);
		dispose();
	});
});
