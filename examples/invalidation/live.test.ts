import {
	contextHeader,
	withContext,
	createClient,
	httpTransport,
	type Unsubscribable,
} from "@rspc/client";
import {
	createChangeFeed,
	createTanstackQueryUtils,
} from "@rspc/tanstack-query";
import {
	MutationObserver,
	QueryClient,
	QueryObserver,
} from "@tanstack/query-core";
import { expect, it, onTestFinished } from "vitest";
import { setupRustServer } from "../../packages/client/test/rust-server";
import { type Event, manifest } from "./live-bindings";

let url: string;
setupRustServer({
	packageName: "example-invalidation",
	target: "--bin",
	binary: "live",
	timeoutMs: 10_000,
	onReady: (address) => {
		url = address;
	},
});

function screen(
	user: string,
	cache = new QueryClient({
		defaultOptions: { queries: { staleTime: Infinity, retry: false } },
	}),
) {
	const context = {
		auth: contextHeader("auth", { id: user, value: () => `Bearer ${user}` }),
	};
	const requests: string[] = [];
	const events: Event[] = [];
	const errors: unknown[] = [];
	const gates = new Map<string, Promise<void>>();
	const client = withContext(
		createClient({
			manifest,
			transport: httpTransport({
				url,
				async fetch(target, init) {
					const name = new URL(target).pathname.split(".").at(-1)!;
					if (name !== "watch") {
						expect(init?.method).toBe(
							["edit", "revoke"].includes(name) ? "POST" : "GET",
						);
					}
					requests.push(name);
					const response = await fetch(target, init);
					// Hold a real response after the server has already taken its snapshot.
					const gate = gates.get(name);
					if (gate) {
						gates.delete(name);
						await gate;
					}
					return response;
				},
			}),
		}),
		context,
	);
	const { todos } = createTanstackQueryUtils(client, { singleFlight: true });
	const feed = createChangeFeed(cache, {
		context,
		paths: [
			["todos", "get"],
			["todos", "list"],
		],
	});
	const edit = new MutationObserver(
		cache,
		todos.edit.mutationOptions({
			correlate: ({ input }) => feed.expect(input.nonce),
		}),
	);
	const detail = todos.get.queryOptions({ input: 1 });
	const done = todos.list.queryOptions({ input: true });
	const other = todos.get.queryOptions({ input: 2 });
	const open = todos.list.queryOptions({ input: false });
	const stops = [
		new QueryObserver(cache, detail).subscribe(() => {}),
		new QueryObserver(cache, done).subscribe(() => {}),
	];
	let sub: Unsubscribable | undefined;
	let hold = false;
	let applied = Promise.resolve();
	function connect() {
		const ready = Promise.withResolvers<void>();
		sub = todos.watch.subscribe({
			onData(event) {
				events.push(event);
				if (!hold) applied = feed.receive(event);
				if (event.type === "ready")
					void applied.then(ready.resolve, ready.reject);
			},
			onError(error) {
				errors.push(error);
				ready.reject(error);
				if (error.kind === "domain" || error.kind === "middleware") {
					feed.close({ evict: true });
				}
			},
		});
		return ready.promise;
	}
	onTestFinished(() => {
		sub?.unsubscribe();
		feed.close();
		for (const stop of stops) stop();
		cache.clear();
	});
	return {
		cache,
		requests,
		errors,
		events,
		client,
		feed,
		gates,
		connect,
		other,
		open,
		disconnect: () => sub?.unsubscribe(),
		hold: () => {
			hold = true;
		},
		apply: async (revision: number) => {
			await expect.poll(() => events.at(-1)?.revision).toBe(revision);
			await applied;
		},
		load: () =>
			Promise.all([
				cache.fetchQuery(detail),
				cache.fetchQuery(done),
				cache.fetchQuery(open),
				cache.fetchQuery(other),
			]),
		detail: () => cache.getQueryData(detail.queryKey),
		done: () => cache.getQueryData(done.queryKey),
		write: (done: boolean, todo = 1) =>
			edit.mutate({
				input: { todo, done, nonce: crypto.randomUUID().replaceAll("-", "") },
			}),
	};
}

it("reconciles independent infinite-fresh caches over SSE and isolates a second account", async () => {
	const writer = screen("alice");
	const reader = screen("guest");
	// Share a QueryClient with the reader so even a broad path filter would be caught.
	const control = screen("bob", reader.cache);
	for (const s of [writer, reader, control]) {
		await s.load();
		s.requests.length = 0;
		await s.connect();
		expect(s.requests.sort()).toEqual(["get", "list", "watch"]);
		s.requests.length = 0;
	}
	await reader.load();
	await control.load();
	reader.requests.length = control.requests.length = 0;

	const receipt = Promise.withResolvers<void>();
	writer.gates.set("edit", receipt.promise);
	const pending = writer.write(true);
	await reader.apply(1);
	await expect.poll(() => writer.events.length).toBe(2);
	expect(reader.events[1]).toEqual({
		type: "change",
		revision: 1,
		changes: [
			{ path: ["todos", "list"] },
			{ path: ["todos", "get"], input: 1 },
		],
	});
	expect(writer.detail()?.done).toBe(false);
	expect(reader.detail()?.done).toBe(true);
	expect(reader.done()).toEqual([{ id: 1, done: true }]);
	expect(reader.requests.sort()).toEqual(["get", "list"]);
	expect(reader.cache.getQueryState(reader.other.queryKey)?.isInvalidated).toBe(
		false,
	);
	expect(reader.cache.getQueryState(reader.open.queryKey)?.isInvalidated).toBe(
		true,
	);
	receipt.resolve();
	await expect(pending).resolves.toEqual({ id: 1, done: true });
	await writer.apply(1);
	expect(writer.requests).toEqual(["edit"]);
	expect(writer.detail()).toEqual(reader.detail());
	expect(writer.done()).toEqual(reader.done());

	// Duplicate delivery, then a late echo and an actual disconnect across a commit.
	await reader.feed.receive(reader.events[1]!);
	expect(reader.requests).toHaveLength(2);
	reader.disconnect();
	reader.requests.length = 0;
	writer.hold();
	await writer.write(false);
	await writer.apply(2);
	await writer.feed.receive(writer.events[2]!);
	expect(writer.requests).toEqual(["edit", "edit"]);
	expect(reader.detail()?.done).toBe(true);
	expect(reader.requests).toEqual([]);
	await reader.connect();
	expect(reader.requests.sort()).toEqual(["get", "list", "watch"]);
	expect(reader.detail()?.done).toBe(false);
	expect(reader.done()).toEqual([]);

	// Lose a successful response. The independent stream must repair the writer.
	reader.requests.length = 0;
	const lost = Promise.withResolvers<void>();
	writer.gates.set("edit", lost.promise);
	const failed = writer.write(true);
	await writer.apply(3);
	const echo = writer.feed.receive(writer.events[3]!);
	await expect.poll(() => writer.gates.size).toBe(0);
	lost.reject(new Error("lost receipt"));
	await expect(failed).rejects.toMatchObject({ kind: "transport" });
	await echo;
	expect(writer.requests.slice(2).sort()).toEqual(["edit", "get", "list"]);
	expect(writer.detail()?.done).toBe(true);
	await reader.apply(3);
	expect(reader.requests.sort()).toEqual(["get", "list"]);

	await writer.client.todos.revoke.mutate(null);
	await expect.poll(() => reader.errors).toMatchObject([{ kind: "domain" }]);
	expect(reader.detail()).toBeUndefined();
	await expect(reader.client.todos.get.query(1)).rejects.toMatchObject({
		kind: "middleware",
	});
	const result = await writer.client.todos.edit.execute(
		{
			todo: 1,
			done: false,
			nonce: crypto.randomUUID().replaceAll("-", ""),
		},
		{},
	);
	await writer.apply(4);
	expect(writer.events.at(-1)).toMatchObject({
		type: "change",
		changes: result.invalidations,
	});
	expect(reader.events.at(-1)?.revision).toBe(3);
	expect(control.events).toMatchObject([{ type: "ready" }]);
	expect(control.requests).toEqual([]);
	expect(control.detail()?.done).toBe(false);
	expect(
		control.cache.getQueryState(control.open.queryKey)?.isInvalidated,
	).toBe(false);
});

it("supersedes a pending loader, recovers gaps and retains changes during a refresh", async () => {
	const writer = screen("bob");
	const reader = screen("bob");
	await reader.load();
	await reader.connect();
	reader.hold();
	reader.requests.length = 0;
	reader.cache.removeQueries({ queryKey: reader.other.queryKey });
	const old = Promise.withResolvers<void>();
	reader.gates.set("get", old.promise);
	const loader = reader.cache.fetchQuery(reader.other);
	await expect.poll(() => reader.gates.size).toBe(0);
	await writer.write(true, 2);
	await reader.apply(1);
	await reader.feed.receive(reader.events[1]!);
	await expect(loader).resolves.toEqual({ id: 2, done: true });
	old.resolve();
	expect(reader.requests.sort()).toEqual(["get", "get", "list"]);

	// Deliver revision 3 first. Its hint omits todo 1, so only a resync can fix it.
	reader.requests.length = 0;
	await writer.write(true);
	await writer.write(false, 2);
	await reader.apply(3);
	await reader.feed.receive(reader.events[3]!);
	await reader.feed.receive(reader.events[2]!);
	expect(reader.requests.sort()).toEqual(["get", "list"]);
	expect(reader.detail()?.done).toBe(true);
	expect(reader.done()).toEqual([{ id: 1, done: true }]);

	reader.requests.length = 0;
	const slow = Promise.withResolvers<void>();
	reader.gates.set("list", slow.promise);
	const resync = reader.feed.receive({ type: "resync", revision: 3 });
	await expect.poll(() => reader.gates.size).toBe(0);
	await writer.write(false);
	await writer.write(true, 2);
	await reader.apply(5);
	const trailing = reader.events.slice(4).map(reader.feed.receive);
	slow.resolve();
	await Promise.all([resync, ...trailing]);
	expect(reader.requests.sort()).toEqual(["get", "get", "list", "list"]);
	expect(reader.detail()?.done).toBe(false);
	expect(reader.done()).toEqual([{ id: 2, done: true }]);
});
