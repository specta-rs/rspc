import type { ClientRuntime } from "@rspc/client";
import { hashKey, type Mutation } from "@tanstack/query-core";

import type { RspcCallOptions } from "./types";

// TanStack may replace a paused mutation's function when its observer changes.
// Only the issuing client can resume it. A serialized key loses that ownership.
export const mutationMarker = (key: readonly unknown[]) => key.at(-1) as object;
export type MutationOwner = {
  runtime: ClientRuntime;
  operation: string;
  keyHash: string;
  headers: RspcCallOptions["headers"];
};
export const mutationOwners = new WeakMap<object, MutationOwner>();
export const sameOwner = (a?: MutationOwner, b?: MutationOwner) =>
  !!a && !!b && a.runtime === b.runtime && a.operation === b.operation && a.headers === b.headers;

/** A mutation procedure's utils, as `pending()` and pending views accept them. */
export type PendingProcedure = {
  mutationKey(): readonly unknown[];
  readonly "~types": { input: unknown };
};
type MutationFamily = Record<string, PendingProcedure>;
type PendingInput<P extends PendingProcedure> =
  | P["~types"]["input"]
  | (null extends P["~types"]["input"] ? undefined : never);

/** One pending call of a mutation procedure, as an optimistic reducer sees it. */
export interface PendingIntent<P extends PendingProcedure = PendingProcedure> {
  /** The input passed to `mutate({ input })`. */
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

type Variables = { input?: unknown; context?: unknown } | undefined;
const variablesOf = (m: Mutation) => m.state.variables as Variables;
const intentOf = (m: Mutation): PendingIntent => ({
  input: variablesOf(m)?.input,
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
    if (!mutationKey || !mutationFn || variablesOf(m)?.context !== undefined) return;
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
 * rspc mutation procedures. Intents match by value of `(baseKey, path, contextIds)` across
 * recreated client views while validating rspc-issued option ownership. Identity includes
 * all bound context IDs. Writes with per-call `context` overrides are skipped.
 */
export function pending<const T extends MutationFamily>(family: T) {
  const kinds = Object.keys(family);
  return selectPending<Pending<T>>(Object.values(family), (_, intent, index) => ({
    kind: kinds[index],
    ...intent,
  }));
}
