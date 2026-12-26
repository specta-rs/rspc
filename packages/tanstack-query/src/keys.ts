import type { ContextIds, ContextSelection } from "@rspc/client";
import type { DataTag, InfiniteData } from "@tanstack/query-core";

export type RspcPathKey = readonly unknown[];

export type RspcQueryKey = readonly unknown[];

export type RspcInfiniteQueryKey = readonly unknown[];

export type RspcMutationKey = readonly unknown[];

export type RspcSubscriptionKey = readonly unknown[];

export type RspcStreamedQueryKey = readonly unknown[];

export type TaggedQueryKey<TOutput, TError> = DataTag<RspcQueryKey, TOutput, TError>;

export type TaggedInfiniteQueryKey<TOutput, TPageParam, TError> = DataTag<
  RspcInfiniteQueryKey,
  InfiniteData<TOutput, TPageParam>,
  TError
>;

export type TaggedStreamedQueryKey<TData, TError> = DataTag<RspcStreamedQueryKey, TData, TError>;

/**
 * How the calling view serves the procedure, or `true` for an explicit `skipToken`. Without it a key
 * matches every identity.
 */
export type RspcKeyContext = ContextSelection | true;

export function buildPathKey(baseKey: readonly unknown[], path: readonly string[]): RspcPathKey {
  return [...baseKey, ...path];
}

function buildKeyMeta(
  type: "query" | "infinite" | "subscription" | "streamed",
  input: unknown,
  context?: RspcKeyContext,
): Record<string, unknown> {
  if (context === true) return { type, skipped: true };
  const meta: Record<string, unknown> = { type };
  // Named in the key so a query that stays idle explains itself in devtools. The rest of the
  // key (input and known context IDs) stays so `initialData` never leaks across inputs or tenants.
  if (context?.idle) {
    meta.skipped = true;
    if (context.waitingFor.length) meta.waitingFor = context.waitingFor;
    if (context.absent.length) meta.absent = context.absent;
  }
  if (context?.unbound.length) meta.unbound = context.unbound;
  if (input !== undefined && input !== null) meta.input = input;
  if (context?.ids) meta.context = context.ids;
  return meta;
}

export function buildQueryKey<TOutput, TError>(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  context?: RspcKeyContext,
): TaggedQueryKey<TOutput, TError> {
  const meta = buildKeyMeta("query", input, context);
  return [...baseKey, ...path, meta] as unknown as TaggedQueryKey<TOutput, TError>;
}

export function buildInfiniteQueryKey<TOutput, TPageParam, TError>(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  context?: RspcKeyContext,
  page?: { initialPageParam: TPageParam; pagerKey?: string },
): TaggedInfiniteQueryKey<TOutput, TPageParam, TError> {
  const meta = buildKeyMeta("infinite", input, context);
  if (page) meta.page = page;
  return [...baseKey, ...path, meta] as unknown as TaggedInfiniteQueryKey<
    TOutput,
    TPageParam,
    TError
  >;
}

// Vue Query copies arrays and plain objects. A frozen instance keeps its
// identity through that copy. Only the type and projected public IDs serialize.
class MutationMarker {
  readonly type = "mutation";
  declare readonly context?: ContextIds;
  declare readonly waitingFor?: readonly string[];
  declare readonly absent?: readonly string[];
  declare readonly unbound?: readonly string[];

  constructor({ ids, waitingFor, absent, unbound }: ContextSelection) {
    if (ids) this.context = Object.freeze({ ...ids });
    for (const [state, keys] of Object.entries({ waitingFor, absent, unbound })) {
      if (keys.length) Object.assign(this, { [state]: Object.freeze([...keys]) });
    }
    Object.freeze(this);
  }
}

export function buildMutationKey(
  baseKey: readonly unknown[],
  path: readonly string[],
  context: ContextSelection,
): RspcMutationKey {
  return [...baseKey, ...path, new MutationMarker(context)];
}

export function buildSubscriptionKey(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  context?: RspcKeyContext,
): RspcSubscriptionKey {
  return [...baseKey, ...path, buildKeyMeta("subscription", input, context)];
}

export function buildStreamedQueryKey<TData, TError>(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  context?: RspcKeyContext,
  reducerKey?: string,
): TaggedStreamedQueryKey<TData, TError> {
  const meta = buildKeyMeta("streamed", input, context);
  // Even default history must miss legacy entries that could hold any accumulator.
  if (context !== true) meta.reducerKey = reducerKey ?? null;
  return [...baseKey, ...path, meta] as unknown as TaggedStreamedQueryKey<TData, TError>;
}
