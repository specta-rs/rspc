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

export function buildPathKey(baseKey: readonly unknown[], path: readonly string[]): RspcPathKey {
  return [...baseKey, ...path];
}

function buildKeyMeta(
  type: "query" | "infinite" | "subscription" | "streamed",
  input?: unknown,
  skipped?: boolean,
  context?: Record<string, string | null>,
): Record<string, unknown> {
  if (skipped) {
    return { type, skipped: true };
  }
  const meta: Record<string, unknown> = { type };
  if (input !== undefined && input !== null) {
    meta.input = input;
  }
  if (context !== undefined) {
    meta.context = context;
  }
  return meta;
}

export function buildQueryKey<TOutput, TError>(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  skipped?: boolean,
  context?: Record<string, string | null>,
): TaggedQueryKey<TOutput, TError> {
  const meta = buildKeyMeta("query", input, skipped, context);
  return [...baseKey, ...path, meta] as unknown as TaggedQueryKey<TOutput, TError>;
}

export function buildInfiniteQueryKey<TOutput, TPageParam, TError>(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  skipped?: boolean,
  context?: Record<string, string | null>,
  page?: { initialPageParam: TPageParam; pagerKey?: string },
): TaggedInfiniteQueryKey<TOutput, TPageParam, TError> {
  const meta = buildKeyMeta("infinite", input, skipped, context);
  if (page) meta.page = page;
  return [...baseKey, ...path, meta] as unknown as TaggedInfiniteQueryKey<
    TOutput,
    TPageParam,
    TError
  >;
}

// Vue Query copies arrays and plain objects. A frozen instance keeps its
// identity through that copy. Only the type and public IDs serialize.
class MutationMarker {
  readonly type = "mutation";
  declare readonly context?: Record<string, string | null>;

  constructor(context?: Record<string, string | null>) {
    if (context) this.context = Object.freeze({ ...context });
  }
}

export function buildMutationKey(
  baseKey: readonly unknown[],
  path: readonly string[],
  context?: Record<string, string | null>,
): RspcMutationKey {
  return [...baseKey, ...path, Object.freeze(new MutationMarker(context))];
}

export function buildSubscriptionKey(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  context?: Record<string, string | null>,
): RspcSubscriptionKey {
  const meta = buildKeyMeta("subscription", input, false, context);
  return [...baseKey, ...path, meta];
}

export function buildStreamedQueryKey<TData, TError>(
  baseKey: readonly unknown[],
  path: readonly string[],
  input?: unknown,
  skipped?: boolean,
  context?: Record<string, string | null>,
  reducerKey?: string,
): TaggedStreamedQueryKey<TData, TError> {
  const meta = buildKeyMeta("streamed", input, skipped, context);
  // Even default history must miss legacy entries that could hold any accumulator.
  if (!skipped) meta.reducerKey = reducerKey ?? null;
  return [...baseKey, ...path, meta] as unknown as TaggedStreamedQueryKey<TData, TError>;
}
