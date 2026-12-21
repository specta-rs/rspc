const CONTEXT_HEADER_BRAND = Symbol.for("rspc.contextHeader");

/**
 * Arguments passed to a dynamic context header `value()` callback on every call,
 * retry, refetch, and page fetch (PROTOCOL.md CTX-06).
 */
export interface ContextHeaderValueArgs {
  signal: AbortSignal | undefined;
}

/**
 * Dynamic context header configuration separating stable cache identity (`id`)
 * from wire transport secret/value resolution (`value`).
 *
 * Never place raw tokens or secrets in `id`; `@rspc/tanstack-query` embeds `id`
 * in query keys so caches isolate identities without leaking tokens.
 */
export interface ContextHeaderConfig {
  readonly id: string;
  readonly value: (
    args: ContextHeaderValueArgs,
  ) => string | null | undefined | Promise<string | null | undefined>;
}

/**
 * Branded context header value carrying a stable cache identity (`id`) and a
 * per-call wire value producer (`value`). Construct with [`contextHeader`].
 */
export interface ContextHeaderValue<K extends string = string> {
  readonly [CONTEXT_HEADER_BRAND]: true;
  readonly key: K;
  readonly id: string;
  readonly value: (
    args: ContextHeaderValueArgs,
  ) => string | null | undefined | Promise<string | null | undefined>;
}

/**
 * Construct a branded [`ContextHeaderValue`] for a procedure's declared `ContextHeader`.
 *
 * - Dynamic form (`{ id, value }`): for rotating or secret headers (such as auth tokens),
 *   where `id` is a stable cache identity (e.g. user ID) and `value({ signal })` resolves
 *   a fresh wire header on every call, refetch, retry, and page fetch.
 * - Static shorthand (`contextHeader("tenant", "acme")`): for non-secret identifiers where
 *   the cache identity and wire header value are the same string.
 *   **Never** pass bearer tokens, API keys, or session secrets to the static shorthand—use the
 *   dynamic `{ id, value }` form so secrets never enter TanStack Query cache keys or devtools.
 */
export function contextHeader<const K extends string>(
  key: K,
  config: ContextHeaderConfig,
): ContextHeaderValue<K>;
export function contextHeader<const K extends string>(
  key: K,
  staticValue: string,
): ContextHeaderValue<K>;
export function contextHeader<const K extends string>(
  key: K,
  configOrValue: ContextHeaderConfig | string,
): ContextHeaderValue<K> {
  if (typeof key !== "string" || key.length === 0) {
    throw new TypeError("contextHeader key must be a non-empty string");
  }
  if (typeof configOrValue === "string") {
    if (configOrValue.length === 0) {
      throw new TypeError(`contextHeader("${key}", ...) value must be a non-empty string`);
    }
    const fixed = configOrValue;
    return Object.freeze({
      [CONTEXT_HEADER_BRAND]: true as const,
      key,
      id: fixed,
      value: () => fixed,
    });
  }
  if (
    !configOrValue ||
    typeof configOrValue !== "object" ||
    typeof configOrValue.id !== "string" ||
    configOrValue.id.length === 0 ||
    typeof configOrValue.value !== "function"
  ) {
    throw new TypeError(
      `contextHeader("${key}", ...) requires a non-empty string or { id: non-empty string, value: ({ signal }) => string | null | undefined | Promise<string | null | undefined> }`,
    );
  }
  const { id, value } = configOrValue;
  return Object.freeze({
    [CONTEXT_HEADER_BRAND]: true as const,
    key,
    id,
    value,
  });
}

/**
 * Runtime type guard for [`ContextHeaderValue`]. Works across dual ESM/CJS boundaries.
 */
export function isContextHeaderValue(value: unknown): value is ContextHeaderValue {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as Record<symbol, unknown>)[CONTEXT_HEADER_BRAND] === true
  );
}

/**
 * Extract a deterministic `{ [key]: id | null }` map for query/subscription cache keys.
 * Never invokes `.value()` and never exposes secret wire values.
 */
export function extractContextIds(
  context: Record<string, ContextHeaderValue | null> | undefined,
): Record<string, string | null> | undefined {
  if (!context) return undefined;
  const keys = Object.keys(context).toSorted();
  if (keys.length === 0) return undefined;
  const ids: Record<string, string | null> = {};
  for (const key of keys) {
    const entry = context[key];
    if (entry === null || entry === undefined) {
      ids[key] = null;
    } else if (isContextHeaderValue(entry)) {
      ids[key] = entry.id;
    } else {
      throw new TypeError(
        `Invalid context header value for key "${key}": construct values with contextHeader("${key}", ...)`,
      );
    }
  }
  return ids;
}
