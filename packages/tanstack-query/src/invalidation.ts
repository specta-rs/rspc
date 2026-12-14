import type { Invalidation } from "@rspc/client";
import {
	hashKey,
	type QueryClient,
	type QueryFilters,
} from "@tanstack/query-core";

type Ids = Record<string, string | null>;

// Keep segment boundaries, including literal dots. TanStack's partial key
// matcher would treat {id: 1} as a match for {id: 1, page: 2}.
export async function invalidateQueries(
	client: QueryClient,
	baseKey: readonly unknown[],
	ids: Ids | undefined,
	hints: readonly Invalidation[],
): Promise<void> {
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

	const filters: QueryFilters = {
		predicate: ({ queryKey }) => {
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
		},
	};
	// In particular, prevent an earlier first fetch from satisfying this refresh.
	await client.cancelQueries(filters);
	await client.invalidateQueries(filters);
}
