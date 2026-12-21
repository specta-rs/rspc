import { type Mutation, type QueryClient, replaceEqualDeep } from "@tanstack/query-core";

import { reconcileWatchers } from "./engine";
import {
  mutationOwners,
  type PendingIntent,
  type PendingProcedure,
  selectPending,
} from "./pending";

/** A mutation procedure and how one of its pending calls changes the data on screen. */
export type PendingRule<D, P extends PendingProcedure> = readonly [
  procedure: P,
  apply: (data: D, intent: PendingIntent<P>) => D,
];

/** One rule per mutation procedure that shows up in the same data. */
export type PendingRules<D, P extends readonly PendingProcedure[]> = {
  readonly [I in keyof P]: PendingRule<D, P[I]>;
};

// A mutation stays `pending` after its write is over: rspc holds it until every matched read has
// caught up, then TanStack awaits `onSuccess`. Each query catches up at its own moment inside that
// hold. The value is the attempt (`failureCount`) whose write is over, so a retry starts clean.
const reconciling = new WeakMap<Mutation, number>();
const witnesses = new WeakMap<QueryClient, Set<(mutation: Mutation) => void>>();

/** Whether the mutation's write is over and its reads are being brought up to date. */
export const isReconciling = (m: Mutation) => reconciling.get(m) === m.state.failureCount;

// TanStack hands `mutationFn` no handle to its own `Mutation` (TanStack/query#12870), so find it
// by value. Calls that share one variables object, or have none, are interchangeable here.
function markReconciling(client: QueryClient, keyHash: string, variables: unknown) {
  const self = client
    .getMutationCache()
    .findAll({ status: "pending" })
    .find(
      (m) =>
        !m.state.isPaused &&
        m.state.variables === variables &&
        !isReconciling(m) &&
        mutationOwners.get(m.options.mutationFn as object)?.keyHash === keyHash,
    );
  if (!self) return;
  reconciling.set(self, self.state.failureCount);
  for (const witness of witnesses.get(client) ?? []) witness(self);
}

/** Run `witness` at the moment a mutation's write is over, before any read reflects it. */
export function onReconciling(client: QueryClient, witness: (mutation: Mutation) => void) {
  const all = witnesses.get(client) ?? new Set();
  witnesses.set(client, all.add(witness));
  return () => void all.delete(witness);
}

/** Whether two values differ in content. Data derived inline is a new object every time. */
export const differs = (before: unknown, after: unknown) =>
  before !== after && replaceEqualDeep(before, after) !== before;

/** A pending mutation matched by a view, with the rule that applies to it. */
export interface PendingEntry {
  readonly mutation: Mutation;
  readonly rule: number;
  readonly intent: PendingIntent;
}

type AnyRule = readonly [PendingProcedure, (data: never, intent: never) => unknown];

/** Select the pending calls of the procedures of `rules` in `client`. */
export function pendingEntries(client: QueryClient, rules: readonly AnyRule[]) {
  // Views opt a client in; until the first one, mutations skip the bookkeeping entirely.
  reconcileWatchers.set(client, markReconciling);
  const procedures = rules.map((rule) => rule[0]);
  return selectPending(procedures, (mutation, intent, rule) => ({ mutation, intent, rule }));
}

/**
 * Fold the pending calls over `data` in ascending submission order, skipping those `data` already
 * reflects.
 *
 * Once a write is over, the first different data its view receives was read after it and contains
 * its result, however long the mutation itself stays `pending`. Each view decides `reflected` in
 * the way its framework renders. Rows a reducer rebuilds unchanged keep their identity.
 */
export function projectPending<D>(
  data: D,
  entries: readonly PendingEntry[],
  rules: readonly AnyRule[],
  reflected: (mutation: Mutation) => boolean,
  previous: unknown,
): D {
  if (data === undefined || !entries.length) return data;
  let view: D = data;
  const ordered = entries.toSorted((a, b) => a.intent.seq - b.intent.seq);
  for (const { mutation, rule, intent } of ordered) {
    if (view === undefined) break;
    if (!reflected(mutation)) {
      view = (rules[rule][1] as (data: D, intent: PendingIntent) => D)(view, intent);
    }
  }
  return view === data ? view : replaceEqualDeep(previous, view);
}
