import {
  type ClientRuntime,
  type ContextTarget,
  type MutationAttempt,
  type MutationCallOptions,
  RspcTransportError,
  stampMutationError,
} from "@rspc/client";
import { hashKey, type MutationFunctionContext } from "@tanstack/query-core";

import {
  type ExecuteMutationParams,
  executePlainMutation,
  type FreshnessEngine,
  type OptimisticEngine,
} from "./engine";
import { buildMutationKey } from "./keys";
import { mutationMarker, mutationOwners, normalizeHeadersKey, sameOwner } from "./pending";

/** One kind of write: a mutation procedure or a file upload. */
export interface Write {
  readonly runtime: ClientRuntime;
  readonly baseKey: readonly unknown[];
  readonly engine: FreshnessEngine | undefined;
  /** Key segments after the base key. */
  readonly path: readonly string[];
  readonly target: ContextTarget;
  readonly headers?: Record<string, string> | [string, string][] | undefined;
  /** Additional operation-level destination identity (such as upload `baseUrl` and `credentials`). */
  readonly endpoint?: readonly unknown[] | undefined;
  readonly optimistic?: OptimisticEngine | undefined;
}

// TanStack passes one context object to every attempt of a mutation and to no other mutation. Once
// an attempt ended `write: "unknown"`, a retry that fails before it is sent must not claim that
// nothing was written.
const uncertain = new WeakSet<MutationFunctionContext>();

/** A mutation restored from storage lost its owner. Its key object still finds its own history. */
const triedBefore = (ctx: MutationFunctionContext) =>
  ctx.client
    .getMutationCache()
    .getAll()
    .some((m) => m.options.mutationKey === ctx.mutationKey && m.state.failureCount > 0);

export function writeKey({ runtime, baseKey, path, target, headers, endpoint }: Write) {
  // Projected to the declared keys so unrelated context changes do not reset
  // an in-flight `useMutation` observer (Decision 3A).
  const key = buildMutationKey(baseKey, path, runtime.context.select(target));
  mutationOwners.set(mutationMarker(key), {
    root: runtime.root,
    runtime,
    operation: hashKey(endpoint ? [baseKey, path, endpoint] : [baseKey, path]),
    keyHash: hashKey(key),
    headersKey: normalizeHeadersKey(headers),
  });
  return key;
}

/** The `mutationKey` and `mutationFn` of a write that reconciles the cache before it settles. */
export function writeOptions(
  write: Write,
  mode: ExecuteMutationParams["mode"],
  send: (
    runtime: ClientRuntime,
    input: unknown,
    offers?: MutationCallOptions,
  ) => Promise<MutationAttempt>,
) {
  const mutationKey = writeKey(write);
  const issued = mutationOwners.get(mutationMarker(mutationKey))!;
  const { engine, baseKey, target, optimistic } = write;
  const mutationFn = async (input?: unknown, ctx?: MutationFunctionContext) => {
    const owner = ctx?.mutationKey && mutationOwners.get(mutationMarker(ctx.mutationKey));
    if (ctx && !sameOwner(owner, issued)) {
      throw stampMutationError(
        new RspcTransportError(
          "Cannot resume a mutation without its original rspc client, operation and headers",
        ),
        uncertain.has(ctx) || (!owner && triedBefore(ctx)) ? "unknown" : "rejected",
      );
    }
    // Decision 4A: resume paused writes via the original issuing runtime/provider captured
    // on the live `MutationMarker` rather than the latest recreated view.
    const runtime = owner ? owner.runtime : write.runtime;
    let attempt: MutationAttempt;
    if (!ctx) {
      attempt = await send(runtime, input);
    } else {
      const { client } = ctx;
      const params: ExecuteMutationParams = {
        runtime,
        client,
        baseKey,
        mode,
        target,
        send: (offers) => send(runtime, input, offers),
        onAttempt: optimistic?.track(ctx, input),
        onRefreshed: optimistic && ((query) => optimistic.refreshed(client, query)),
      };
      attempt = await (engine ? engine.executeMutation(params) : executePlainMutation(params));
    }
    if (attempt.ok) return attempt.value.data;
    if (ctx && attempt.error.write === "unknown") uncertain.add(ctx);
    else if (ctx && uncertain.has(ctx)) throw stampMutationError(attempt.error, "unknown");
    throw attempt.error;
  };
  mutationOwners.set(mutationFn, issued);
  return { mutationKey, mutationFn };
}
