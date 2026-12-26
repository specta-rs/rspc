import {
  type ChangeEvent,
  type ClientRuntime,
  type SingleFlightOptions,
  singleFlightEnabled,
} from "@rspc/client";
import { hashKey, type Query, type QueryClient } from "@tanstack/query-core";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedProcedureUtils,
  ENGINE_BRAND,
  type FreshnessEngine,
  readFeedUtils,
  UTILS_BASE_KEY,
  UTILS_ENGINE,
  UTILS_RUNTIME,
} from "./engine";
import {
  acquireSharedChangeFeed,
  executeFreshQuery,
  applyChangeFeedEvent,
  executeMutation,
  getFreshnessStore,
  markQuery,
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
    executeMutation,
    revisionOf(client: QueryClient, runtime: ClientRuntime) {
      const store = getFreshnessStore(client, runtime);
      return (query: Query) => {
        const committed = store.getCommitted(query);
        // Data that the application replaced has no revision, only the data below it has.
        return committed.kind === "fresh" ? committed : undefined;
      };
    },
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

/**
 * Apply the `change` receipt of a write that TanStack Query did not run: an imperative
 * `client.x.execute(...)` or `upload.execute(...)`, or a message from a worker.
 *
 * ```ts
 * const { change } = await upload.execute(meta, file);
 * if (change) await reconcileChange(queryClient, api, change);
 * ```
 *
 * Resolves once the queries it makes stale have been refetched or evicted. `mutationOptions` and
 * `uploadMutationOptions` do this on their own. A receipt that a live change feed also delivers is
 * applied once.
 */
export async function reconcileChange(
  queryClient: QueryClient,
  utils: object,
  change: ChangeEvent,
): Promise<void> {
  const raw = utils as Record<symbol, unknown>;
  const runtime = raw[UTILS_RUNTIME] as ClientRuntime | undefined;
  if (!runtime || !raw[UTILS_ENGINE]) {
    throw new TypeError(
      "reconcileChange expects utils from createTanstackQueryUtils() with `freshness: freshness()`",
    );
  }
  const baseKey = raw[UTILS_BASE_KEY] as readonly unknown[];
  await applyChangeFeedEvent(queryClient, runtime, baseKey, { type: "change", event: change });
}
