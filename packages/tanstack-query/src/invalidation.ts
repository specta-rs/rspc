import {
	type CallOptions,
	type ClientRuntime,
	extractContextIds,
	type Invalidation,
	type RefreshRequest,
	type SingleFlightOptions,
} from "@rspc/client";
import {
	hashKey,
	type Query,
	type QueryClient,
	type QueryFilters,
} from "@tanstack/query-core";

type Ids = Record<string, string | null>;

// Keep segment boundaries, including literal dots. TanStack's partial key
// matcher would treat {id: 1} as a match for {id: 1, page: 2}.
function hintPredicate(
	baseKey: readonly unknown[],
	ids: Ids | undefined,
	hints: readonly Invalidation[],
): (query: Query) => boolean {
	const targets = new Map<string, Set<string> | "all">();
	for (const hint of hints) {
		const path = hashKey([...baseKey, ...hint.path]);
		const inputs = targets.get(path) ?? new Set<string>();
		if (inputs === "all") continue;
		targets.set(
			path,
			Object.hasOwn(hint, "input") ? inputs.add(hashKey([hint.input])) : "all",
		);
	}

	return ({ queryKey }) => {
		const meta = queryKey.at(-1) as
			| { type?: string; skipped?: boolean; input?: unknown; context?: Ids }
			| undefined;
		if (
			!meta ||
			meta.skipped ||
			(meta.type !== "query" && meta.type !== "infinite")
		)
			return false;
		const inputs = targets.get(hashKey(queryKey.slice(0, -1)));
		if (!inputs) return false;
		// Public queries are shared. Every declared context must agree with
		// the identity captured for this mutation, including optional nulls.
		if (
			meta.context &&
			!Object.entries(meta.context).every(
				([key, id]) => ids && Object.hasOwn(ids, key) && ids[key] === id,
			)
		)
			return false;
		return (
			inputs === "all" ||
			(meta.type === "query" && inputs.has(hashKey([meta.input ?? null])))
		);
	};
}

type Providers = CallOptions["context"];
type Owner = {
	runtime: ClientRuntime;
	queryHash: string;
	context: Providers;
	request: RefreshRequest;
};
const owners = new WeakMap<object, Owner>();

export function markQuery(fn: object, owner: Owner) {
	owners.set(fn, owner);
}

function ownerOf(fn: unknown) {
	return typeof fn === "function" ? owners.get(fn) : undefined;
}

function eligible(
	query: Query,
	runtime: ClientRuntime,
	baseKey: readonly unknown[],
	context: Providers,
) {
	const current = ownerOf(query.options.queryFn);
	if (
		!current ||
		!query.isActive() ||
		query.isStatic() ||
		query.state.status !== "success" ||
		query.state.fetchStatus !== "idle" ||
		query.state.isInvalidated ||
		query.queryHash !== hashKey(query.queryKey)
	)
		return false;
	const belongs = (owner: Owner | undefined) =>
		owner?.runtime.root === runtime.root &&
		owner.queryHash === query.queryHash &&
		hashKey([...baseKey, ...owner.request.path]) ===
			hashKey(query.queryKey.slice(0, -1)) &&
		Object.entries(owner.context ?? {}).every(
			([k, provider]) =>
				provider !== undefined &&
				context &&
				Object.hasOwn(context, k) &&
				context[k] === provider,
		);
	return (
		belongs(current) &&
		query.observers.every((o) => belongs(ownerOf(o.options.queryFn))) &&
		current.request
	);
}

function snapshot(
	client: QueryClient,
	runtime: ClientRuntime,
	baseKey: readonly unknown[],
	context: Providers,
	maxCandidates?: number,
) {
	try {
		return client
			.getQueryCache()
			.getAll()
			.flatMap((query) => {
				const request = eligible(query, runtime, baseKey, context);
				return request ? [{ query, state: query.state, request }] : [];
			})
			.sort(
				(a, b) =>
					b.state.dataUpdatedAt - a.state.dataUpdatedAt ||
					(a.query.queryHash < b.query.queryHash
						? -1
						: a.query.queryHash > b.query.queryHash
							? 1
							: 0),
			)
			.slice(0, maxCandidates);
	} catch (err) {
		report(err);
		return [];
	}
}

const staleInfinite = new WeakMap<QueryClient, WeakSet<Query>>();

function trackInfiniteStale(client: QueryClient, query: Query) {
	let tracked = staleInfinite.get(client);
	if (!tracked) {
		const set = new WeakSet<Query>();
		tracked = set;
		staleInfinite.set(client, set);
		const cache = client.getQueryCache();
		cache.subscribe((event) => {
			if (event.type === "removed") {
				set.delete(event.query);
				return;
			}
			if (
				event.type !== "updated" ||
				event.action.type !== "success" ||
				!set.has(event.query)
			)
				return;
			const fetchMore = (
				event.query.state.fetchMeta as { fetchMore?: unknown } | null
			)?.fetchMore;
			if (!event.action.manual && fetchMore) {
				// fetchNextPage/fetchPreviousPage preserved stale earlier pages and
				// cleared isInvalidated. Restore staleness immediately and refresh all
				// pages once the active fetch finishes its cleanup microtask.
				const target = event.query;
				target.invalidate();
				queueMicrotask(() => {
					if (
						set.has(target) &&
						cache.get(target.queryHash) === target &&
						target.isActive() &&
						!target.isStatic() &&
						target.state.fetchStatus === "idle"
					) {
						void target.fetch().catch(() => undefined);
					}
				});
			} else {
				set.delete(event.query);
			}
		});
	}
	tracked.add(query);
}

function isPaused(query: Query) {
	return query.state.fetchStatus === "paused";
}

function report(error: unknown) {
	try {
		const host = globalThis as { reportError?: (error: unknown) => void };
		if (typeof host.reportError === "function") host.reportError(error);
		else console.error("rspc cache reconciliation failed", error);
	} catch {
		// Throwing here would let TanStack retry a write that already succeeded.
	}
}

/** Only generated, explicitly non-invalidating mutations may skip overlap tracking. */
export async function executeMutation(
	runtime: ClientRuntime,
	client: QueryClient,
	baseKey: readonly unknown[],
	mode: SingleFlightOptions | "invalidate" | "nonInvalidating",
	path: readonly string[],
	input: unknown,
	call?: CallOptions,
) {
	const providers = call?.context && { ...call.context };
	const ids = extractContextIds(providers);
	const writes = runtime.writes.get(client) ?? { generation: 0, active: 0 };
	runtime.writes.set(client, writes);
	const tracked = mode !== "nonInvalidating";
	const offer = typeof mode === "object" && writes.active === 0;
	if (tracked) {
		writes.active++;
		writes.generation++;
	}
	const generation = writes.generation;
	try {
		const entries = offer
			? snapshot(client, runtime, baseKey, providers, mode.maxCandidates)
			: [];
		const opts =
			offer && entries.length
				? { ...call, ...mode, refresh: entries.map((e) => e.request) }
				: call;
		const { data, invalidations, refreshed } = await runtime.mutation(
			path,
			input,
			opts,
		);
		if (!invalidations.length) return data;
		// Stale bindings can miss a newly added invalidator. Honor its hints and
		// prevent other pending writes from applying older inline data.
		if (!tracked) writes.generation++;
		try {
			const matches = hintPredicate(baseKey, ids, invalidations);
			const applied = new Set<Query>();
			for (const { index, data: value } of refreshed) {
				const entry = entries[index];
				if (!entry || value === undefined || writes.generation !== generation)
					continue;
				try {
					const { query, state } = entry;
					if (
						client.getQueryCache().get(query.queryHash) !== query ||
						query.state !== state ||
						!matches(query) ||
						!eligible(query, runtime, baseKey, providers)
					)
						continue;
					query.setData(value, { manual: true });
					applied.add(query);
				} catch (err) {
					report(err);
				}
			}
			const filters: QueryFilters = {
				predicate: (q) => !applied.has(q) && matches(q),
			};
			// A loader awaiting fetchQuery must follow the replacement. TanStack
			// forwards silent cancellation only if the new fetch starts synchronously.
			const cache = client.getQueryCache();
			const pending: Promise<unknown>[] = [];
			for (const query of cache.findAll(filters)) {
				const meta = query.queryKey.at(-1) as { type?: string } | undefined;
				if (meta?.type === "infinite") trackInfiniteStale(client, query);
				if (query.state.fetchStatus !== "fetching") continue;
				const prevPromise = query.promise;
				if (
					query.getObserversCount() &&
					(query.isDisabled() || query.isStatic())
				) {
					void query.cancel({ revert: true });
					// If the retryer already resolved in the same JS turn, cancel was a
					// no-op and its microtask will commit stale data and clear isInvalidated.
					if (prevPromise && query.state.fetchStatus === "fetching") {
						pending.push(
							prevPromise.then(
								() => {
									if (
										cache.get(query.queryHash) === query &&
										query.state.fetchStatus === "idle"
									) {
										query.invalidate();
									}
								},
								() => undefined,
							),
						);
					}
					continue;
				}
				void query.cancel({ silent: true, revert: true });
				query.invalidate();
				if (cache.get(query.queryHash) !== query) continue;
				applied.add(query);
				if (prevPromise && query.state.fetchStatus === "fetching") {
					// Same-turn settlement race: wait for the already-resolved retryer
					// to commit and clear its handle, then re-invalidate and refetch.
					pending.push(
						prevPromise
							.catch(() => undefined)
							.then(() => {
								if (cache.get(query.queryHash) !== query) return;
								if (
									query.getObserversCount() &&
									(query.isDisabled() || query.isStatic())
								) {
									query.invalidate();
									return;
								}
								query.invalidate();
								if (query.state.fetchStatus !== "idle") {
									return query.promise?.catch(() => undefined);
								}
								const next = query.fetch().catch(() => undefined);
								return isPaused(query) ? undefined : next;
							}),
					);
					continue;
				}
				const refreshed = query.fetch().catch(() => undefined);
				if (!isPaused(query)) pending.push(refreshed);
			}
			await Promise.all([...pending, client.invalidateQueries(filters)]);
		} catch (err) {
			report(err);
		}
		return data;
	} finally {
		if (tracked) writes.active--;
	}
}
