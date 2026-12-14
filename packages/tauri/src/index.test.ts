import { RspcFrameworkError } from "@rspc/client";
import { beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock, channels, MockChannel } = vi.hoisted(() => {
	const channels: MockChannel[] = [];
	let nextId = 1;

	class MockChannel {
		id = nextId++;
		onmessage: (message: unknown) => void = () => {};

		constructor() {
			channels.push(this);
		}
	}

	return { invokeMock: vi.fn(), channels, MockChannel };
});

vi.mock("@tauri-apps/api/core", () => ({
	invoke: invokeMock,
	Channel: MockChannel,
}));

const { tauriTransport } = await import("./index");

beforeEach(() => {
	invokeMock.mockReset();
	invokeMock.mockResolvedValue({ type: "started" });
	channels.length = 0;
});

const NOT_FOUND = {
	"~rspc": true,
	variant: "NotFound",
	message: "procedure not found",
} as const;

const BAD_INPUT = {
	"~rspc": true,
	variant: "Deserialize",
	message: "invalid type: string",
} as const;

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

function subscribe() {
	const events: string[] = [];
	const errors: unknown[] = [];
	const data: unknown[] = [];

	const sub = tauriTransport().subscription(["users", "live"], null, {
		onStarted: () => {
			events.push("started");
		},
		onData: (value) => {
			events.push("data");
			data.push(value);
		},
		onError: (err) => {
			events.push("error");
			errors.push(err);
		},
		onComplete: () => {
			events.push("complete");
		},
	});

	return { sub, events, errors, data };
}

describe("tauriTransport subscriptions", () => {
	it("delivers an unknown-path failure via onError without onStarted", async () => {
		invokeMock.mockResolvedValueOnce({
			type: "failed",
			code: 404,
			value: NOT_FOUND,
		});

		const { events, errors } = subscribe();

		await vi.waitFor(() => expect(events).toContain("error"));
		expect(events).not.toContain("started");
		expect(errors[0]).toBeInstanceOf(RspcFrameworkError);
		expect((errors[0] as RspcFrameworkError).code).toBe("NotFound");
		expect((errors[0] as RspcFrameworkError).status).toBe(404);
	});

	it("delivers a bad-input failure via onError without onStarted", async () => {
		invokeMock.mockResolvedValueOnce({
			type: "failed",
			code: 400,
			value: BAD_INPUT,
		});

		const { events, errors } = subscribe();

		await vi.waitFor(() => expect(events).toContain("error"));
		expect(events).not.toContain("started");
		expect(errors[0]).toBeInstanceOf(RspcFrameworkError);
		expect((errors[0] as RspcFrameworkError).code).toBe("BadInput");
	});

	it("calls onStarted before buffered frames for a running subscription", async () => {
		const start = deferred<unknown>();
		invokeMock.mockResolvedValue({ type: "started" });
		invokeMock.mockReturnValueOnce(start.promise);

		const { events, data } = subscribe();
		const channel = channels.at(-1);
		expect(channel).toBeDefined();

		// Frames arrive before invoke resolves and must be buffered.
		channel?.onmessage({ code: 200, value: 1 });
		channel?.onmessage(null);
		expect(events).toEqual([]);

		start.resolve({ type: "started" });

		await vi.waitFor(() => expect(events).toContain("complete"));
		expect(events).toEqual(["started", "data", "complete"]);
		expect(data).toEqual([1]);
	});
});

describe("tauriTransport unary calls", () => {
	it("rejects with the pre-execution failure from the command result", async () => {
		invokeMock.mockResolvedValueOnce({
			type: "failed",
			code: 404,
			value: NOT_FOUND,
		});

		const outcome = await Promise.race([
			tauriTransport()
				.query(["missing"], null)
				.then(
					() => "resolved",
					(err) => err,
				),
			new Promise((resolve) => setTimeout(() => resolve("timeout"), 250)),
		]);

		expect(outcome).toBeInstanceOf(RspcFrameworkError);
		expect((outcome as RspcFrameworkError).code).toBe("NotFound");
	});

	it("resolves from a frame that arrives before invoke resolves", async () => {
		const start = deferred<unknown>();
		invokeMock.mockResolvedValue({ type: "started" });
		invokeMock.mockReturnValueOnce(start.promise);

		const result = tauriTransport().query(["version"], null);
		const channel = channels.at(-1);
		channel?.onmessage({ code: 200, value: "0.5.0" });
		start.resolve({ type: "started" });

		await expect(result).resolves.toBe("0.5.0");
	});
});
