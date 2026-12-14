import {
	type CallOptions,
	type ClientRuntime,
	extractContextIds,
	type Invalidation,
	type SingleFlightOptions,
} from "@rspc/client";
import {
	hashKey,
	type Query,
	type QueryClient,
	type QueryFilters,
} from "@tanstack/query-core";

import type { SingleFlightDiagnostic } from "./types";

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
	try {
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
	} catch (err) {
		report(err);
		return [];
	}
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
	observe?: (event: SingleFlightDiagnostic) => void,
	skip?: SingleFlightDiagnostic["reason"],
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
	let event: SingleFlightDiagnostic | undefined;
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
		if (observe) {
			event = {
				candidates: entries.length,
				received: refreshed.length,
				applied: 0,
				reason:
					skip ??
					(!offer || writes.generation !== generation
						? "overlapping-write"
						: !entries.length
							? "no-eligible-query"
							: !invalidations.length
								? "no-hints"
								: !refreshed.length
									? "no-results"
									: "stale-entry"),
			};
		}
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
					if (event) {
						event.applied = applied.size;
						event.reason = "applied";
					}
				} catch (err) {
					if (event) event.reason = "cache-error";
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
			if (event) event.reason = "cache-error";
			report(err);
		}
		return data;
	} finally {
		if (tracked) writes.active--;
		if (event && observe) {
			// Diagnostics cannot reject a confirmed write or delay its completion.
			try {
				void Promise.resolve(observe(event)).catch(report);
			} catch (err) {
				report(err);
			}
		}
	}
}
