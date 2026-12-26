import type { ClientRuntime } from "@rspc/client";
import { hashKey, type Mutation, type MutationFunctionContext } from "@tanstack/query-core";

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

// Track mutations whose earlier attempt already became uncertain (`write: "unknown"`),
// so a TanStack retry that fails locally before dispatch never downgrades certainty to `"rejected"`.
const uncertainMutations = new WeakSet<Mutation>();
export const markMutationUncertain = (mutation: Mutation) => {
  uncertainMutations.add(mutation);
};
export const isMutationUncertain = (mutation: Mutation) => uncertainMutations.has(mutation);

const claimed = new WeakMap<Mutation, number>();
const claims = new WeakMap<MutationFunctionContext, Mutation>();
/**
 * Find the `Mutation` behind a call of its `mutationFn`.
 *
 * Temporary zero-setup workaround until TanStack passes `ctx.mutationId` to `mutationFn`
 * (see TanStack/query#12870). Call this synchronously before the first `await`.
 *
 * Because inputs are flat, concurrent calls with equal primitive inputs (for example
 * `toggle.mutate("id1")` twice) look identical. Each attempt therefore claims the first
 * unclaimed pending mutation for the current `failureCount`. TanStack passes one context object to
 * every attempt of a mutation, so a retry keeps its first claim: equal calls that retry out of
 * order must not swap, or one would inherit the other's write certainty.
 */
export function claimMutation(ctx: MutationFunctionContext, keyHash: string, variables: unknown) {
  const own = claims.get(ctx);
  if (own) return own;
  const self = ctx.client
    .getMutationCache()
    .findAll({ status: "pending" })
    .find(
      (m) =>
        !m.state.isPaused &&
        Object.is(m.state.variables, variables) &&
        claimed.get(m) !== m.state.failureCount &&
        mutationOwners.get(m.options.mutationFn as object)?.keyHash === keyHash,
    );
  if (self) {
    claimed.set(self, self.state.failureCount);
    claims.set(ctx, self);
  }
  return self;
}

/** A mutation procedure's utils, as `pending()` and pending views accept them. */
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

/** One pending call of a mutation procedure, as an optimistic reducer sees it. */
export interface PendingIntent<P extends PendingProcedure = PendingProcedure> {
  /** The input passed to `mutate(input)`. */
  readonly input: PendingInput<P>;
  /** Submission order within the `QueryClient`. Unique, so `-seq` makes a temporary key. */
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

const intentOf = (m: Mutation): PendingIntent => ({
  input: m.state.variables,
  seq: m.mutationId,
  paused: m.state.isPaused,
  submittedAt: m.state.submittedAt,
});

/**
 * Mutation-cache filters for the pending calls of `procedures`, and a selector that is told which
 * of them issued each call. Matching is as `pending()` documents.
 */
export function selectPending<R>(
  procedures: readonly PendingProcedure[],
  select: (mutation: Mutation, intent: PendingIntent, index: number) => R,
) {
  const ops = new Map(procedures.map((p, index) => [hashKey(p.mutationKey()), index]));
  if (ops.size !== procedures.length) {
    throw new TypeError("Expected each mutation procedure once");
  }
  const indexOf = (m: Mutation) => {
    const { mutationKey, mutationFn } = m.options;
    if (!mutationKey || !mutationFn) return;
    const owner = mutationOwners.get(mutationMarker(mutationKey));
    if (!sameOwner(owner, mutationOwners.get(mutationFn))) return;
    try {
      const keyHash = hashKey(mutationKey);
      if (keyHash === owner!.keyHash) return ops.get(keyHash);
    } catch {
      return;
    }
  };
  return {
    filters: { status: "pending" as const, predicate: (m: Mutation) => indexOf(m) !== undefined },
    select: (m: Mutation) => select(m, intentOf(m), indexOf(m)!),
  };
}

/**
 * Typed options for TanStack Query's `useMutationState` selecting pending inputs of the given
 * rspc mutation procedures. Intents match by value of `(baseKey, path, projectedContextIds)` across
 * recreated client views while validating rspc-issued option ownership.
 */
export function pending<const T extends MutationFamily>(family: T) {
  const kinds = Object.keys(family);
  return selectPending<Pending<T>>(
    Object.values(family),
    (_, intent, index) =>
      ({
        kind: kinds[index],
        ...intent,
      }) as Pending<T>,
  );
}
