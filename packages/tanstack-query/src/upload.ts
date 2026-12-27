import {
  createUpload,
  type FileRoute,
  type FileView,
  type RequestCredentialsMode,
  type RspcMutationError,
  type UploadOperation,
} from "@rspc/client";
import type { MutationObserverOptions, OmitKeyof } from "@tanstack/query-core";

import { type FreshnessEngine, UTILS_BASE_KEY, UTILS_ENGINE, UTILS_RUNTIME } from "./engine";
import { writeOptions } from "./mutation";
import { copyHeaders } from "./pending";
import type { NamespaceUtils, RspcMutationOptionsResult } from "./types";

/** What `mutate` takes for an upload. */
export interface UploadVariables<P extends UploadOperation> {
  meta: P["input"];
  file: Blob;
}

type UploadError<P extends UploadOperation> = RspcMutationError<
  P["error"],
  "middlewareError" extends keyof P ? Exclude<P["middlewareError"], undefined> : never
>;

export type UploadMutationOptions<P extends UploadOperation, TContext = unknown> = OmitKeyof<
  MutationObserverOptions<P["output"], UploadError<P>, UploadVariables<P>, TContext>,
  "mutationKey" | "mutationFn"
> & {
  /** Origin and mount prefix of the file route. Defaults to the current origin. */
  baseUrl?: string;
  headers?: Record<string, string>;
  credentials?: RequestCredentialsMode;
  /**
   * Offer cached reads for refresh in the reply, with the budget of `freshness({ singleFlight })`.
   * The route must be mounted with `mount_single_flight`.
   */
  singleFlight?: true;
};

/**
 * Options for `useMutation` that upload a file and settle like any other rspc mutation: the reads
 * its `change` receipt names are refetched or evicted before it resolves, an upload whose outcome
 * is unknown reconciles conservatively, and `error.write` tells the two apart.
 *
 * ```tsx
 * const upload = useMutation(uploadMutationOptions(rspc, files.photos, { baseUrl }));
 * upload.mutate({ meta: { album: 42 }, file });
 * ```
 */
export function uploadMutationOptions<P extends UploadOperation, B, TContext = unknown>(
  view: FileView<P, B> & NamespaceUtils,
  route: FileRoute<P>,
  { baseUrl, headers, credentials, singleFlight, ...rest }: UploadMutationOptions<P, TContext> = {},
): RspcMutationOptionsResult<
  P["output"],
  P["error"],
  UploadVariables<P>,
  TContext,
  "middlewareError" extends keyof P ? Exclude<P["middlewareError"], undefined> : never
> {
  const utils = view as unknown as Record<symbol, unknown>;
  const runtime = utils[UTILS_RUNTIME] as Parameters<typeof writeOptions>[0]["runtime"];
  if (!runtime) {
    throw new TypeError("uploadMutationOptions expects utils from createTanstackQueryUtils()");
  }
  const engine = utils[UTILS_ENGINE] as FreshnessEngine | undefined;
  const budget = singleFlight && engine?.singleFlight;
  const mode = budget === true ? {} : budget || "invalidate";
  const frozenHeaders = copyHeaders(headers);
  const normalizedBaseUrl = (baseUrl ?? "").replace(/\/$/, "");
  const write = {
    runtime,
    baseKey: utils[UTILS_BASE_KEY] as readonly unknown[],
    engine,
    path: [route.path],
    target: Object.fromEntries(
      Object.entries(route.context ?? {}).map(([key, { required }]) => [key, required]),
    ),
    headers: frozenHeaders,
    endpoint: [normalizedBaseUrl, credentials ?? null],
  };
  return {
    ...rest,
    // A paused upload resumes through the view that issued it, like a paused mutation.
    ...writeOptions(write, mode, (issuer, input, offers) => {
      const { meta, file } = input as UploadVariables<P>;
      const upload = createUpload<P, B>(issuer.client as FileView<P, B>, route, {
        baseUrl: normalizedBaseUrl || undefined,
      });
      return upload.attempt(meta, file, {
        ...offers,
        headers: frozenHeaders as Record<string, string> | undefined,
        credentials,
      });
    }),
  };
}
