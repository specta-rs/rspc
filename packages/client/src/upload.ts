import { viewRuntime } from "./context";
import { RspcTransportError } from "./error";
import { applyFileContext, type FileContext, type FileView, isRoute } from "./file";
import { prepareOffers } from "./http";
import { type MutationAttempt, settleWrite, WriteAttempt, type WriteOutcome } from "./outcome";
import { decodeEnvelope, mutationResult } from "./protocol";
import type {
  FileRoute,
  MutationResult,
  RefreshRequest,
  RequestCredentialsMode,
  SingleFlightOptions,
} from "./types";

/** A separate HTTP operation. Never a JSON Procedure or a refresh target. */
export type UploadOperation = {
  kind: "upload";
  input: unknown;
  output: unknown;
  error: unknown;
  middlewareError?: unknown;
  context?: { readonly [key: string]: "secret" | "public" | undefined };
};

export interface UploadOptions extends SingleFlightOptions {
  headers?: Record<string, string> | undefined;
  credentials?: RequestCredentialsMode | undefined;
  signal?: AbortSignal | undefined;
  /** Queries to refresh inline, if the route was mounted with `mount_single_flight`. */
  refresh?: readonly RefreshRequest[] | undefined;
}

type UploadConfig = { baseUrl?: string };
type MiddlewareError<P extends UploadOperation> = "middlewareError" extends keyof P
  ? Exclude<P["middlewareError"], undefined>
  : never;
type UploadArgs<P extends UploadOperation> = [
  meta: P["input"],
  file: Blob,
  options?: UploadOptions,
];

/** Sends one file. The call itself resolves to the output, like `mutate` of a procedure. */
export interface Upload<P extends UploadOperation> {
  (...args: UploadArgs<P>): Promise<P["output"]>;
  /** Like `execute` of a mutation: also returns the `change` receipt and any refreshed reads. */
  execute(...args: UploadArgs<P>): Promise<MutationResult<P["output"]>>;
  /**
   * Like `outcome` of a mutation: never rejects, and tells an upload that was certainly refused
   * (`rejected`) from one that may have been stored (`unknown`). The file is sent once and never
   * resubmitted.
   */
  outcome(
    ...args: UploadArgs<P>
  ): Promise<WriteOutcome<MutationResult<P["output"]>, P["error"], MiddlewareError<P>>>;
  /** For cache adapters: the settled write with its receipt. */
  attempt(...args: UploadArgs<P>): Promise<MutationAttempt>;
}

const track = () => new WriteAttempt(undefined);

/**
 * One multipart POST. Fetch supplies the boundary and must not replay redirects.
 *
 * An operation with call context takes a view as its first argument:
 * `createUpload(withContext(api, { session }), files.photos)`.
 */
export function createUpload<P extends UploadOperation>(
  route: string | (FileRoute<P> & FileContext<P, unknown>),
  options?: UploadConfig,
): Upload<P>;
export function createUpload<P extends UploadOperation, B>(
  view: FileView<P, B>,
  route: FileRoute<P>,
  options?: UploadConfig,
): Upload<P>;
export function createUpload<P extends UploadOperation>(
  first: string | object,
  second?: FileRoute<P> | UploadConfig,
  third?: UploadConfig,
): Upload<P> {
  const [view, route, config] =
    second && isRoute(second)
      ? [first as object, second, third]
      : [undefined, first as string | FileRoute<P>, second];
  const url =
    typeof route === "string" ? route : (config?.baseUrl ?? "").replace(/\/$/, "") + route.path;

  async function send(
    attempt: WriteAttempt,
    [meta, file, options = {}]: UploadArgs<P>,
  ): Promise<MutationResult> {
    const { headers, credentials, signal } = options;
    signal?.throwIfAborted();
    const requestHeaders = new Headers(headers);
    requestHeaders.delete("content-type");
    requestHeaders.set("x-rspc-upload", "1");
    attempt.phase = "provider";
    await applyFileContext(
      requestHeaders,
      typeof route === "string" ? undefined : route,
      view,
      signal,
    );
    signal?.throwIfAborted();
    attempt.phase = "local";
    const body = new FormData();
    const json = JSON.stringify(meta);
    if (json === undefined) throw new TypeError("Expected JSON upload metadata");
    body.append("meta", json);
    // `{${prepared.members}}` adds 2 braces while `prepareOffers` reserves 1 byte for a leading comma.
    const prepared = prepareOffers("", options, 8191);
    if (prepared) body.append("refresh", `{${prepared.members}}`);
    // The filename overload requires an actual Blob and prevents string coercion.
    body.append("file", file, "upload");

    attempt.phase = "transport";
    let response: Response;
    try {
      response = await fetch(url, {
        method: "POST",
        body,
        headers: requestHeaders,
        credentials,
        signal,
        redirect: "error",
      });
    } catch (cause) {
      signal?.throwIfAborted();
      throw new RspcTransportError("upload request failed", { cause });
    }
    const { status } = response;
    const type = response.headers.get("content-type")?.split(";", 1)[0];
    if (type?.trim().toLowerCase() !== "application/json") {
      void response.body?.cancel().catch(() => {});
      attempt.phase = "protocol";
      throw new RspcTransportError("expected JSON upload response", { status });
    }
    let parsed: unknown;
    try {
      parsed = await response.json();
    } catch (cause) {
      signal?.throwIfAborted();
      attempt.phase = "protocol";
      throw new RspcTransportError("invalid upload response", {
        cause,
        status,
      });
    }
    signal?.throwIfAborted();
    const envelope = decodeEnvelope(parsed, status, false);
    if (envelope instanceof Error) {
      attempt.phase = envelope instanceof RspcTransportError ? "protocol" : "response";
      throw envelope;
    }
    if (status !== 200) {
      attempt.phase = "protocol";
      throw new RspcTransportError("unexpected upload status", { status });
    }
    const result = mutationResult(envelope, prepared?.offers);
    const decodeRefreshed = view ? viewRuntime(view).decodeRefreshed : undefined;
    if (decodeRefreshed && result.refreshed.length) {
      return { ...result, refreshed: decodeRefreshed(prepared?.offers, result.refreshed) };
    }
    return result;
  }

  return Object.assign(async (...args: UploadArgs<P>) => (await send(track(), args)).data, {
    execute: (...args: UploadArgs<P>) => send(track(), args),
    async outcome(...args: UploadArgs<P>) {
      const attempt = track();
      try {
        return { write: "acknowledged" as const, result: await send(attempt, args) };
      } catch (cause) {
        return attempt.failed(cause, args[2]?.signal);
      }
    },
    attempt(...args: UploadArgs<P>) {
      const attempt = track();
      return settleWrite(attempt, args[2]?.signal, () => send(attempt, args));
    },
  }) as Upload<P>;
}
