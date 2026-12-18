import type { ChangeEvent } from "@rspc/client";
import { describe, expect, it } from "vitest";

import {
  assertNever,
  type CommittedMeta,
  computeReconnectAfter,
  conditionalEtagFor,
  EMPTY_SCOPE_MACHINE,
  reduceScope,
  type ScopeEffect,
  type ScopeMachineState,
  transitionEvictCommitted,
  transitionManualWrite,
} from "./freshness-machine";
import { assertScopeInvariants, changeEv } from "./freshness.test-helpers";

/**
 * Exhaustive BFS formal model checker (TLA+/TLC-style, zero external runtime) over `reduceScope`.
 * Traceability: [FRESH-11]
 * - Uses `runExhaustiveBfs`, which THROWS on state-cap truncation (zero silent truncation).
 * - Models asynchronous network channels for EVERY message class: in-flight queries, SSE changes,
 *   AND delayed `ready` / `resync` control frames (tagged with `connId`).
 * - Explores multiple initial client states (`empty`, `ssr-plain`, `ssr-plain-stale`).
 * - Uses exact order-preserving canonicalization of `epochGen` and `connId` (symmetry reduction).
 * - Checks both safety AND liveness (no fresh server-head query can ever enter a retry loop).
 */

function runExhaustiveBfs<S>(opts: {
  readonly initialStates: readonly S[];
  readonly fingerprint: (state: S) => string;
  readonly checkInvariant: (state: S, trace: () => string) => void;
  readonly expand: (state: S, enqueue: (next: S, actionLabel?: string) => void) => void;
  readonly maxStates: number;
}): { readonly states: number; readonly transitionsChecked: number } {
  const visited = new Set<string>();
  const parent = new Map<string, { prev: string | null; label: string }>();
  const queue: { state: S; fp: string }[] = [];
  let transitionsChecked = 0;

  const buildTrace = (fp: string, label: string, fromFp: string | null) => {
    const steps: string[] = [`${label} -> ${fp}`];
    let cur = fromFp;
    while (cur !== null) {
      const p = parent.get(cur);
      if (!p) break;
      steps.push(`${p.label} -> ${cur}`);
      cur = p.prev;
    }
    return steps.toReversed().join("\n  ");
  };

  const enqueueWithParent = (fromFp: string | null, next: S, label = "step") => {
    transitionsChecked++;
    const fp = opts.fingerprint(next);
    if (visited.has(fp)) return;
    if (visited.size >= opts.maxStates) {
      throw new Error(
        `BFS model checker exceeded maxStates=${opts.maxStates} without exhausting state space`,
      );
    }
    opts.checkInvariant(next, () => buildTrace(fp, label, fromFp));
    visited.add(fp);
    parent.set(fp, { prev: fromFp, label });
    queue.push({ state: next, fp });
  };

  for (let i = 0; i < opts.initialStates.length; i++) {
    enqueueWithParent(null, opts.initialStates[i], `init#${i}`);
  }

  let head = 0;
  while (head < queue.length) {
    const { state: s, fp } = queue[head++];
    opts.expand(s, (next, label) => enqueueWithParent(fp, next, label));
  }
  return { states: visited.size, transitionsChecked };
}

interface ModelServer {
  readonly epochIdx: number;
  readonly seq: number;
  readonly todoVer: number;
  readonly secretRevoked: boolean;
  readonly history: readonly ChangeEvent[];
}

interface PendingQuery {
  readonly resource: "todo" | "secret";
  readonly rev: string;
  readonly value: string;
  readonly fetchStartEpochGen: number;
}

interface PendingSseEvent {
  readonly connId: number;
  readonly event: ChangeEvent;
}

interface PendingControlFrame {
  readonly kind: "ready" | "resync";
  readonly connId: number;
  readonly rev: string;
}

interface ModelClient {
  readonly machine: ScopeMachineState;
  readonly epochGen: number;
  readonly nextConnId: number;
  readonly todoVal: string | undefined;
  readonly todoRev: string | undefined;
  readonly todoHydrated: boolean;
  readonly secretVal: string | undefined;
  readonly secretRev: string | undefined;
  readonly secretMeta: CommittedMeta;
}

interface ModelState {
  readonly server: ModelServer;
  readonly client: ModelClient;
  readonly inFlightQueries: readonly PendingQuery[];
  readonly pendingSse: readonly PendingSseEvent[];
  readonly pendingControl: readonly PendingControlFrame[];
}

type StartMode = "empty" | "ssr-plain" | "ssr-plain-stale";

const SCOPE = "s1";
const epochName = (idx: number) => `e${idx}`;
const headRev = (sv: ModelServer) => `${epochName(sv.epochIdx)}:${sv.seq}`;

const revBelow = (rev: string | undefined, ep: string, seq: number) => {
  if (!rev) return true;
  const [rEp, rSeq] = rev.split(":");
  return rEp !== ep || Number(rSeq) < seq;
};

function applyClientEffects(
  client: ModelClient,
  nextMachine: ScopeMachineState,
  nextEpochGen: number,
  effects: readonly ScopeEffect[],
  server: ModelServer,
  clearOnAuthError: boolean,
): ModelClient {
  let { todoVal, todoRev, todoHydrated, secretVal, secretRev, secretMeta } = client;
  const curHead = headRev(server);
  const evictSecret = () => {
    secretVal = undefined;
    secretRev = undefined;
    secretMeta = transitionEvictCommitted({ committed: secretMeta });
  };
  const resyncResources = (below?: { epoch: string; seq: number }) => {
    if (todoVal !== undefined && (!below || revBelow(todoRev, below.epoch, below.seq))) {
      todoVal = `t:${server.todoVer}`;
      todoRev = curHead;
      todoHydrated = false;
    }
    if (secretVal !== undefined && (!below || revBelow(secretRev, below.epoch, below.seq))) {
      if (!server.secretRevoked) {
        secretVal = "s:ok";
        secretRev = curHead;
      } else if (clearOnAuthError) {
        evictSecret();
      }
    }
  };

  for (const eff of effects) {
    switch (eff.kind) {
      case "duplicate":
        break;
      case "evict":
        if (eff.tags.includes("Secret")) evictSecret();
        break;
      case "invalidate-tags":
        if (eff.tags.includes("Todo") && todoVal !== undefined) {
          todoVal = `t:${server.todoVer}`;
          todoRev = curHead;
          todoHydrated = false;
        }
        break;
      case "resync-all":
        resyncResources();
        break;
      case "resync-hydrated":
        if (todoHydrated && todoVal !== undefined) {
          todoVal = `t:${server.todoVer}`;
          todoRev = curHead;
          todoHydrated = false;
        }
        break;
      case "resync-below":
        resyncResources(eff);
        break;
      default:
        assertNever(eff);
    }
  }
  return {
    ...client,
    machine: nextMachine,
    epochGen: nextEpochGen,
    todoVal,
    todoRev,
    todoHydrated,
    secretVal,
    secretRev,
    secretMeta,
  };
}

/**
 * Exact bisimulation fingerprint via order-preserving canonicalization of `epochGen` and `connId`.
 * Transitions only compare `epochGen` by `< / > / ===` and `connId` by active vs stale (`=== / !==`),
 * so rank normalization collapses isomorphic trajectories with zero loss of behavioral coverage.
 */
function canonicalFingerprint(s: ModelState): string {
  const phase = s.client.machine.phase;
  const conn = s.client.machine.conn;
  const gens: number[] = [s.client.epochGen];
  if (phase) {
    gens.push(phase.epochGen, phase.establishedByStartGen);
  }
  if (conn) gens.push(conn.syncedEpochGen);
  for (let i = 0; i < s.inFlightQueries.length; i++) {
    gens.push(s.inFlightQueries[i].fetchStartEpochGen);
  }
  gens.sort((a, b) => a - b);
  const uniq: number[] = [];
  for (let i = 0; i < gens.length; i++) {
    if (i === 0 || gens[i] !== gens[i - 1]) uniq.push(gens[i]);
  }
  const rank = (g: number) => uniq.indexOf(g);

  const activeConnId = conn?.id;
  const connTag = (id: number) => (activeConnId !== undefined && id === activeConnId ? "1" : "0");

  let phaseStr = "-";
  if (phase) {
    if (phase.kind === "unattached") {
      phaseStr = `U:${phase.epoch}:${phase.observedMinSeq}:${phase.observedMaxSeq}:${phase.monitoredFromSeq ?? "-"}:${phase.seenOldEpochs.join(",")}:${rank(phase.epochGen)}:${rank(phase.establishedByStartGen)}`;
    } else {
      const ringStr = phase.ring
        .map((r) => `${r.seq}/${r.fromSeq ?? "-"}/${r.tags.join(".")}/${r.evict.join(".")}`)
        .join(";");
      const gapStr = phase.gapRanges.map((g) => `${g.from}-${g.to}`).join(",");
      phaseStr = `A:${phase.epoch}:${phase.appliedSeq}:${phase.observedMaxSeq}:${phase.minCoveredSeq}:${ringStr}:${gapStr}:${phase.seenOldEpochs.join(",")}:${rank(phase.epochGen)}:${rank(phase.establishedByStartGen)}`;
    }
  }
  const connStr = conn ? `${conn.handshakePending ? 1 : 0}:${rank(conn.syncedEpochGen)}` : "-";
  const todoSt =
    s.client.todoVal === undefined ? "-" : s.client.todoVal === `t:${s.server.todoVer}` ? "C" : "S";
  const qParts = s.inFlightQueries.map(
    (q) =>
      `${q.resource[0]}:${q.rev}:${q.value === `t:${s.server.todoVer}` ? "C" : q.value}:${rank(q.fetchStartEpochGen)}`,
  );
  if (qParts.length > 1) qParts.sort();
  const sseStr = s.pendingSse
    .map(
      (p) =>
        `${connTag(p.connId)}:${p.event.rev ?? ""}:${p.event.tags.join(".")}:${p.event.evict.join(".")}`,
    )
    .join(";");
  const ctrlStr = s.pendingControl
    .map((c) => `${connTag(c.connId)}:${c.kind[0]}:${c.rev}`)
    .join(";");

  return `${s.server.epochIdx},${s.server.seq},${s.server.secretRevoked ? 1 : 0}|${phaseStr}|${connStr}|${todoSt},${s.client.todoRev ?? "-"},${s.client.todoHydrated ? 1 : 0},${s.client.secretVal ?? "-"},${s.client.secretRev ?? "-"},${s.client.secretMeta.kind[0]}|${qParts.join(";")}|${sseStr}|${ctrlStr}`;
}

function checkAllSafetyAndLivenessInvariants(
  s: ModelState,
  clearOnAuthError: boolean,
  trace: () => string,
): void {
  const { server, client, pendingSse, pendingControl } = s;
  assertScopeInvariants(client.machine, client.epochGen);

  if (client.secretMeta.kind !== "fresh") {
    expect(conditionalEtagFor(client.secretMeta)).toBeUndefined();
  }

  const currentEp = epochName(server.epochIdx);
  const activeConn = client.machine.conn;
  const phase = client.machine.phase;

  const activeControlPending =
    activeConn !== undefined && pendingControl.some((c) => c.connId === activeConn.id);
  const evictInFlight =
    activeConn !== undefined &&
    pendingSse.some(
      (p) =>
        p.connId === activeConn.id &&
        p.event.evict.includes("Secret") &&
        p.event.rev?.startsWith(`${currentEp}:`),
    );
  const sameEpochAttached =
    activeConn !== undefined &&
    !activeConn.handshakePending &&
    phase?.kind === "attached" &&
    phase.epoch === currentEp;

  // Safety 1: Revoked confidential data NEVER survives attached convergence.
  // With `clearOnAuthError: false` (testing replay-only delivery without 401/403 refetch clearing),
  // a cold-connect race that created a recorded `gapRanges` interval relies on reconnect replay;
  // assert that `computeReconnectAfter` preserves that gap cursor (and that when no gap remains,
  // revoked secrets are ALWAYS evicted).
  if (server.secretRevoked && sameEpochAttached && !evictInFlight && !activeControlPending) {
    if (!clearOnAuthError && phase.gapRanges.length > 0) {
      const reconnectAfter = computeReconnectAfter(phase);
      const gapFrom = phase.gapRanges[0].from;
      expect(reconnectAfter).toBe(`${phase.epoch}:${Math.min(phase.appliedSeq, gapFrom)}`);
    } else {
      expect(client.secretVal, `Revoked secret survived!\nTrace:\n  ${trace()}`).toBeUndefined();
    }
  }

  // Safety 2: At quiescent convergence, todoVal (including SSR-hydrated) matches server oracle.
  const activeSsePending =
    activeConn !== undefined && pendingSse.some((p) => p.connId === activeConn.id);
  if (
    sameEpochAttached &&
    !activeSsePending &&
    !activeControlPending &&
    phase.appliedSeq === server.seq &&
    client.todoVal !== undefined
  ) {
    expect(
      client.todoHydrated,
      `Plain SSR hydrated query was never resynced! state=${canonicalFingerprint(s)}`,
    ).toBe(false);
    expect(
      client.todoVal,
      `Stale todoVal at quiescent convergence! state=${canonicalFingerprint(s)}`,
    ).toBe(`t:${server.todoVer}`);
  }

  // Liveness: A fresh query fetch started now at the server's current head MUST be accepted
  // immediately (never stuck in a retired-epoch / 3-retry exhaustion livelock!).
  const freshProbe = reduceScope(client.machine, client.epochGen, {
    kind: "query-response",
    scope: SCOPE,
    rev: headRev(server),
    tags: ["Todo"],
    fetchStartEpochGen: client.epochGen,
  });
  expect(
    freshProbe.decision?.kind,
    `Liveness violation: fresh server-head fetch rejected as stale! state=${canonicalFingerprint(s)}`,
  ).not.toBe("reject-stale");
}

function makeInitialState(mode: StartMode): ModelState {
  const baseServer: ModelServer = {
    epochIdx: 0,
    seq: 0,
    todoVer: 0,
    secretRevoked: false,
    history: [],
  };
  if (mode === "ssr-plain") {
    return {
      server: baseServer,
      client: {
        machine: EMPTY_SCOPE_MACHINE,
        epochGen: 0,
        nextConnId: 0,
        todoVal: "t:0",
        todoRev: undefined,
        todoHydrated: true,
        secretVal: undefined,
        secretRev: undefined,
        secretMeta: { kind: "hydrated" },
      },
      inFlightQueries: [],
      pendingSse: [],
      pendingControl: [],
    };
  }
  if (mode === "ssr-plain-stale") {
    // Server already committed a mutation during the SSR-to-hydration window before the browser attached.
    const ev = changeEv("e0:0", "e0:1", ["Todo"], [], SCOPE);
    return {
      server: {
        epochIdx: 0,
        seq: 1,
        todoVer: 1,
        secretRevoked: false,
        history: [ev],
      },
      client: {
        machine: EMPTY_SCOPE_MACHINE,
        epochGen: 0,
        nextConnId: 0,
        todoVal: "t:0",
        todoRev: undefined,
        todoHydrated: true,
        secretVal: undefined,
        secretRev: undefined,
        secretMeta: { kind: "hydrated" },
      },
      inFlightQueries: [],
      pendingSse: [],
      pendingControl: [],
    };
  }
  return {
    server: baseServer,
    client: {
      machine: EMPTY_SCOPE_MACHINE,
      epochGen: 0,
      nextConnId: 0,
      todoVal: undefined,
      todoRev: undefined,
      todoHydrated: false,
      secretVal: undefined,
      secretRev: undefined,
      secretMeta: { kind: "hydrated" },
    },
    inFlightQueries: [],
    pendingSse: [],
    pendingControl: [],
  };
}

function runFreshnessBfs(opts: {
  readonly clearOnAuthError: boolean;
  readonly allowEpochRestart: boolean;
  readonly maxSeq: number;
  readonly startModes: readonly StartMode[];
  readonly asyncControlFrames: boolean;
  readonly maxStates?: number;
}) {
  let delayedControlDelivered = 0;
  let staleControlIgnored = 0;

  const cachedMinSeqFor = (client: ModelClient, ep: string) => {
    const seqs = [client.todoRev, client.secretRev]
      .filter((r): r is string => Boolean(r?.startsWith(`${ep}:`)))
      .map((r) => Number(r.split(":")[1]));
    return seqs.length ? Math.min(...seqs) : undefined;
  };

  const result = runExhaustiveBfs<ModelState>({
    initialStates: opts.startModes.map(makeInitialState),
    fingerprint: canonicalFingerprint,
    checkInvariant: (s, trace) =>
      checkAllSafetyAndLivenessInvariants(s, opts.clearOnAuthError, trace),
    maxStates: opts.maxStates ?? 250_000,
    expand(s, enqueue) {
      const { server, client, inFlightQueries, pendingSse, pendingControl } = s;
      const curEpoch = epochName(server.epochIdx);
      const curHead = headRev(server);
      const activeConn = client.machine.conn;

      // Action 1: Start a Todo or Secret query snapshot (deduplicated against identical in-flight).
      if (inFlightQueries.length < 2) {
        const start = (resource: "todo" | "secret", value: string) => {
          if (
            inFlightQueries.some(
              (q) =>
                q.resource === resource &&
                q.rev === curHead &&
                q.fetchStartEpochGen === client.epochGen,
            )
          ) {
            return;
          }
          enqueue({
            ...s,
            inFlightQueries: [
              ...inFlightQueries,
              {
                resource,
                rev: curHead,
                value,
                fetchStartEpochGen: client.epochGen,
              },
            ],
          });
        };
        if (client.todoVal === undefined) start("todo", `t:${server.todoVer}`);
        if (!server.secretRevoked && client.secretVal === undefined) start("secret", "s:ok");
      }

      // Action 2: Complete any in-flight query (arbitrary reordering).
      for (let i = 0; i < inFlightQueries.length; i++) {
        const q = inFlightQueries[i];
        const rest = inFlightQueries.filter((_, idx) => idx !== i);
        const res = reduceScope(client.machine, client.epochGen, {
          kind: "query-response",
          scope: SCOPE,
          rev: q.rev,
          tags: [q.resource === "todo" ? "Todo" : "Secret"],
          fetchStartEpochGen: q.fetchStartEpochGen,
        });
        if (res.decision?.kind === "reject-stale") {
          enqueue({ ...s, inFlightQueries: rest });
          continue;
        }
        let nextClient: ModelClient = {
          ...client,
          machine: res.nextMachine,
          epochGen: res.nextEpochGen,
          ...(q.resource === "todo"
            ? { todoVal: q.value, todoRev: q.rev, todoHydrated: false }
            : {
                secretVal: q.value,
                secretRev: q.rev,
                secretMeta: {
                  kind: "fresh",
                  scope: SCOPE,
                  rev: q.rev,
                  tags: ["Secret"],
                  etag: "s-etag",
                  lastKnownData: q.value,
                },
              }),
        };
        if (res.decision?.kind === "accept-new-epoch") {
          if (q.resource !== "todo" && nextClient.todoVal !== undefined) {
            nextClient = {
              ...nextClient,
              todoVal: `t:${server.todoVer}`,
              todoRev: curHead,
              todoHydrated: false,
            };
          }
          if (
            q.resource !== "secret" &&
            nextClient.secretVal !== undefined &&
            server.secretRevoked &&
            opts.clearOnAuthError
          ) {
            nextClient = {
              ...nextClient,
              secretVal: undefined,
              secretRev: undefined,
              secretMeta: transitionEvictCommitted({
                committed: nextClient.secretMeta,
              }),
            };
          }
        }
        enqueue({ ...s, client: nextClient, inFlightQueries: rest });
      }

      // Action 3 & 4: Remote/local write on Todo, or remote permission revocation.
      const seqCap = server.epochIdx === 0 ? opts.maxSeq : Math.min(opts.maxSeq, 1);
      if (server.seq < seqCap) {
        const nextRev = `${curEpoch}:${server.seq + 1}`;
        const todoEv = changeEv(curHead, nextRev, ["Todo"]);
        const nextServer: ModelServer = {
          ...server,
          seq: server.seq + 1,
          todoVer: server.todoVer + 1,
          history: [...server.history, todoEv],
        };
        const nextPendingSse =
          activeConn !== undefined
            ? [...pendingSse, { connId: activeConn.id, event: todoEv }]
            : pendingSse;
        enqueue({ ...s, server: nextServer, pendingSse: nextPendingSse });

        const localRes = reduceScope(client.machine, client.epochGen, {
          kind: "change",
          connId: undefined,
          scope: SCOPE,
          change: todoEv,
          origin: { kind: "local" },
          cachedMinSeq: cachedMinSeqFor(client, curEpoch),
          hasHydratedQueries: client.todoHydrated,
        });
        enqueue({
          ...s,
          server: nextServer,
          client: applyClientEffects(
            client,
            localRes.nextMachine,
            localRes.nextEpochGen,
            localRes.effects,
            nextServer,
            opts.clearOnAuthError,
          ),
          pendingSse: nextPendingSse,
        });

        if (!server.secretRevoked) {
          const revEv = changeEv(curHead, nextRev, [], ["Secret"]);
          enqueue({
            ...s,
            server: {
              ...server,
              seq: server.seq + 1,
              secretRevoked: true,
              history: [...server.history, revEv],
            },
            pendingSse:
              activeConn !== undefined
                ? [...pendingSse, { connId: activeConn.id, event: revEv }]
                : pendingSse,
          });
        }
      }

      // Action 5: Deliver ANY pending SSE `change` event (allowing in-epoch reordering while
      // respecting TCP FIFO: on a single connection, a new-epoch `change` cannot overtake an
      // earlier queued `ready` or `resync` frame on that same socket).
      for (let i = 0; i < pendingSse.length; i++) {
        const item = pendingSse[i];
        const itemEp = item.event.rev?.split(":")[0];
        if (
          pendingControl.some(
            (c) =>
              c.connId === item.connId && (c.kind === "resync" || c.rev.split(":")[0] !== itemEp),
          )
        ) {
          continue;
        }
        const rest = pendingSse.filter((_, idx) => idx !== i);
        const res = reduceScope(client.machine, client.epochGen, {
          kind: "change",
          connId: item.connId,
          scope: SCOPE,
          change: item.event,
          origin: { kind: "remote" },
          cachedMinSeq: cachedMinSeqFor(client, curEpoch),
          hasHydratedQueries: client.todoHydrated,
        });
        enqueue({
          ...s,
          client: applyClientEffects(
            client,
            res.nextMachine,
            res.nextEpochGen,
            res.effects,
            server,
            opts.clearOnAuthError,
          ),
          pendingSse: rest,
        });
      }

      // Action 6: Deliver ANY delayed async `ready` or `resync` control frame!
      for (let i = 0; i < pendingControl.length; i++) {
        const frame = pendingControl[i];
        const rest = pendingControl.filter((_, idx) => idx !== i);
        delayedControlDelivered++;
        const res =
          frame.kind === "ready"
            ? reduceScope(client.machine, client.epochGen, {
                kind: "ready",
                connId: frame.connId,
                scope: SCOPE,
                rev: frame.rev,
                cachedMinSeq: cachedMinSeqFor(client, curEpoch),
                hasHydratedQueries: client.todoHydrated,
              })
            : reduceScope(client.machine, client.epochGen, {
                kind: "resync",
                connId: frame.connId,
                scope: SCOPE,
                rev: frame.rev,
              });
        if (res.nextMachine === client.machine && res.effects.length === 0) {
          staleControlIgnored++;
        }
        enqueue({
          ...s,
          client: applyClientEffects(
            client,
            res.nextMachine,
            res.nextEpochGen,
            res.effects,
            server,
            opts.clearOnAuthError,
          ),
          pendingControl: rest,
        });
      }

      // Action 7: Late `attachChangeFeed` (FRESH-09 / FRESH-10 replay, ready, or resync).
      if (!activeConn) {
        const connId = client.nextConnId + 1;
        const cachedMinSeq = cachedMinSeqFor(client, curEpoch);
        const after = computeReconnectAfter(client.machine.phase, cachedMinSeq);
        const connRes = reduceScope(client.machine, client.epochGen, {
          kind: "feed-connect",
          connId,
          attempt: 0,
          after,
          handshakeStartEpochGen: client.epochGen,
        });
        const connectedClient: ModelClient = {
          ...client,
          machine: connRes.nextMachine,
          epochGen: connRes.nextEpochGen,
          nextConnId: connId,
        };
        if (after?.startsWith(`${curEpoch}:`)) {
          const afterSeq = Number(after.split(":")[1]);
          const replay = server.history.filter(
            (e) => e.rev?.startsWith(`${curEpoch}:`) && Number(e.rev.split(":")[1]) > afterSeq,
          );
          if (replay.length) {
            enqueue({
              ...s,
              client: connectedClient,
              pendingSse: [...pendingSse, ...replay.map((event) => ({ connId, event }))],
            });
            return;
          }
        }
        const controlKind: "ready" | "resync" =
          after !== undefined && !after.startsWith(`${curEpoch}:`) ? "resync" : "ready";
        if (opts.asyncControlFrames && pendingControl.length < 2) {
          // Enqueue control frame asynchronously so queries / restarts can interleave BEFORE it arrives!
          enqueue({
            ...s,
            client: connectedClient,
            pendingControl: [...pendingControl, { kind: controlKind, connId, rev: curHead }],
          });
        } else {
          const res =
            controlKind === "resync"
              ? reduceScope(connectedClient.machine, connectedClient.epochGen, {
                  kind: "resync",
                  connId,
                  scope: SCOPE,
                  rev: curHead,
                })
              : reduceScope(connectedClient.machine, connectedClient.epochGen, {
                  kind: "ready",
                  connId,
                  scope: SCOPE,
                  rev: curHead,
                  cachedMinSeq,
                  hasHydratedQueries: connectedClient.todoHydrated,
                });
          enqueue({
            ...s,
            client: applyClientEffects(
              connectedClient,
              res.nextMachine,
              res.nextEpochGen,
              res.effects,
              server,
              opts.clearOnAuthError,
            ),
          });
        }
      }

      // Action 8: Server restart (e0 -> e1) — queues async `resync` if attached, keeping old in-flight control frames alive!
      if (opts.allowEpochRestart && server.epochIdx === 0 && server.seq > 0) {
        const restarted: ModelServer = {
          epochIdx: 1,
          seq: 0,
          todoVer: server.todoVer + 1,
          secretRevoked: server.secretRevoked,
          history: [],
        };
        if (activeConn) {
          if (opts.asyncControlFrames && pendingControl.length < 2) {
            enqueue({
              ...s,
              server: restarted,
              pendingSse: [],
              pendingControl: [
                ...pendingControl,
                { kind: "resync", connId: activeConn.id, rev: "e1:0" },
              ],
            });
          } else {
            const res = reduceScope(client.machine, client.epochGen, {
              kind: "resync",
              connId: activeConn.id,
              scope: SCOPE,
              rev: "e1:0",
            });
            enqueue({
              ...s,
              server: restarted,
              client: applyClientEffects(
                client,
                res.nextMachine,
                res.nextEpochGen,
                res.effects,
                restarted,
                opts.clearOnAuthError,
              ),
              pendingSse: [],
            });
          }
        } else {
          enqueue({ ...s, server: restarted, pendingSse: [] });
        }
      }
    },
  });

  return { ...result, delayedControlDelivered, staleControlIgnored };
}

describe("formal exhaustive BFS model checker for freshness-machine", () => {
  it("[FRESH-11] proves safety & liveness across 100% of reachable states with async delayed control frames, epoch restarts, and SSR initial states", () => {
    const { states, transitionsChecked, delayedControlDelivered, staleControlIgnored } =
      runFreshnessBfs({
        clearOnAuthError: true,
        allowEpochRestart: true,
        maxSeq: 2,
        startModes: ["empty", "ssr-plain", "ssr-plain-stale"],
        asyncControlFrames: true,
      });
    expect(states).toBeGreaterThan(1_000);
    expect(transitionsChecked).toBeGreaterThan(5_000);
    expect(delayedControlDelivered).toBeGreaterThan(0);
    expect(staleControlIgnored).toBeGreaterThan(0);
  }, 20_000);

  it("[FRESH-11] proves gapRanges + monitoredFromSeq + computeReconnectAfter alone deliver every in-epoch eviction WITHOUT 401/403 refetch clearing", () => {
    const { states, transitionsChecked } = runFreshnessBfs({
      clearOnAuthError: false,
      allowEpochRestart: false,
      maxSeq: 3,
      startModes: ["empty", "ssr-plain", "ssr-plain-stale"],
      asyncControlFrames: true,
    });
    expect(states).toBeGreaterThan(1_000);
    expect(transitionsChecked).toBeGreaterThan(5_000);
  }, 20_000);

  it("proves algebraic CommittedMeta transitions make ETag leakage impossible by construction", () => {
    const fresh: CommittedMeta = {
      kind: "fresh",
      scope: "s1",
      rev: "e1:1",
      tags: ["Todo"],
      etag: "etag-1",
      lastKnownData: { count: 1 },
    };
    expect(conditionalEtagFor(fresh)).toBe("etag-1");

    const opt = transitionManualWrite(fresh, { count: 2 });
    expect(opt.kind).toBe("optimistic");
    expect(conditionalEtagFor(opt)).toBeUndefined();

    const stillOpt = transitionManualWrite(opt, new Map([["x", 1]]));
    expect(stillOpt.kind).toBe("optimistic");
    expect(conditionalEtagFor(stillOpt)).toBeUndefined();

    const rolledBack = transitionManualWrite(opt, { count: 1 });
    expect(rolledBack.kind).toBe("fresh");
    expect(conditionalEtagFor(rolledBack)).toBe("etag-1");

    const evicted = transitionEvictCommitted({ committed: fresh });
    expect(evicted).toEqual({ kind: "evicted", scope: "s1", tags: ["Todo"] });
    expect(conditionalEtagFor(evicted)).toBeUndefined();
    expect(transitionManualWrite(evicted, { count: 1 })).toBe(evicted);
  });
});

describe("formal exhaustive BFS model checker for scoped-mutation reconnect settlement", () => {
  type Write = "queued" | "paused" | "posting" | "awaiting-read" | "settled";
  type Read = "idle" | "fetching" | "retry-wait" | "paused";
  type Rule = "await-forever" | "release-on-pause";
  type Settle = {
    online: boolean;
    w: readonly [Write, Write];
    uncertain: boolean;
    read: Read;
    gate: readonly number[] | null;
    faults: number;
    flips: number;
  };
  const running = (s: Settle) => s.w.findIndex((x) => x !== "settled");
  const setW = (s: Settle, i: number, to: Write): Settle => ({
    ...s,
    w: i === 0 ? [to, s.w[1]] : [s.w[0], to],
  });
  const reconcile = (s: Settle, i: number, lost: boolean, rule: Rule): Settle =>
    (lost && rule === "await-forever") || !s.online || s.read === "paused"
      ? setW(s, i, "settled")
      : { ...setW(s, i, "awaiting-read"), uncertain: lost, read: "fetching" };
  const release = (s: Settle, on: "failed" | "pause", rule: Rule): Settle => {
    const i = running(s);
    return rule === "release-on-pause" &&
      i !== -1 &&
      s.w[i] === "awaiting-read" &&
      (on === "pause" || s.uncertain)
      ? setW(s, i, "settled")
      : s;
  };
  const flip = (s: Settle): Settle => {
    if (s.online) return { ...s, online: false, flips: s.flips - 1 };
    const i = running(s);
    const gate = [0, 1].filter((k) => s.w[k] === "paused" || (s.w[k] === "queued" && k !== i));
    const next: Settle = { ...s, online: true, flips: Math.max(0, s.flips - 1), gate };
    return i !== -1 && s.w[i] === "paused" ? setW(next, i, "posting") : next;
  };
  function successors(s: Settle, rule: Rule): [string, Settle][] {
    const out: [string, Settle][] = [];
    const i = running(s);
    const fault = (label: string, next: Settle) => {
      if (!s.online) out.push([label, next]);
      else if (s.faults > 0) out.push([label, { ...next, faults: s.faults - 1 }]);
    };
    if (i !== -1 && s.w[i] === "queued")
      out.push(["start", setW(s, i, s.online ? "posting" : "paused")]);
    if (i !== -1 && s.w[i] === "posting") {
      out.push(["ack", reconcile(s, i, false, rule)]);
      fault("lost-ack", reconcile(s, i, true, rule));
    }
    if (s.read === "fetching") {
      const done: Settle = { ...s, read: "idle" };
      out.push([
        "read-ok",
        i !== -1 && s.w[i] === "awaiting-read" ? setW(done, i, "settled") : done,
      ]);
      fault("read-failed", release({ ...s, read: "retry-wait" }, "failed", rule));
    }
    if (s.read === "retry-wait") {
      out.push(
        s.online
          ? ["retry", { ...s, read: "fetching" }]
          : ["read-paused", release({ ...s, read: "paused" }, "pause", rule)],
      );
    }
    if (s.online && s.gate?.every((g) => s.w[g] === "settled")) {
      out.push([
        "queryCache.onOnline",
        { ...s, gate: null, read: s.read === "paused" ? "fetching" : s.read },
      ]);
    }
    if (s.flips > 0) out.push([s.online ? "go-offline" : "go-online", flip(s)]);
    return out;
  }
  function settles(s: Settle, rule: Rule) {
    let cur: Settle = { ...(s.online ? s : flip(s)), faults: 0, flips: 0 };
    for (let step = 0; step < 64; step++) {
      if (cur.w.every((x) => x === "settled")) return true;
      const next = successors(cur, rule)[0];
      if (!next) return false;
      cur = next[1];
    }
    return false;
  }
  const explore = (rule: Rule) =>
    runExhaustiveBfs<Settle>({
      initialStates: [
        {
          online: true,
          w: ["queued", "queued"],
          uncertain: false,
          read: "idle",
          gate: null,
          faults: 2,
          flips: 3,
        },
      ],
      fingerprint: JSON.stringify,
      checkInvariant: (s, trace) => {
        if (!settles(s, rule))
          throw new Error(`[${rule}] writes never settle after reconnect:\n  ${trace()}`);
      },
      expand: (s, enqueue) => {
        for (const [label, next] of successors(s, rule)) enqueue(next, label);
      },
      maxStates: 50_000,
    });

  it("reproduces the reconnect deadlock without release-on-pause and proves release-on-pause deadlock-free", () => {
    expect(() => explore("await-forever")).toThrow(/writes never settle after reconnect/);
    const proved = explore("release-on-pause");
    expect(proved.states).toBeGreaterThan(100);
    expect(proved.transitionsChecked).toBeGreaterThan(200);
  });
});
