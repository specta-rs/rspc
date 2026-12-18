import {
  type ClientRuntime,
  type Procedures,
  type SingleFlightOptions,
  singleFlightEnabled,
} from "@rspc/client";
import { hashKey, type QueryClient } from "@tanstack/query-core";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  DEFAULT_BASE_KEY,
  ENGINE_BRAND,
  type ExecuteMutationParams,
  type FreshnessEngine,
  UTILS_BASE_KEY,
  UTILS_RUNTIME,
} from "./engine";
import {
  acquireSharedChangeFeed,
  executeFreshQuery,
  executeMutation,
  markQuery,
} from "./invalidation";
import type { TanstackQueryUtils } from "./types";

export type {
  AttachChangeFeedOptions,
  ChangeFeedHandle,
  ChangeFeedSnapshot,
  ChangeFeedState,
  ChangeFeedStatus,
  FreshnessEngine,
} from "./engine";

export interface FreshnessOptions {
  /**
   * Opt into automatic 1-RTT single-flight refreshes for eligible queries and mutations.
   * Pass `true` for server defaults or a `{ maxReads, maxCandidates, timeoutMs, maxInfinitePages }` budget.
   */
  singleFlight?: boolean | SingleFlightOptions | undefined;
}

/**
 * Create the causal freshness & single-flight cache engine for `createTanstackQueryUtils()`.
 *
 * ```ts
 * import { createTanstackQueryUtils } from "@rspc/tanstack-query";
 * import { freshness } from "@rspc/tanstack-query/freshness";
 *
 * const engine = freshness({ singleFlight: { maxReads: 8 } });
 * const api = createTanstackQueryUtils(client, { freshness: engine });
 * ```
 */
export function freshness(options?: FreshnessOptions): FreshnessEngine {
  const sf = options?.singleFlight;
  if (typeof sf === "object" && sf !== null) {
    singleFlightEnabled(sf);
  }
  const key = hashKey(["freshness", sf ?? false]);
  return Object.freeze({
    [ENGINE_BRAND]: true as const,
    key,
    singleFlight: sf,
    executeQuery: executeFreshQuery,
    markQuery,
    executeMutation: ({
      runtime,
      client,
      baseKey,
      mode,
      path,
      input,
      call,
    }: ExecuteMutationParams) => executeMutation(runtime, client, baseKey, mode, path, input, call),
    acquireChangeFeed: acquireSharedChangeFeed,
  });
}

/**
 * Attach a scoped live SSE freshness change feed (`GET {url}/_changes`) to a TanStack
 * `QueryClient`, sharing one ref-counted connection per `(queryClient, client root, baseKey, context IDs)`
 * and automatically forwarding bound `withContext` credentials.
 *
 * Returns a `ChangeFeedHandle` (`unsubscribe()`, `getSnapshot()`, `subscribe()`, `reconnect()`).
 */
export function attachChangeFeed<P extends Procedures, B = unknown>(
  queryClient: QueryClient,
  utils: TanstackQueryUtils<P, B>,
  options?: AttachChangeFeedOptions,
): ChangeFeedHandle {
  const raw = utils as unknown as {
    [UTILS_RUNTIME]?: ClientRuntime;
    [UTILS_BASE_KEY]?: readonly unknown[];
  };
  const runtime = raw[UTILS_RUNTIME];
  if (!runtime) {
    throw new TypeError(
      "attachChangeFeed expects a utils proxy created by createTanstackQueryUtils()",
    );
  }
  const baseKey = raw[UTILS_BASE_KEY] ?? DEFAULT_BASE_KEY;
  return acquireSharedChangeFeed(queryClient, runtime, baseKey, options);
}
