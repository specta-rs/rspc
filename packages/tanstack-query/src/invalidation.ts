import {
	type CallOptions,
	type ClientRuntime,
	extractContextIds,
	type Invalidation,
	matchesCollection,
	type RefreshRequest,
	type SingleFlightOptions,
} from "@rspc/client";
import {
	hashKey,
	type InfiniteData,
	type Query,
	type QueryClient,
	type QueryFilters,
} from "@tanstack/query-core";

type Ids = Record<string, string | null>;

// A pager may vary more than its cursor. Check every retained page, even
// when its result was empty. Hydration can leave us without the input builder.
export const pageInputs = new WeakMap<object, (param: unknown) => unknown>();

function matchesPages(query: Query, matches: (input: unknown) => boolean) {
	const build = pageInputs.get(query.options.queryFn as object);
	const data = query.state.data as InfiniteData<unknown> | undefined;
	if (
		!build ||
		query.state.fetchStatus !== "idle" ||
		!data?.pageParams?.length ||
		data.pageParams.length !== data.pages?.length
	)
		return true;
	try {
		return data.pageParams.some((param) => matches(build(param)));
	} catch {
		return true;
	}
}

// Keep segment boundaries, including literal dots. TanStack's partial key
// matcher would treat {id: 1} as a match for {id: 1, page: 2}.
export function hintPredicate(
	baseKey: readonly unknown[],
	ids: Ids | undefined,
	hints: readonly Invalidation[],
): (query: Query) => boolean {
	type Target = { exact: Set<string>; collections: unknown[] };
	const targets = new Map<string, Target | "all">();
	for (const hint of hints) {
		const path = hashKey([...baseKey, ...hint.path]);
		const target = targets.get(path) ?? {
			exact: new Set<string>(),
			collections: [],
		};
		if (target === "all") continue;
		if (Object.hasOwn(hint, "input")) target.exact.add(hashKey([hint.input]));
		else if (Object.hasOwn(hint, "collectionV1"))
			target.collections.push(hint.collectionV1);
		else {
			targets.set(path, "all");
			continue;
		}
		targets.set(path, target);
	}

	return (query) => {
		const { queryKey } = query;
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
		if (inputs === "all") return true;
		if (
			meta.type === "query" &&
			inputs.exact.has(hashKey([meta.input ?? null]))
		)
			return true;
		if (!inputs.collections.length) return false;
		const matches = (input: unknown) =>
			inputs.collections.some((key) => matchesCollection(key, input) !== false);
		return meta.type === "query"
			? matches(meta.input)
			: matchesPages(query, matches);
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

function isPaused(query: Query) {
	return query.state.fetchStatus === "paused";
}

export function report(error: unknown) {
	try {
		const host = globalThis as { reportError?: (error: unknown) => void };
		if (typeof host.reportError === "function") host.reportError(error);
		else console.error("rspc cache reconciliation failed", error);
	} catch {
		// Throwing here would let TanStack retry a write that already succeeded.
	}
}

export async function reconcile(
	client: QueryClient,
	matches: (query: Query) => boolean,
	applied = new Set<Query>(),
) {
	const filters: QueryFilters = {
		predicate: (q) => !applied.has(q) && matches(q),
	};
	// A loader awaiting fetchQuery must follow the replacement. TanStack
	// forwards silent cancellation only if the new fetch starts synchronously.
	const cache = client.getQueryCache();
	const pending: Promise<unknown>[] = [];
	for (const query of cache.findAll(filters)) {
		if (query.state.fetchStatus !== "fetching") continue;
		if (query.getObserversCount() && (query.isDisabled() || query.isStatic())) {
			void query.cancel({ revert: true });
			continue;
		}
		void query.cancel({ silent: true, revert: true });
		query.invalidate();
		if (cache.get(query.queryHash) !== query) continue;
		applied.add(query);
		const refreshed = query.fetch().catch(() => undefined);
		if (!isPaused(query)) pending.push(refreshed);
	}
	await Promise.all([...pending, client.invalidateQueries(filters)]);
}

export interface ChangeReceipt {
	client: QueryClient;
	scope: string;
	finish: (covered?: WeakSet<Query>) => void;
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
	correlate?: () => ChangeReceipt,
) {
	const providers = call?.context && { ...call.context };
	const ids = extractContextIds(providers);
	const receipt = correlate?.();
	if (
		receipt &&
		(receipt.client !== client || receipt.scope !== hashKey([baseKey, ids]))
	) {
		receipt.finish();
		throw new Error(
			"Change feed does not match the mutation cache and context",
		);
	}
	let covered: WeakSet<Query> | undefined;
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
			const affected =
				receipt && client.getQueryCache().findAll({ predicate: matches });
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
			await reconcile(client, matches, applied);
			// A later echo may also cover other entries or rescue a failed read.
			if (affected)
				covered = new WeakSet(
					affected.filter(
						(q) =>
							(q.state.isInvalidated && !q.isActive()) ||
							(q.state.status === "success" && !q.state.isInvalidated),
					),
				);
		} catch (err) {
			report(err);
		}
		return data;
	} finally {
		if (tracked) writes.active--;
		try {
			receipt?.finish(covered);
		} catch (error) {
			report(error);
		}
	}
}
