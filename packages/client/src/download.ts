import { isRspcError, type RspcError, RspcTransportError } from "./error";
import { applyFileContext, type FileContext, type FileView, isRoute } from "./file";
import { decodeEnvelope } from "./protocol";
import type { FileRoute } from "./types";

/** Separate from Procedure so it cannot be used with a JSON or IPC client. */
export type DownloadOperation = {
  kind: "download";
  input: unknown;
  error: unknown;
  middlewareError: unknown;
  context?: { readonly [key: string]: "secret" | "public" | undefined };
};

export type DownloadResult<P extends DownloadOperation> =
  | {
      ok: true;
      filename: string;
      contentType: string;
      contentLength?: number;
      stream: ReadableStream<Uint8Array>;
    }
  | { ok: false; error: RspcError<P["error"], P["middlewareError"]> };

const jsonLimit = 64 * 1024;
const attachment =
  /^attachment; filename="([A-Za-z0-9_-](?:[A-Za-z0-9_. -]{0,253}[A-Za-z0-9_-])?)"$/;
const mediaType = /^[a-z0-9][a-z0-9!#$&^_.+-]{0,126}\/[a-z0-9][a-z0-9!#$&^_.+-]{0,126}$/;

function boundedBody(
  body: ReadableStream<Uint8Array>,
  limit: number,
  length: number | undefined,
  signal?: AbortSignal,
) {
  const reader = body.getReader();
  let received = 0;
  let abort: () => void;
  function detach() {
    signal?.removeEventListener("abort", abort);
  }
  function cancel(reason: unknown) {
    detach();
    return reader.cancel(reason).catch(() => {});
  }
  return new ReadableStream<Uint8Array>(
    {
      start(controller) {
        abort = () => {
          controller.error(
            new RspcTransportError("download aborted", {
              cause: signal?.reason,
            }),
          );
          void cancel(signal?.reason);
        };
        if (signal?.aborted) abort();
        else signal?.addEventListener("abort", abort, { once: true });
      },
      async pull(controller) {
        try {
          const { done, value } = await reader.read();
          if (done) {
            if (length !== undefined && received !== length) throw new Error("truncated download");
            detach();
            controller.close();
            return;
          }
          received += value.byteLength;
          if (received > (length ?? limit)) throw new Error("download exceeds byte limit");
          controller.enqueue(value);
        } catch (cause) {
          controller.error(new RspcTransportError("download body failed", { cause }));
          void cancel(cause);
        }
      },
      cancel,
    },
    { highWaterMark: 0 },
  );
}

type DownloadConfig = { baseUrl?: string; maxBytes?: number };
type Download<P extends DownloadOperation> = (
  input: P["input"],
  options?: { signal?: AbortSignal; headers?: RequestInit["headers"] },
) => Promise<DownloadResult<P>>;

/**
 * One HTTP POST, with no redirects, retries, batching or cache integration.
 *
 * An operation with call context takes a view as its first argument:
 * `createDownload(withContext(api, { session }), files.photo)`.
 */
export function createDownload<P extends DownloadOperation>(
  url: string,
  maxBytes: number,
): Download<P>;
export function createDownload<P extends DownloadOperation>(
  route: FileRoute<P> & FileContext<P, unknown>,
  options?: DownloadConfig,
): Download<P>;
export function createDownload<P extends DownloadOperation, B>(
  view: FileView<P, B>,
  route: FileRoute<P>,
  options?: DownloadConfig,
): Download<P>;
export function createDownload<P extends DownloadOperation>(
  first: string | object,
  second?: number | FileRoute<P> | DownloadConfig,
  third?: DownloadConfig,
): Download<P> {
  if (typeof first === "string" && typeof second === "number") return download<P>(first, second);
  if (typeof first === "string" || typeof second === "number")
    throw new TypeError("expected a file route or a URL and byte limit");
  const [view, route, opts] =
    second && isRoute(second) ? [first, second, third] : [undefined, first as FileRoute<P>, second];
  const url = (opts?.baseUrl ?? "").replace(/\/$/, "") + route.path;
  return download<P>(url, Math.min(route.maxBytes, opts?.maxBytes ?? Infinity), route, view);
}

function download<P extends DownloadOperation>(
  url: string,
  maxBytes: number,
  route?: FileRoute<P>,
  view?: object,
): Download<P> {
  if (!Number.isSafeInteger(maxBytes) || maxBytes < 0)
    throw new RangeError("invalid download limit");
  return async (input, { signal, headers } = {}) => {
    let response: Response | undefined;
    try {
      const requestHeaders = new Headers(headers);
      requestHeaders.set("content-type", "application/json");
      await applyFileContext(requestHeaders, route, view, signal);
      response = await fetch(url, {
        method: "POST",
        headers: requestHeaders,
        body: JSON.stringify({ input: input ?? null }),
        signal,
        cache: "no-store",
        redirect: "error",
      });
      const { status, body } = response;
      if (!body) throw new Error("missing download body");
      const contentType = response.headers.get("content-type") ?? "";
      if (status >= 400 && contentType === "application/json") {
        const raw = await new Response(boundedBody(body, jsonLimit, undefined, signal)).json();
        const error = decodeEnvelope(raw, status, false);
        if (!isRspcError<P["error"], P["middlewareError"]>(error))
          throw new Error("unexpected success envelope");
        return { ok: false, error };
      }
      const filename = attachment.exec(response.headers.get("content-disposition") ?? "")?.[1];
      const rawLength = response.headers.get("content-length");
      const contentLength = rawLength === null ? undefined : Number(rawLength);
      if (
        status !== 200 ||
        !filename ||
        !mediaType.test(contentType) ||
        /[/+]json$/.test(contentType) ||
        contentType === "text/event-stream" ||
        response.headers.has("content-encoding") ||
        (contentLength !== undefined &&
          (!/^\d+$/.test(rawLength ?? "") ||
            !Number.isSafeInteger(contentLength) ||
            contentLength > maxBytes))
      )
        throw new Error("invalid download metadata");
      return {
        ok: true,
        filename,
        contentType,
        contentLength,
        stream: boundedBody(body, maxBytes, contentLength, signal),
      };
    } catch (cause) {
      if (!response?.body?.locked) void response?.body?.cancel().catch(() => {});
      if (isRspcError(cause) && cause.kind === "framework") return { ok: false, error: cause };
      return {
        ok: false,
        error: new RspcTransportError("download failed", {
          cause,
          status: response?.status,
        }),
      };
    }
  };
}
