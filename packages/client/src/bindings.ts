import { type ContextHeaderValue, isContextHeaderValue } from "./context";
import type { CallOptions, ProcedureContext } from "./types";

type Providers = NonNullable<CallOptions["context"]>;
export type Bindings = Readonly<
	Record<string, ContextHeaderValue | null | undefined>
>;

export interface ContextResolver {
	bind(bindings: Bindings): ContextResolver;
	bound(): Providers;
	resolve(
		path: readonly string[],
		overrides?: Providers,
		partial?: boolean,
	): Providers | undefined;
}

function validate(key: string, entry: Bindings[string]) {
	if (entry != null && (!isContextHeaderValue(entry) || entry.key !== key)) {
		throw new TypeError(`Expected contextHeader("${key}", ...)`);
	}
}

export function contextResolver(
	metadata: ProcedureContext | undefined,
	headers: CallOptions["contextHeaders"],
) {
	const requirements = new Map<string, ProcedureContext[number][1]>();
	const nullable = new Set<string>();
	for (const [path, keys] of metadata ?? []) {
		requirements.set(JSON.stringify(path), keys);
		for (const [key, required] of keys) if (!required) nullable.add(key);
	}
	function view(bound: Providers): ContextResolver {
		const frozen = Object.freeze(bound);
		return {
			bound: () => frozen,
			bind(bindings: Bindings) {
				if (!metadata) {
					throw new TypeError(
						"withContext requires generated procedureContext. Pass ...rpc or manifest to createClient().",
					);
				}
				const next: Providers = Object.assign(Object.create(null), bound);
				for (const [key, entry] of Object.entries(bindings)) {
					if (!headers || !Object.hasOwn(headers, key)) {
						throw new TypeError(`Unknown context header "${key}"`);
					}
					if (entry === null && !nullable.has(key)) {
						throw new TypeError(`Context header "${key}" is never optional`);
					}
					validate(key, entry);
					if (entry !== undefined) next[key] = entry;
				}
				return view(Object.freeze(next));
			},
			resolve(path: readonly string[], overrides?: Providers, partial = false) {
				if (!metadata) return overrides;
				const keys = requirements.get(JSON.stringify(path));
				if (!keys) return undefined;
				const result: Providers = Object.create(null);
				for (const [key, required] of keys) {
					const override =
						overrides && Object.hasOwn(overrides, key)
							? overrides[key]
							: undefined;
					const entry = override === undefined ? bound[key] : override;
					if (partial && (entry === undefined || (required && entry === null)))
						continue;
					if (required && entry == null) {
						throw new TypeError(`Missing required context header "${key}"`);
					}
					validate(key, entry);
					result[key] = entry ?? null;
				}
				return Object.freeze(result);
			},
		};
	}
	return view(Object.create(null));
}
