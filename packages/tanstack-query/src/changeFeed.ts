import {
	type CallOptions,
	extractContextIds,
	type Invalidation,
} from "@rspc/client";
import { hashKey, type Query, type QueryClient } from "@tanstack/query-core";
import {
	type ChangeReceipt,
	hintPredicate,
	reconcile,
	report,
} from "./invalidation";

export type ChangeEvent =
	| { type: "ready" | "resync"; revision: number }
	| {
			type: "change";
			revision: number;
			id?: string;
			changes: readonly Invalidation[];
	  };

/** One authorized subscription and one exact context. The app owns the connection. */
export function createChangeFeed(
	client: QueryClient,
	options: {
		paths: readonly (readonly string[])[];
		context?: CallOptions["context"];
		baseKey?: readonly unknown[];
		/** Maximum wait for a matching local write before falling back to a read. */
		receiptTimeoutMs?: number;
	},
) {
	const baseKey = options.baseKey ?? ["rspc"];
	const ids = extractContextIds(options.context);
	const scope = hashKey([baseKey, ids]);
	const allowed = hintPredicate(
		baseKey,
		ids,
		options.paths.map((path) => ({ path })),
	);
	let revision: number | undefined;
	let closed = false;
	function inScope(query: Query) {
		if (!allowed(query)) return false;
		const meta = query.queryKey.at(-1) as { context?: typeof ids };
		return hashKey([baseKey, meta.context]) === scope;
	}
	const echoes = new Map<string, Promise<WeakSet<Query> | undefined>>();
	let queued = new Set<Query>();
	let refreshing = Promise.resolve();
	let scheduled: Promise<void> | undefined;

	// Keep one trailing pass. Each caller waits only for its own pass, even
	// when there is a continuous stream of changes.
	function flush() {
		const entries = queued;
		queued = new Set();
		scheduled = undefined;
		return reconcile(client, (query) => entries.has(query)).catch(report);
	}

	async function receive(event: ChangeEvent) {
		if (closed) return;
		const previous = revision;
		if (
			event.type === "change" &&
			previous !== undefined &&
			event.revision <= previous
		)
			return;
		// Record arrival before waiting for a receipt. A gap requires the full scope.
		revision = event.revision;
		const incremental =
			event.type === "change" &&
			previous !== undefined &&
			revision === previous + 1;
		const matches = incremental
			? hintPredicate(baseKey, ids, event.changes)
			: undefined;
		let covered: WeakSet<Query> | undefined;
		if (incremental && event.id) {
			const receipt = echoes.get(event.id);
			echoes.delete(event.id);
			if (receipt) {
				const deadline = Promise.withResolvers<undefined>();
				const timer = setTimeout(
					() => deadline.resolve(undefined),
					options.receiptTimeoutMs ?? 1000,
				);
				covered = await Promise.race([receipt, deadline.promise]);
				clearTimeout(timer);
				if (closed) return;
			}
		}
		// A loader must not resolve with an old snapshot while another read drains.
		const loaders = new Set<Query>();
		for (const query of client.getQueryCache().getAll()) {
			if (
				!inScope(query) ||
				(matches && !matches(query)) ||
				covered?.has(query)
			)
				continue;
			if (
				query.state.fetchStatus === "fetching" &&
				(query.state.data === undefined || !query.getObserversCount())
			) {
				queued.delete(query);
				loaders.add(query);
			} else queued.add(query);
		}
		if (queued.size && !scheduled) {
			refreshing = refreshing.then(flush);
			scheduled = refreshing;
		}
		const pending = loaders.size
			? reconcile(client, (query) => loaders.has(query))
			: undefined;
		await Promise.all([pending, scheduled]);
	}

	function expect(id: string): ChangeReceipt {
		if (closed || !id || echoes.has(id))
			throw new Error("Expected a unique change ID");
		const receipt = Promise.withResolvers<WeakSet<Query> | undefined>();
		// A disconnected writer might never see the echo. Eviction costs a refetch.
		if (echoes.size >= 128) echoes.delete(echoes.keys().next().value!);
		echoes.set(id, receipt.promise);
		return {
			client,
			scope,
			finish(covered) {
				if (!covered && echoes.get(id) === receipt.promise) echoes.delete(id);
				receipt.resolve(covered);
			},
		};
	}
	function close({ evict = false } = {}) {
		closed = true;
		queued.clear();
		echoes.clear();
		if (evict) client.removeQueries({ predicate: inScope });
	}

	return { receive, expect, close };
}
