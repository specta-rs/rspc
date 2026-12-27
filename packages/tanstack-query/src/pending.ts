import type { ClientRuntime, HeadersInput } from "@rspc/client";
import { hashKey, type Mutation } from "@tanstack/query-core";

/** Snapshot headers into an immutable plain copy (preserving duplicate tuple headers). */
export function copyHeaders(
  headers: HeadersInput | undefined,
): Record<string, string> | [string, string][] | undefined {
  if (!headers) return;
  if (Array.isArray(headers)) return headers.map(([key, value]): [string, string] => [key, value]);
  if (typeof (headers as Headers).forEach !== "function") {
    return { ...(headers as Record<string, string>) };
  }
  const entries: [string, string][] = [];
  (headers as Headers).forEach((value, key) => {
    entries.push([key, value]);
  });
  return Object.fromEntries(entries);
}

/**
 * Canonical value hash for per-call `rspc.headers` so inline header objects passed across
 * re-renders compare equal when resuming a paused mutation or matching `pending()`.
 */
export function normalizeHeadersKey(
  headers: Record<string, string> | [string, string][] = {},
): string {
  const entries = (Array.isArray(headers) ? headers : Object.entries(headers)).map(
    ([name, value]) => [name.toLowerCase(), value],
  );
  // Stable, so repeated names keep the order in which they are sent.
  return hashKey(entries.toSorted(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

// TanStack may replace a paused mutation's function when its observer re-renders.
// Only a live rspc marker from the same client root, operation, projected identity hash, and
// header values can resume it, and execution stays on the original issuing `owner.runtime`.
// A dehydrated/rehydrated key loses this live marker and is rejected.
export const mutationMarker = (key: readonly unknown[]) => key.at(-1) as object;
export type MutationOwner = {
  root: object;
  runtime: ClientRuntime;
  operation: string;
  keyHash: string;
  headersKey: string;
};
export const mutationOwners = new WeakMap<object, MutationOwner>();
export const sameOwner = (a?: MutationOwner, b?: MutationOwner) =>
  !!a &&
  !!b &&
  a.root === b.root &&
  a.operation === b.operation &&
  a.keyHash === b.keyHash &&
  a.headersKey === b.headersKey;

/** A mutation procedure's utils, as `pending()` accepts them. */
export type PendingProcedure = {
  mutationKey(): readonly unknown[];
  readonly "~types": { input: unknown };
};
type MutationFamily = Record<string, PendingProcedure>;
type IsAny<T> = 0 extends 1 & T ? true : false;
type PendingInput<P extends PendingProcedure> =
  IsAny<P["~types"]["input"]> extends true
    ? any
    : [P["~types"]["input"]] extends [null]
      ? void
      : P["~types"]["input"];

/** One pending call of a mutation procedure. */
export interface PendingIntent<P extends PendingProcedure = PendingProcedure> {
  /** The input passed to `mutate(input)`. */
  readonly input: PendingInput<P>;
  /** Submission order within the `QueryClient`, the same `seq` that `optimistic` receives. */
  readonly seq: number;
  /** Not sent yet: offline, or queued behind an earlier write in the same `scope`. */
  readonly paused: boolean;
  /** `Date.now()` when the call was submitted. */
  readonly submittedAt: number;
}

/** Discriminated pending mutation intent returned by `useMutationState(pending(family))`. */
export type Pending<T extends MutationFamily> = {
  [K in keyof T & string]: { readonly kind: K } & PendingIntent<T[K]>;
}[keyof T & string];

/**
 * Typed options for TanStack Query's `useMutationState` selecting pending inputs of the given
 * rspc mutation procedures. Intents match by value of `(baseKey, path, projectedContextIds)` across
 * recreated client views while validating rspc-issued option ownership.
 *
 * Use it for the process itself, such as "Saving..." or a list of queued writes. To show what the
 * writes change, use `mutationOptions({ optimistic })`.
 */
export function pending<const T extends MutationFamily>(family: T) {
  const kinds = new Map(
    Object.entries(family).map(([kind, p]) => [hashKey(p.mutationKey()), kind]),
  );
  if (kinds.size !== Object.keys(family).length) {
    throw new TypeError("Expected each mutation procedure once");
  }
  const kindOf = (m: Mutation) => {
    const { mutationKey, mutationFn } = m.options;
    if (!mutationKey || !mutationFn) return;
    const owner = mutationOwners.get(mutationMarker(mutationKey));
    if (!sameOwner(owner, mutationOwners.get(mutationFn))) return;
    try {
      const keyHash = hashKey(mutationKey);
      if (keyHash === owner!.keyHash) return kinds.get(keyHash);
    } catch {
      return;
    }
  };
  return {
    filters: { status: "pending" as const, predicate: (m: Mutation) => kindOf(m) !== undefined },
    select: (m: Mutation) =>
      ({
        kind: kindOf(m),
        input: m.state.variables,
        seq: m.mutationId,
        paused: m.state.isPaused,
        submittedAt: m.state.submittedAt,
      }) as Pending<T>,
  };
}
