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
  validateRefresh,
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
        p.refresh,
        p.overrides,
        p.mutationId,
      ),
    validateRefresh,
    acquireChangeFeed: acquireSharedChangeFeed,
  });
}

/** Attach a scoped live SSE freshness change feed (`GET {url}/_changes`) to a TanStack `QueryClient`. */
export function attachChangeFeed<P extends Procedures, B = unknown>(
  queryClient: QueryClient,
  utils: TanstackQueryUtils<P, B>,
  options?: AttachChangeFeedOptions,
): ChangeFeedHandle {
  const raw = utils as unknown as {
    [UTILS_RUNTIME]?: ClientRuntime;
    [UTILS_BASE_KEY]?: readonly unknown[];
  };
  if (!raw[UTILS_RUNTIME]) {
    throw new TypeError(
      "attachChangeFeed expects a utils proxy created by createTanstackQueryUtils()",
    );
  }
  return acquireSharedChangeFeed(
    queryClient,
    raw[UTILS_RUNTIME],
    raw[UTILS_BASE_KEY] ?? DEFAULT_BASE_KEY,
    options,
  );
}
