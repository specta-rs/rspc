import {
	type CallOptions,
	type ClientRuntime,
	extractContextIds,
	type Invalidation,
	type MutationResult,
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
		if (Object.hasOwn(hint, "input")) {
			inputs.add(hashKey([hint.input]));
			targets.set(path, inputs);
		} else {
			targets.set(path, "all");
		}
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

const ownership = Symbol("rspc.query");
type Providers = CallOptions["context"];
type Owner = {
	runtime: ClientRuntime;
	key: readonly unknown[];
	context: Providers;
	path: readonly string[];
};
type Owned = { [ownership]?: Owner };

export function markQuery(fn: object, owner: Owner) {
	Object.defineProperty(fn, ownership, { value: owner });
}

function eligible(
	query: Query,
	runtime: ClientRuntime,
	baseKey: readonly unknown[],
	context: Providers,
) {
	if (
		!(query.options.queryFn as Owned | undefined)?.[ownership] ||
		!query.isActive() ||
		query.isStatic() ||
		query.state.status !== "success" ||
		query.state.fetchStatus !== "idle" ||
		query.state.isInvalidated ||
		query.queryHash !== hashKey(query.queryKey)
	)
		return false;
	const belongs = (fn: unknown) => {
		const owner = (fn as Owned | undefined)?.[ownership];
		if (
			!owner ||
			owner.runtime !== runtime ||
			hashKey(owner.key) !== query.queryHash ||
			hashKey([...baseKey, ...owner.path]) !==
				hashKey(query.queryKey.slice(0, -1))
		)
			return false;
		const meta = owner.key.at(-1) as { context?: Ids };
		return (
			hashKey([extractContextIds(owner.context)]) === hashKey([meta.context]) &&
			Object.entries(owner.context ?? {}).every(
				([k, provider]) =>
					provider !== undefined &&
					context &&
					Object.hasOwn(context, k) &&
					context[k] === provider,
			)
		);
	};
	return (
		belongs(query.options.queryFn) &&
		query.observers.every((o) => belongs(o.options.queryFn))
	);
}

function snapshot(
	client: QueryClient,
	runtime: ClientRuntime,
	baseKey: readonly unknown[],
	context: Providers,
	maxCandidates?: number,
) {
	return client
		.getQueryCache()
		.getAll()
		.filter((q) => eligible(q, runtime, baseKey, context))
		.sort(
			(a, b) =>
				b.state.dataUpdatedAt - a.state.dataUpdatedAt ||
				(a.queryHash < b.queryHash ? -1 : a.queryHash > b.queryHash ? 1 : 0),
		)
		.slice(0, maxCandidates)
		.map((query) => {
			const meta = query.queryKey.at(-1) as { input?: unknown };
			const path = query.queryKey.slice(baseKey.length, -1) as string[];
			return {
				query,
				state: query.state,
				request: { path, input: meta.input ?? null },
			};
		});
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
	context: Providers,
	mode: SingleFlightOptions | "invalidate" | "nonInvalidating",
	execute: (refresh: readonly RefreshRequest[]) => Promise<MutationResult>,
) {
	const providers = context && { ...context };
	const ids = extractContextIds(providers);
	const writes = runtime.writes.get(client) ?? { generation: 0, active: 0 };
	runtime.writes.set(client, writes);
	const tracked = mode !== "nonInvalidating";
	const alone = tracked && writes.active === 0;
	if (tracked) {
		writes.active++;
		writes.generation++;
	}
	const generation = writes.generation;
	try {
		let entries: ReturnType<typeof snapshot> = [];
		if (typeof mode === "object" && alone) {
			try {
				entries = snapshot(
					client,
					runtime,
					baseKey,
					providers,
					mode.maxCandidates,
				);
			} catch (err) {
				report(err);
			}
		}
		const { data, invalidations, refreshed } = await execute(
			entries.map((e) => e.request),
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
				if (
					!entry ||
					value === undefined ||
					!alone ||
					writes.generation !== generation
				)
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
			// Prevent an earlier first fetch from satisfying this refresh.
			try {
				await client.cancelQueries(filters);
			} catch (err) {
				report(err);
			}
			await client.invalidateQueries(filters);
		} catch (err) {
			report(err);
		}
		return data;
	} finally {
		if (tracked) writes.active--;
	}
}
