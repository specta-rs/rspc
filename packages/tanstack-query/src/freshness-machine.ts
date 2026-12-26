import {
  type ChangeEvent,
  type ParsedRevision,
  parseRevision,
  type QueryFreshness,
  tagsHit,
} from "@rspc/client";

export type Ids = Record<string, string | null>;

export const MAX_SCOPE_RING = 512;
export const MAX_SEEN_OLD_EPOCHS = 16;
export const MAX_GAP_RANGES = 32;
export const MAX_SET_TIMEOUT_MS = 2_147_483_647;

/** Compile-time exhaustiveness helper for discriminated unions. */
export function assertNever(value: never): never {
  throw new Error(`Unexpected exhaustive variant: ${JSON.stringify(value)}`);
}

/** Clamp/validate a timer delay so `setTimeout` can never overflow 32-bit signed ms. */
export function clampSafeTimeoutMs(ms: number | undefined): number | undefined {
  return ms !== undefined && Number.isFinite(ms) && ms > 0 && ms <= MAX_SET_TIMEOUT_MS
    ? ms
    : undefined;
}

/**
 * Sound deep value comparator used to verify exact optimistic rollbacks without false
 * positives from `JSON.stringify` / `hashKey` collisions (`Map`, `Set`, `Date`, `RegExp`,
 * typed arrays, cycles, or distinct class instances).
 */
export function isSameCacheValue(a: unknown, b: unknown): boolean {
  return deepEq(a, b, new WeakMap());
}

function deepEq(a: unknown, b: unknown, seen: WeakMap<object, WeakSet<object>>): boolean {
  if (Object.is(a, b)) return true;
  if (!a || !b || typeof a !== "object" || typeof b !== "object") return false;
  const proto = Object.getPrototypeOf(a);
  if (proto !== Object.getPrototypeOf(b)) return false;

  let pair = seen.get(a);
  if (pair?.has(b)) return true;
  if (!pair) {
    pair = new WeakSet();
    seen.set(a, pair);
  }
  pair.add(b);

  if (a instanceof Date && b instanceof Date) return Object.is(a.getTime(), b.getTime());
  if (a instanceof RegExp && b instanceof RegExp)
    return a.source === b.source && a.flags === b.flags;
  if (ArrayBuffer.isView(a) && ArrayBuffer.isView(b)) {
    if (a.byteLength !== b.byteLength) return false;
    const ba = new Uint8Array(a.buffer, a.byteOffset, a.byteLength);
    const bb = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
    return ba.every((v, i) => v === bb[i]);
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (Object.hasOwn(a, i) !== Object.hasOwn(b, i) || !deepEq(a[i], b[i], seen)) return false;
    }
    return true;
  }
  if (a instanceof Map && b instanceof Map) {
    if (a.size !== b.size) return false;
    for (const [k, v] of a) if (!b.has(k) || !deepEq(v, b.get(k), seen)) return false;
    return true;
  }
  if (a instanceof Set && b instanceof Set) {
    if (a.size !== b.size) return false;
    for (const v of a) if (!b.has(v)) return false;
    return true;
  }
  if (proto !== Object.prototype && proto !== null) return false;
  const keysA = Object.keys(a);
  if (keysA.length !== Object.keys(b).length) return false;
  const ra = a as Record<string, unknown>;
  const rb = b as Record<string, unknown>;
  return keysA.every((k) => Object.hasOwn(b, k) && deepEq(ra[k], rb[k], seen));
}

export interface ChangeRingEntry {
  readonly epoch: string;
  readonly seq: number;
  readonly fromSeq: number | undefined;
  readonly tags: readonly string[];
  readonly evict: readonly string[];
}

/** Half-open revision interval `(from, to]` skipped by an out-of-order change. */
export interface SeqRange {
  readonly from: number;
  readonly to: number;
}

/**
 * Pure algebraic state of a single freshness scope.
 * - `"unattached"` carries NO `appliedSeq` field — compile-time impossible to deduplicate
 *   incoming SSE changes against query read watermarks before a change/feed watermark exists.
 * - `"attached"` carries `appliedSeq`, bounded causal ring, and canonical sorted disjoint `gapRanges`.
 */
export type ScopePhase =
  | {
      readonly kind: "unattached";
      readonly epoch: string;
      readonly observedMinSeq: number;
      readonly observedMaxSeq: number;
      /** Highest requested replay cursor, below which late reads are unmonitored until the first frame. */
      readonly monitoredFromSeq?: number | undefined;
      readonly seenOldEpochs: readonly string[];
      readonly epochGen: number;
      /** Causal start-clock of the request that established this epoch (Lamport order vs feed connect). */
      readonly establishedByStartGen: number;
    }
  | {
      readonly kind: "attached";
      readonly epoch: string;
      readonly appliedSeq: number;
      readonly observedMaxSeq: number;
      readonly ring: readonly ChangeRingEntry[];
      readonly minCoveredSeq: number;
      readonly gapRanges: readonly SeqRange[];
      readonly seenOldEpochs: readonly string[];
      readonly epochGen: number;
      readonly establishedByStartGen: number;
    };

/** Active change-feed connection state tracked inside the pure scope state machine. */
export interface FeedConnection {
  readonly id: number;
  readonly attempt: number;
  readonly handshakePending: boolean;
  /** Highest `epochGen` this connection has synchronized with (at connect or via accepted frame). */
  readonly syncedEpochGen: number;
}

/** Complete pure state of a freshness scope (causal watermarks + active feed connections). */
export interface ScopeMachineState {
  readonly phase: ScopePhase | undefined;
  readonly connections: readonly FeedConnection[];
}

export const EMPTY_SCOPE_MACHINE: ScopeMachineState = {
  phase: undefined,
  connections: [],
};

/** Remote SSE events never carry local mutation `ids` (compile-time isolation). */
export type ChangeOrigin =
  | {
      readonly kind: "local";
      readonly ids?: Ids | undefined;
      /** `epochGeneration` when the mutation was dispatched; orders its receipt against the scope. */
      readonly epochGen?: number | undefined;
    }
  | { readonly kind: "remote" };

/**
 * All causal events accepted by `reduceScope`.
 * Guard fields are intentionally NON-optional (`T | undefined` / `boolean`) so callers and model
 * checkers are forced by TypeScript to supply every guard explicitly.
 */
export type ScopeEvent =
  | {
      readonly kind: "query-response";
      readonly scope: string;
      readonly rev: string;
      readonly tags: readonly string[];
      readonly fetchStartEpochGen: number;
    }
  | {
      readonly kind: "feed-connect";
      readonly connId: number;
      readonly attempt: number;
      readonly after: string | undefined;
      readonly handshakeStartEpochGen: number;
    }
  | {
      readonly kind: "feed-disconnect";
      readonly connId: number;
    }
  | {
      readonly kind: "ready";
      readonly connId: number | undefined;
      readonly scope: string;
      readonly rev: string;
      readonly cachedMinSeq: number | undefined;
      readonly hasHydratedQueries: boolean;
    }
  | {
      readonly kind: "resync";
      readonly connId: number | undefined;
      readonly scope: string;
      readonly rev: string;
    }
  | {
      readonly kind: "change";
      readonly connId: number | undefined;
      readonly scope: string | undefined;
      readonly change: ChangeEvent;
      readonly origin: ChangeOrigin;
      readonly cachedMinSeq: number | undefined;
      readonly hasHydratedQueries: boolean;
    };

export type ScopeEffect =
  | { readonly kind: "duplicate" }
  | {
      readonly kind: "evict";
      readonly scope: string | undefined;
      readonly tags: readonly string[];
      readonly origin: ChangeOrigin;
    }
  | {
      readonly kind: "invalidate-tags";
      readonly scope: string | undefined;
      readonly tags: readonly string[];
      readonly origin: ChangeOrigin;
    }
  | {
      readonly kind: "resync-all";
      readonly scope: string;
      /** An explicit resync abandoned history through this revision. */
      readonly clearBelow?: ParsedRevision;
    }
  | { readonly kind: "resync-hydrated"; readonly scope: string }
  | {
      readonly kind: "resync-below";
      readonly scope: string;
      readonly epoch: string;
      readonly seq: number;
    };

export type QueryEvalDecision =
  | { readonly kind: "accept" }
  | { readonly kind: "accept-new-epoch"; readonly scope: string }
  | { readonly kind: "reject-stale" };

export interface ScopeReduction {
  readonly nextMachine: ScopeMachineState;
  readonly nextEpochGen: number;
  readonly effects: readonly ScopeEffect[];
  readonly decision: QueryEvalDecision | undefined;
}

// ============================================================================
// Branded Epoch Admission Proof (Compile-Time Single Authority for Epoch Changes)
// ============================================================================

declare const EpochProofBrand: unique symbol;

interface EpochProof {
  readonly [EpochProofBrand]: true;
  readonly epoch: string;
  readonly epochGen: number;
  readonly establishedByStartGen: number;
  readonly seenOldEpochs: readonly string[];
}

type EpochAdmission =
  | { readonly kind: "reject" }
  | {
      readonly kind: "same";
      readonly phase: ScopePhase;
      readonly proof: EpochProof;
    }
  | { readonly kind: "advance"; readonly proof: EpochProof };

function appendOldEpoch(existing: readonly string[], oldEpoch: string): readonly string[] {
  if (existing.includes(oldEpoch)) return existing;
  const next = [...existing, oldEpoch];
  return next.length > MAX_SEEN_OLD_EPOCHS ? next.slice(-MAX_SEEN_OLD_EPOCHS) : next;
}

/**
 * Single authoritative epoch-admission gate for ALL scope transitions.
 * Every new epoch or phase construction MUST obtain an `EpochProof` here, making retired-epoch
 * resurrection or bypassed handshake-generation checks compile-time impossible.
 */
function admitEpoch(
  phase: ScopePhase | undefined,
  epochGen: number,
  incomingEpoch: string,
  originEpochGen: number | undefined,
  isFeedFrame: boolean,
): EpochAdmission {
  if (phase && phase.epoch === incomingEpoch) {
    return {
      kind: "same",
      phase,
      proof: {
        epoch: phase.epoch,
        epochGen: phase.epochGen,
        establishedByStartGen: phase.establishedByStartGen,
        seenOldEpochs: phase.seenOldEpochs,
      } as EpochProof,
    };
  }
  const blockingGen = phase ? (isFeedFrame ? phase.establishedByStartGen : phase.epochGen) : 0;
  if (
    phase &&
    (phase.seenOldEpochs.includes(incomingEpoch) ||
      (originEpochGen !== undefined && blockingGen > originEpochGen))
  ) {
    return { kind: "reject" };
  }
  const nextGen = epochGen + 1;
  const establishedByStartGen =
    !phase && !isFeedFrame && originEpochGen !== undefined ? originEpochGen : nextGen;
  return {
    kind: "advance",
    proof: {
      epoch: incomingEpoch,
      epochGen: nextGen,
      establishedByStartGen,
      seenOldEpochs: phase ? appendOldEpoch(phase.seenOldEpochs, phase.epoch) : [],
    } as EpochProof,
  };
}

function bumpEpochGen(proof: EpochProof, epochGen: number): EpochProof {
  const nextGen = epochGen + 1;
  return {
    ...proof,
    epochGen: nextGen,
    establishedByStartGen: nextGen,
  };
}

function unattachScope(
  proof: EpochProof,
  seq: number,
): Extract<ScopePhase, { kind: "unattached" }> {
  return {
    kind: "unattached",
    epoch: proof.epoch,
    observedMinSeq: seq,
    observedMaxSeq: seq,
    seenOldEpochs: proof.seenOldEpochs,
    epochGen: proof.epochGen,
    establishedByStartGen: proof.establishedByStartGen,
  };
}

function attachScope(
  proof: EpochProof,
  seq: number,
  opts?: {
    observedMaxSeq?: number;
    ring?: readonly ChangeRingEntry[];
    minCoveredSeq?: number;
    gapRanges?: readonly SeqRange[];
  },
): Extract<ScopePhase, { kind: "attached" }> {
  return {
    kind: "attached",
    epoch: proof.epoch,
    appliedSeq: seq,
    observedMaxSeq: Math.max(opts?.observedMaxSeq ?? seq, seq),
    ring: opts?.ring ?? [],
    minCoveredSeq: opts?.minCoveredSeq ?? seq,
    gapRanges: opts?.gapRanges ?? [],
    seenOldEpochs: proof.seenOldEpochs,
    epochGen: proof.epochGen,
    establishedByStartGen: proof.establishedByStartGen,
  };
}

function appendRing(
  ring: readonly ChangeRingEntry[],
  minCoveredSeq: number,
  entry: ChangeRingEntry,
): { ring: readonly ChangeRingEntry[]; minCoveredSeq: number } {
  const next = [...ring, entry];
  if (next.length <= MAX_SCOPE_RING) return { ring: next, minCoveredSeq };
  const dropped = next.shift();
  return {
    ring: next,
    minCoveredSeq: dropped ? Math.max(minCoveredSeq, dropped.seq) : minCoveredSeq,
  };
}

/**
 * A single insertion or split can add at most one range. Widen the newest pair
 * on overflow: this may replay an already seen eviction, but never hides an
 * unresolved one, and ordered replay can still drain the oldest ranges first.
 */
function boundGapRanges(ranges: SeqRange[]): readonly SeqRange[] {
  if (ranges.length > MAX_GAP_RANGES) {
    const last = ranges.pop()!;
    ranges[MAX_GAP_RANGES - 1] = { from: ranges[MAX_GAP_RANGES - 1].from, to: last.to };
  }
  return ranges;
}

function addGapRange(existing: readonly SeqRange[], range: SeqRange): readonly SeqRange[] {
  if (range.from >= range.to) return existing;
  const merged: SeqRange[] = [];
  for (const cur of [...existing, range].toSorted((a, b) => a.from - b.from || a.to - b.to)) {
    const prev = merged[merged.length - 1];
    if (prev && cur.from <= prev.to) {
      merged[merged.length - 1] = {
        from: prev.from,
        to: Math.max(prev.to, cur.to),
      };
    } else {
      merged.push(cur);
    }
  }
  return boundGapRanges(merged);
}

function exciseFromGapRanges(
  existing: readonly SeqRange[],
  seq: number,
): { readonly found: boolean; readonly next: readonly SeqRange[] } {
  let found = false;
  const next: SeqRange[] = [];
  for (const g of existing) {
    if (!found && seq > g.from && seq <= g.to) {
      found = true;
      if (seq - 1 > g.from) next.push({ from: g.from, to: seq - 1 });
      if (seq < g.to) next.push({ from: seq, to: g.to });
    } else {
      next.push(g);
    }
  }
  if (!found) return { found: false, next: existing };
  return {
    found: true,
    next: boundGapRanges(next),
  };
}

/** Pure causal staleness check executed BEFORE accepting a query response or SFM slot. */
export function isQueryRevStale(
  phase: ScopePhase | undefined,
  queryRevStr: string,
  queryTags: readonly string[],
  fetchStartEpochGen = Number.MAX_SAFE_INTEGER,
): boolean {
  const qRev = parseRevision(queryRevStr);
  if (!qRev || !phase) return false;
  if (qRev.epoch !== phase.epoch) {
    return phase.seenOldEpochs.includes(qRev.epoch) || phase.epochGen > fetchStartEpochGen;
  }
  if (phase.kind === "unattached") {
    return phase.monitoredFromSeq !== undefined && qRev.seq < phase.monitoredFromSeq;
  }
  if (qRev.seq >= phase.appliedSeq) return false;
  if (qRev.seq < phase.minCoveredSeq) return true;
  return phase.ring.some(
    (entry) =>
      entry.seq > qRev.seq &&
      (queryTags.length === 0 || tagsHit(queryTags, entry.tags) || tagsHit(queryTags, entry.evict)),
  );
}

/**
 * Unified pure causal reducer for a single freshness scope.
 * Centralizes connection-ID filtering, handshake-generation tracking, branded epoch admission,
 * gap tracking, and effect synthesis in one exhaustive state machine.
 */
export function reduceScope(
  machine: ScopeMachineState,
  epochGen: number,
  event: ScopeEvent,
): ScopeReduction {
  const { phase, connections } = machine;
  // Distinct live identities may discover the same scope in either order. Only
  // disconnect retires an ID. Each handshake keeps its own epoch barrier.
  const connId = "connId" in event ? event.connId : undefined;
  const conn = connId === undefined ? undefined : connections.find((c) => c.id === connId);
  if (event.kind === "feed-connect" ? conn !== undefined : connId !== undefined && !conn) {
    return { nextMachine: machine, nextEpochGen: epochGen, effects: [], decision: undefined };
  }
  const syncConnections = (gen: number) => {
    if (!conn || (!conn.handshakePending && conn.syncedEpochGen >= gen)) return connections;
    const synced = {
      ...conn,
      handshakePending: false,
      syncedEpochGen: Math.max(conn.syncedEpochGen, gen),
    };
    return connections.map((c) => (c === conn ? synced : c));
  };

  switch (event.kind) {
    case "feed-connect": {
      const isFreshConnect = event.handshakeStartEpochGen >= epochGen;
      const nextEpochGen = isFreshConnect ? event.handshakeStartEpochGen + 1 : epochGen;
      const nextConn: FeedConnection = {
        id: event.connId,
        attempt: event.attempt,
        handshakePending: true,
        // Record the pre-bump clock so queries started BEFORE connect have `startGen <= syncedEpochGen`,
        // while queries started AFTER connect have `startGen >= nextEpochGen > syncedEpochGen`!
        syncedEpochGen: event.handshakeStartEpochGen,
      };
      const rev = parseRevision(event.after);
      const nextPhase =
        rev && phase?.kind === "unattached" && phase.epoch === rev.epoch
          ? { ...phase, monitoredFromSeq: Math.max(phase.monitoredFromSeq ?? 0, rev.seq) }
          : phase;
      return {
        nextMachine: { phase: nextPhase, connections: [...connections, nextConn] },
        nextEpochGen,
        effects: [],
        decision: undefined,
      };
    }

    case "feed-disconnect": {
      return {
        nextMachine: { phase, connections: connections.filter((c) => c !== conn) },
        nextEpochGen: epochGen,
        effects: [],
        decision: undefined,
      };
    }

    case "query-response": {
      const qRev = parseRevision(event.rev);
      if (!qRev) {
        return {
          nextMachine: machine,
          nextEpochGen: epochGen,
          effects: [],
          decision: { kind: "accept" },
        };
      }
      if (isQueryRevStale(phase, event.rev, event.tags, event.fetchStartEpochGen)) {
        return {
          nextMachine: machine,
          nextEpochGen: epochGen,
          effects: [],
          decision: { kind: "reject-stale" },
        };
      }
      const adm = admitEpoch(phase, epochGen, qRev.epoch, event.fetchStartEpochGen, false);
      switch (adm.kind) {
        case "reject":
          return {
            nextMachine: machine,
            nextEpochGen: epochGen,
            effects: [],
            decision: { kind: "reject-stale" },
          };
        case "advance":
          return {
            nextMachine: { phase: unattachScope(adm.proof, qRev.seq), connections },
            nextEpochGen: adm.proof.epochGen,
            effects: phase ? [{ kind: "resync-all", scope: event.scope }] : [],
            decision: phase ? { kind: "accept-new-epoch", scope: event.scope } : { kind: "accept" },
          };
        case "same":
          if (adm.phase.kind === "unattached") {
            return {
              nextMachine: {
                phase: {
                  ...adm.phase,
                  observedMinSeq: Math.min(adm.phase.observedMinSeq, qRev.seq),
                  observedMaxSeq: Math.max(adm.phase.observedMaxSeq, qRev.seq),
                },
                connections,
              },
              nextEpochGen: epochGen,
              effects: [],
              decision: { kind: "accept" },
            };
          }
          return {
            nextMachine: {
              phase:
                qRev.seq > adm.phase.observedMaxSeq
                  ? { ...adm.phase, observedMaxSeq: qRev.seq }
                  : adm.phase,
              connections,
            },
            nextEpochGen: epochGen,
            effects: [],
            decision: { kind: "accept" },
          };
        default:
          return assertNever(adm);
      }
    }

    case "ready": {
      const rev = parseRevision(event.rev);
      if (!rev) {
        return {
          nextMachine: machine,
          nextEpochGen: epochGen,
          effects: [],
          decision: undefined,
        };
      }
      const originGen = conn?.syncedEpochGen;
      // A `ready` frame can only transition epochs during the initial handshake before a newer
      // epoch was observed; a late `ready` after handshake completion on a different epoch is stale.
      if (
        event.connId !== undefined &&
        conn &&
        !conn.handshakePending &&
        phase &&
        phase.epoch !== rev.epoch
      ) {
        return {
          nextMachine: machine,
          nextEpochGen: epochGen,
          effects: [],
          decision: undefined,
        };
      }
      const adm = admitEpoch(phase, epochGen, rev.epoch, originGen, true);
      switch (adm.kind) {
        case "reject":
          return {
            nextMachine: machine,
            nextEpochGen: epochGen,
            effects: [],
            decision: undefined,
          };
        case "advance": {
          const nextConnections = syncConnections(adm.proof.epochGen);
          const effects: readonly ScopeEffect[] = phase
            ? [{ kind: "resync-all", scope: event.scope }]
            : event.hasHydratedQueries
              ? [{ kind: "resync-hydrated", scope: event.scope }]
              : [];
          return {
            nextMachine: {
              phase: attachScope(adm.proof, rev.seq),
              connections: nextConnections,
            },
            nextEpochGen: adm.proof.epochGen,
            effects,
            decision: undefined,
          };
        }
        case "same": {
          const nextConnections = syncConnections(adm.proof.epochGen);
          if (adm.phase.kind === "attached") {
            if (rev.seq <= adm.phase.appliedSeq) {
              return {
                nextMachine: { phase: adm.phase, connections: nextConnections },
                nextEpochGen: epochGen,
                effects: event.hasHydratedQueries
                  ? [{ kind: "resync-hydrated", scope: event.scope }]
                  : [],
                decision: undefined,
              };
            }
            return {
              nextMachine: {
                phase: attachScope(adm.proof, rev.seq, {
                  observedMaxSeq: adm.phase.observedMaxSeq,
                  gapRanges: addGapRange(adm.phase.gapRanges, {
                    from: adm.phase.appliedSeq,
                    to: rev.seq,
                  }),
                }),
                connections: nextConnections,
              },
              nextEpochGen: epochGen,
              effects: [{ kind: "resync-all", scope: event.scope }],
              decision: undefined,
            };
          }
          const oldestSeq = event.cachedMinSeq ?? adm.phase.observedMinSeq;
          const effects: ScopeEffect[] = [];
          if (rev.seq > oldestSeq) {
            effects.push({
              kind: "resync-below",
              scope: event.scope,
              epoch: rev.epoch,
              seq: rev.seq,
            });
          } else if (event.hasHydratedQueries) {
            effects.push({ kind: "resync-hydrated", scope: event.scope });
          }
          return {
            nextMachine: {
              phase: attachScope(adm.proof, rev.seq, {
                observedMaxSeq: adm.phase.observedMaxSeq,
                gapRanges: rev.seq > oldestSeq ? [{ from: oldestSeq, to: rev.seq }] : [],
              }),
              connections: nextConnections,
            },
            nextEpochGen: epochGen,
            effects,
            decision: undefined,
          };
        }
        default:
          return assertNever(adm);
      }
    }

    case "resync": {
      const effects: readonly ScopeEffect[] = [{ kind: "resync-all", scope: event.scope }];
      const rev = parseRevision(event.rev);
      if (!rev) {
        return {
          nextMachine: {
            phase: undefined,
            connections: syncConnections(epochGen),
          },
          nextEpochGen: epochGen,
          effects,
          decision: undefined,
        };
      }
      const originGen = conn?.syncedEpochGen;
      const adm = admitEpoch(phase, epochGen, rev.epoch, originGen, true);
      switch (adm.kind) {
        case "reject":
          return {
            nextMachine: machine,
            nextEpochGen: epochGen,
            effects: [],
            decision: undefined,
          };
        case "same": {
          if (adm.phase.kind === "attached" && rev.seq < adm.phase.appliedSeq) {
            return {
              nextMachine: {
                phase: adm.phase,
                connections: syncConnections(adm.proof.epochGen),
              },
              nextEpochGen: epochGen,
              effects: [],
              decision: undefined,
            };
          }
          const bumped = bumpEpochGen(adm.proof, epochGen);
          // The server may no longer be able to replay these changes. Before
          // forgetting a gap, clear data that could predate a missed eviction,
          // even if the observer is disabled or its refetch will fail.
          const previous =
            adm.phase.kind === "attached"
              ? adm.phase.appliedSeq
              : Math.min(adm.phase.observedMinSeq, adm.phase.monitoredFromSeq ?? Infinity);
          const lastGap = adm.phase.kind === "attached" ? adm.phase.gapRanges.at(-1) : undefined;
          const clearBelow =
            rev.seq > previous ? rev : lastGap && { epoch: rev.epoch, seq: lastGap.to };
          return {
            nextMachine: {
              phase: attachScope(bumped, rev.seq),
              connections: syncConnections(bumped.epochGen),
            },
            nextEpochGen: bumped.epochGen,
            effects: [{ kind: "resync-all", scope: event.scope, clearBelow }],
            decision: undefined,
          };
        }
        case "advance":
          return {
            nextMachine: {
              phase: attachScope(adm.proof, rev.seq),
              connections: syncConnections(adm.proof.epochGen),
            },
            nextEpochGen: adm.proof.epochGen,
            effects,
            decision: undefined,
          };
        default:
          return assertNever(adm);
      }
    }

    case "change": {
      const { scope, change, origin } = event;
      const emit = (resync: boolean): ScopeEffect[] => [
        ...(change.evict.length
          ? [{ kind: "evict" as const, scope, tags: change.evict, origin }]
          : []),
        ...(resync && scope !== undefined ? [{ kind: "resync-all" as const, scope }] : []),
        ...(origin.kind === "remote" && !resync && event.hasHydratedQueries && scope !== undefined
          ? [{ kind: "resync-hydrated" as const, scope }]
          : []),
        ...(change.tags.length
          ? [
              {
                kind: "invalidate-tags" as const,
                scope,
                tags: change.tags,
                origin,
              },
            ]
          : []),
      ];

      const rev = scope !== undefined ? parseRevision(change.rev) : undefined;
      if (!rev) {
        return {
          nextMachine: {
            phase,
            connections: syncConnections(phase?.epochGen ?? epochGen),
          },
          nextEpochGen: epochGen,
          effects: emit(false),
          decision: undefined,
        };
      }

      const from = parseRevision(change.from);
      const entry: ChangeRingEntry = {
        epoch: rev.epoch,
        seq: rev.seq,
        fromSeq: from?.epoch === rev.epoch ? from.seq : undefined,
        tags: change.tags,
        evict: change.evict,
      };
      const entryMin = entry.fromSeq ?? Math.max(0, rev.seq - 1);
      // A local receipt is ordered by its dispatch generation, like a query response: one from an
      // epoch the scope left after dispatch must not move the scope back.
      const local = origin.kind === "local";
      const originGen = local ? origin.epochGen : conn?.syncedEpochGen;
      const adm = admitEpoch(phase, epochGen, rev.epoch, originGen, !local);
      switch (adm.kind) {
        case "reject":
          return {
            nextMachine: machine,
            nextEpochGen: epochGen,
            effects: local ? emit(false) : [{ kind: "duplicate" }],
            decision: undefined,
          };
        case "advance":
          return {
            nextMachine: {
              phase: attachScope(adm.proof, rev.seq, {
                ring: [entry],
                minCoveredSeq: entryMin,
              }),
              connections: syncConnections(adm.proof.epochGen),
            },
            nextEpochGen: adm.proof.epochGen,
            effects: emit(phase !== undefined),
            decision: undefined,
          };
        case "same": {
          const nextConnections = syncConnections(adm.proof.epochGen);
          if (adm.phase.kind === "attached") {
            if (rev.seq <= adm.phase.appliedSeq) {
              const { found, next } = exciseFromGapRanges(adm.phase.gapRanges, rev.seq);
              if (!found) {
                return {
                  nextMachine: { phase: adm.phase, connections: nextConnections },
                  nextEpochGen: epochGen,
                  effects: [{ kind: "duplicate" }],
                  decision: undefined,
                };
              }
              return {
                nextMachine: {
                  phase: { ...adm.phase, gapRanges: next },
                  connections: nextConnections,
                },
                nextEpochGen: epochGen,
                effects: change.evict.length
                  ? [{ kind: "evict", scope, tags: change.evict, origin }]
                  : [{ kind: "duplicate" }],
                decision: undefined,
              };
            }
            if (entry.fromSeq !== undefined && entry.fromSeq > adm.phase.appliedSeq) {
              return {
                nextMachine: {
                  phase: attachScope(adm.proof, rev.seq, {
                    observedMaxSeq: adm.phase.observedMaxSeq,
                    ring: [entry],
                    minCoveredSeq: entry.fromSeq,
                    gapRanges: addGapRange(adm.phase.gapRanges, {
                      from: adm.phase.appliedSeq,
                      to: entry.fromSeq,
                    }),
                  }),
                  connections: nextConnections,
                },
                nextEpochGen: epochGen,
                effects: emit(true),
                decision: undefined,
              };
            }
            const { ring, minCoveredSeq } = appendRing(
              adm.phase.ring,
              adm.phase.minCoveredSeq,
              entry,
            );
            return {
              nextMachine: {
                phase: {
                  ...adm.phase,
                  appliedSeq: rev.seq,
                  observedMaxSeq: Math.max(adm.phase.observedMaxSeq, rev.seq),
                  ring,
                  minCoveredSeq,
                },
                connections: nextConnections,
              },
              nextEpochGen: epochGen,
              effects: emit(false),
              decision: undefined,
            };
          }

          // "unattached" -> "attached"
          const oldestBaseline = event.cachedMinSeq ?? adm.phase.observedMinSeq;
          const gapRanges =
            entry.fromSeq !== undefined && entry.fromSeq > oldestBaseline
              ? [{ from: oldestBaseline, to: entry.fromSeq }]
              : [];
          const needsResync =
            gapRanges.length > 0 ||
            (entry.fromSeq !== undefined && entry.fromSeq > adm.phase.observedMaxSeq);
          return {
            nextMachine: {
              phase: attachScope(adm.proof, rev.seq, {
                observedMaxSeq: adm.phase.observedMaxSeq,
                ring: [entry],
                minCoveredSeq: entryMin,
                gapRanges,
              }),
              connections: nextConnections,
            },
            nextEpochGen: epochGen,
            effects: emit(needsResync),
            decision: undefined,
          };
        }
        default:
          return assertNever(adm);
      }
    }

    default:
      return assertNever(event);
  }
}

/**
 * Compute the `Last-Event-ID` resume cursor for attaching/reconnecting a change feed.
 * Never skips past an unfilled `gapRanges` interval.
 */
export function computeReconnectAfter(
  phase: ScopePhase | undefined,
  cachedMinSeq?: number,
): string | undefined {
  if (!phase) return undefined;
  if (phase.kind === "attached") {
    const firstGap = phase.gapRanges[0];
    const seq = firstGap ? Math.min(phase.appliedSeq, firstGap.from) : phase.appliedSeq;
    return `${phase.epoch}:${seq}`;
  }
  return `${phase.epoch}:${cachedMinSeq ?? phase.observedMinSeq}`;
}

// ============================================================================
// Algebraic QueryEntry Lifecycle (Illegal States Unrepresentable)
// ============================================================================

export interface StagedPage {
  readonly paramHash: string;
  readonly fresh: QueryFreshness | undefined;
  readonly effectiveTags: readonly string[];
}

export interface StagedFetch {
  readonly signal: AbortSignal | undefined;
  readonly promise: Promise<unknown> | undefined;
  readonly infinite: boolean;
  readonly single?: {
    readonly fresh: QueryFreshness;
    readonly effectiveTags: readonly string[];
  };
  readonly pages?: StagedPage[];
}

export interface FreshCommitted {
  readonly kind: "fresh";
  readonly scope?: string | undefined;
  readonly rev?: string | undefined;
  readonly tags: readonly string[];
  readonly etag?: string | undefined;
  readonly pageFreshByParam?: ReadonlyMap<string, QueryFreshness> | undefined;
  readonly maxAgeMs?: number | undefined;
  readonly lastKnownData: unknown;
}

export type CommittedMeta =
  | { readonly kind: "hydrated" }
  | {
      readonly kind: "evicted";
      readonly scope?: string | undefined;
      readonly tags: readonly string[];
    }
  | { readonly kind: "optimistic"; readonly base: FreshCommitted }
  | FreshCommitted;

export interface QueryEntry {
  committed: CommittedMeta;
  staged?: StagedFetch | undefined;
}

export function baseFresh(committed: CommittedMeta): FreshCommitted | undefined {
  return committed.kind === "fresh"
    ? committed
    : committed.kind === "optimistic"
      ? committed.base
      : undefined;
}

/** Conditional ETag — structurally `undefined` for `"hydrated"`, `"evicted"`, and `"optimistic"`. */
export function conditionalEtagFor(
  committed: CommittedMeta,
  pageParamHash?: string,
): string | undefined {
  if (committed.kind !== "fresh") return undefined;
  return pageParamHash !== undefined
    ? committed.pageFreshByParam?.get(pageParamHash)?.etag
    : committed.etag;
}

export function committedScope(committed: CommittedMeta): string | undefined {
  return committed.kind === "evicted" ? committed.scope : baseFresh(committed)?.scope;
}

export function committedRev(committed: CommittedMeta): string | undefined {
  return baseFresh(committed)?.rev;
}

export function committedTags(committed: CommittedMeta): readonly string[] {
  return committed.kind === "evicted" ? committed.tags : (baseFresh(committed)?.tags ?? []);
}

export function transitionManualWrite(committed: CommittedMeta, nextData: unknown): CommittedMeta {
  switch (committed.kind) {
    case "hydrated":
    case "evicted":
      return committed;
    case "fresh":
      return { kind: "optimistic", base: committed };
    case "optimistic":
      return isSameCacheValue(nextData, committed.base.lastKnownData) ? committed.base : committed;
    default:
      return assertNever(committed);
  }
}

export function transitionEvictCommitted(entry: QueryEntry | undefined): CommittedMeta {
  const scope =
    (entry ? committedScope(entry.committed) : undefined) ??
    entry?.staged?.single?.fresh.scope ??
    entry?.staged?.pages?.[0]?.fresh?.scope;
  return {
    kind: "evicted",
    scope,
    tags: entry ? committedTags(entry.committed) : [],
  };
}

export function matchesContextForScope(
  queryContext: Ids | undefined,
  origin: ChangeOrigin,
  scope: string | undefined,
): boolean {
  if (!queryContext || origin.kind === "remote" || origin.ids === undefined) return true;
  const { ids } = origin;
  return scope !== undefined
    ? Object.entries(queryContext).every(([k, id]) => !Object.hasOwn(ids, k) || ids[k] === id)
    : Object.entries(queryContext).every(([k, id]) => Object.hasOwn(ids, k) && ids[k] === id);
}

export interface ResolvedQueryDeps {
  readonly committed: CommittedMeta;
  readonly stagedScope?: string | undefined;
  readonly tags: readonly string[];
  readonly hasStaged: boolean;
  readonly staticTagCount: number;
  readonly queryContext?: Ids | undefined;
}

export function matchesFreshnessTarget(
  params: ResolvedQueryDeps & {
    readonly origin: ChangeOrigin;
    readonly changeScope: string | undefined;
    readonly targetTags: readonly string[];
    readonly mode: "evict" | "invalidate";
  },
): boolean {
  const {
    committed,
    stagedScope,
    tags,
    hasStaged,
    staticTagCount,
    queryContext,
    origin,
    changeScope,
    targetTags,
    mode,
  } = params;
  if (!targetTags.length) return false;
  const qScope = committedScope(committed) ?? stagedScope;
  if (changeScope !== undefined && qScope !== undefined && qScope !== changeScope) {
    return false;
  }
  if (!matchesContextForScope(queryContext, origin, changeScope)) return false;
  if (tags.length === 0) {
    return (
      mode === "invalidate" || (committed.kind === "hydrated" && staticTagCount === 0 && !hasStaged)
    );
  }
  return tagsHit(tags, targetTags);
}

/**
 * Pure, exhaustive single-pass classifier for a query against a batch of `ScopeEffect`s.
 * Eviction strictly dominates resync, which strictly dominates tag invalidation.
 */
export function classifyQueryEffects(
  deps: ResolvedQueryDeps,
  effects: readonly ScopeEffect[],
): "evict" | "resync" | "invalidate" | "none" {
  let action: "evict" | "resync" | "invalidate" | "none" = "none";
  const qScope = committedScope(deps.committed) ?? deps.stagedScope;
  for (const effect of effects) {
    switch (effect.kind) {
      case "duplicate":
        break;
      case "evict":
        if (
          matchesFreshnessTarget({
            ...deps,
            origin: effect.origin,
            changeScope: effect.scope,
            targetTags: effect.tags,
            mode: "evict",
          })
        ) {
          return "evict";
        }
        break;
      case "resync-all":
      case "resync-below": {
        if (qScope !== undefined && qScope !== effect.scope) break;
        if (effect.kind === "resync-all" && effect.clearBelow) {
          const rev = deps.committed.kind === "fresh" && parseRevision(deps.committed.rev);
          if (!rev || rev.epoch !== effect.clearBelow.epoch || rev.seq < effect.clearBelow.seq) {
            return "evict";
          }
        }
        if (effect.kind === "resync-below") {
          const parsed = parseRevision(committedRev(deps.committed));
          if (parsed && parsed.epoch === effect.epoch && parsed.seq >= effect.seq) {
            break;
          }
        }
        action = "resync";
        break;
      }
      case "resync-hydrated":
        if (
          action === "none" &&
          deps.committed.kind === "hydrated" &&
          (qScope === undefined || qScope === effect.scope)
        ) {
          action = "resync";
        }
        break;
      case "invalidate-tags":
        if (
          action === "none" &&
          matchesFreshnessTarget({
            ...deps,
            origin: effect.origin,
            changeScope: effect.scope,
            targetTags: effect.tags,
            mode: "invalidate",
          })
        ) {
          action = "invalidate";
        }
        break;
      default:
        assertNever(effect);
    }
  }
  return action;
}
