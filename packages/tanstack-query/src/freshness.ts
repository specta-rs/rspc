import { type SingleFlightOptions, singleFlightEnabled } from "@rspc/client";
import { hashKey, type QueryClient } from "@tanstack/query-core";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedProcedureUtils,
  ENGINE_BRAND,
  type ExecuteMutationParams,
  type FreshnessEngine,
  readFeedUtils,
} from "./engine";
import {
  acquireSharedChangeFeed,
  executeFreshQuery,
  executeMutation,
  markQuery,
  validateRefresh,
} from "./invalidation";
import { UTILS_CLIENT } from "./subscription";

export type {
  AttachChangeFeedOptions,
  ChangeFeedHandle,
  ChangeFeedProcedureUtils,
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

/** Create the causal freshness & single-flight cache engine for `createTanstackQueryUtils()`. */
export function freshness(options?: FreshnessOptions): FreshnessEngine {
  const sf = options?.singleFlight;
  if (typeof sf === "object" && sf !== null) singleFlightEnabled(sf);
  return Object.freeze({
    [ENGINE_BRAND]: true as const,
    key: hashKey(["freshness", sf ?? false]),
    singleFlight: sf,
    executeQuery: executeFreshQuery,
    markQuery,
    executeMutation: (p: ExecuteMutationParams) =>
      executeMutation(
        p.runtime,
        p.client,
        p.baseKey,
        p.mode,
        p.path,
        p.input,
        p.call,
        p.onAttempt,
        p.refresh,
        p.overrides,
        p.mutationId,
      ),
    validateRefresh,
    acquireChangeFeed: acquireSharedChangeFeed,
  });
}

/**
 * Attach a scoped live freshness change feed (an in-router `rspc::freshness::change_feed()`
 * subscription procedure such as `utils.changes`) to a TanStack `QueryClient`.
 */
export function attachChangeFeed(
  queryClient: QueryClient,
  procedure: ChangeFeedProcedureUtils,
  options?: AttachChangeFeedOptions,
): ChangeFeedHandle {
  const { runtime, baseKey, path } = readFeedUtils(procedure, "attachChangeFeed", UTILS_CLIENT);
  return acquireSharedChangeFeed(queryClient, runtime, baseKey, path, options);
}
