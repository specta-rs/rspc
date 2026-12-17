import { createParser } from "eventsource-parser";

import { type RspcError, RspcTransportError } from "./error";
import {
  applyHeadersRecord,
  isEventStream,
  parseChangeEvent,
  reportCallbackError,
  splitBaseUrl,
} from "./protocol";
import type { ChangeFeedOptions, FetchLike, FetchRequestInit, Unsubscribable } from "./types";

export { tagsHit } from "./protocol";

const DEFAULT_MAX_SSE_BUFFER_SIZE = 16 * 1024 * 1024;
const DEFAULT_RECONNECT_BASE_MS = 250;
const DEFAULT_RECONNECT_MAX_MS = 30_000;
const EPOCH_RE = /^[A-Za-z0-9_-]+$/;
const SEQ_RE = /^\d+$/;

export interface ParsedRevision {
  readonly epoch: string;
  readonly seq: number;
}

/**
 * Parse a scoped causal revision token `"<epoch>:<seq>"`.
 *
 * Matches Rust `Revision::parse`: `epoch` matches `[A-Za-z0-9_-]+` and `seq` is a non-negative
 * safe integer (`0..=Number.MAX_SAFE_INTEGER`).
 */
export function parseRevision(rev: string | undefined): ParsedRevision | undefined {
  if (typeof rev !== "string") return undefined;
  const sep = rev.indexOf(":");
  if (sep <= 0 || sep === rev.length - 1) return undefined;
  const epoch = rev.slice(0, sep);
  if (!EPOCH_RE.test(epoch)) return undefined;
  const seqRaw = rev.slice(sep + 1);
  if (!SEQ_RE.test(seqRaw)) return undefined;
  const seq = Number(seqRaw);
  return Number.isSafeInteger(seq) && seq >= 0 ? { epoch, seq } : undefined;
}

function defaultBackoff(attempt: number): number {
  const exp = Math.min(
    DEFAULT_RECONNECT_MAX_MS,
    DEFAULT_RECONNECT_BASE_MS * 2 ** Math.min(attempt, 10),
  );
  return Math.round(exp * (0.75 + Math.random() * 0.25));
}

function isDefaultTerminalStatus(status: number): boolean {
  return status >= 400 && status < 500 && status !== 408 && status !== 429;
}

function sleep(ms: number, signal: AbortSignal): Promise<boolean> {
  if (signal.aborted) return Promise.resolve(false);
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve(true);
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      resolve(false);
    };
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

/**
 * Connect to a scoped SSE freshness change feed (conventionally `GET {url}/_changes`).
 * Uses `fetch` + `ReadableStream` + `eventsource-parser`, automatically sends `Last-Event-ID`
 * on reconnect, and emits `"ready"`, `"change"`, and `"resync"` events.
 */
export function connectChangeFeed(options: ChangeFeedOptions): Unsubscribable {
  if (options.signal?.aborted) return { unsubscribe() {} };

  const base = splitBaseUrl(options.url);
  const maxSseBufferSize = options.maxSseBufferSize ?? DEFAULT_MAX_SSE_BUFFER_SIZE;
  const controller = new AbortController();
  let stopped = false;
  let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
  let lastEventId = typeof options.after === "string" ? options.after : undefined;

  const cancelReader = () => {
    const current = reader;
    reader = undefined;
    if (current) {
      void current.cancel().catch(() => {});
      current.releaseLock();
    }
  };

  const onExternalAbort = () => stop(options.signal?.reason);
  const stop = (reason?: unknown) => {
    if (stopped) return;
    stopped = true;
    options.signal?.removeEventListener("abort", onExternalAbort);
    cancelReader();
    if (!controller.signal.aborted) controller.abort(reason);
  };
  options.signal?.addEventListener("abort", onExternalAbort, { once: true });

  const invoke = <T>(cb: ((v: T) => void) | undefined, val: T) => {
    if (stopped || !cb) return;
    try {
      cb(val);
    } catch (err) {
      reportCallbackError(err);
    }
  };

  const reconnectDelay = (
    attempt: number,
    error: unknown,
    defaultTerminal: boolean,
  ): number | false => {
    const policy = options.reconnect ?? true;
    if (policy === false) return false;
    if (typeof policy === "function") return policy(attempt, error);
    if (defaultTerminal) return false;
    return defaultBackoff(attempt);
  };

  const buildFeedUrl = (afterToken: string | undefined): string => {
    const params = new URLSearchParams(base.query);
    if (afterToken) params.set("after", afterToken);
    const qs = params.toString();
    return qs ? `${base.path}/_changes?${qs}` : `${base.path}/_changes`;
  };

  void (async () => {
    await Promise.resolve();
    let attempt = 0;
    // oxlint-disable-next-line eslint/no-unmodified-loop-condition -- mutated asynchronously by unsubscribe()
    while (!stopped) {
      let lastError: unknown;
      let defaultTerminal = false;
      try {
        const fetchFn: FetchLike | undefined = options.fetch ?? globalThis.fetch;
        if (typeof fetchFn !== "function") {
          invoke(options.onError, new RspcTransportError("no fetch implementation available"));
          return;
        }
        const effectiveAfter =
          typeof options.after === "function" ? (options.after() ?? lastEventId) : lastEventId;
        const headers = new Headers();
        const resolved =
          typeof options.headers === "function" ? await options.headers() : options.headers;
        if (resolved) applyHeadersRecord(headers, resolved);
        headers.set("Accept", "text/event-stream");
        if (effectiveAfter) headers.set("Last-Event-ID", effectiveAfter);
        if (stopped) return;

        const init: FetchRequestInit = {
          method: "GET",
          headers,
          signal: controller.signal,
          ...(options.credentials !== undefined ? { credentials: options.credentials } : {}),
        };
        const response = await fetchFn(buildFeedUrl(effectiveAfter), init);
        if (stopped) {
          void response.body?.cancel().catch(() => {});
          return;
        }
        if (!response.ok || !isEventStream(response.headers)) {
          void response.body?.cancel().catch(() => {});
          const status = response.status;
          const terminal = isDefaultTerminalStatus(status);
          const err: RspcError<unknown, unknown> = new RspcTransportError(
            `rspc freshness feed rejected with status ${status}`,
            {
              status,
              reconnectable: !terminal,
            },
          );
          invoke(options.onError, err);
          lastError = err;
          defaultTerminal = terminal;
        } else if (!response.body) {
          const err = new RspcTransportError("rspc freshness feed response had no body", {
            status: response.status,
            reconnectable: true,
          });
          invoke(options.onError, err);
          lastError = err;
        } else {
          reader = response.body.getReader();
          const decoder = new TextDecoder("utf-8", { fatal: true });
          const parser = createParser({
            maxBufferSize: maxSseBufferSize,
            onEvent(sse) {
              if (stopped) return;
              if (sse.id) lastEventId = sse.id;
              let parsed: unknown;
              try {
                parsed = JSON.parse(sse.data);
              } catch {
                return;
              }
              const kind = sse.event ?? "change";
              if (kind === "ready" || kind === "resync") {
                if (parsed && typeof parsed === "object") {
                  const rec = parsed as Record<string, unknown>;
                  const scope = typeof rec.scope === "string" ? rec.scope : "";
                  const rev = typeof rec.rev === "string" ? rec.rev : "";
                  if (rev) lastEventId = rev;
                  attempt = 0;
                  invoke(options.onEvent, { type: kind, scope, rev });
                }
              } else if (kind === "change") {
                const event = parseChangeEvent(parsed);
                if (event) {
                  if (event.rev) lastEventId = event.rev;
                  attempt = 0;
                  invoke(options.onEvent, { type: "change", event });
                }
              }
            },
            onError(err) {
              if (err.type === "max-buffer-size-exceeded") {
                throw new RspcTransportError("rspc freshness feed SSE buffer exceeded limit", {
                  cause: err,
                  status: response.status,
                });
              }
            },
          });
          // oxlint-disable-next-line eslint/no-unmodified-loop-condition -- mutated asynchronously by unsubscribe()/cancelReader()
          while (!stopped && reader) {
            const { done, value } = await reader.read();
            if (stopped) return;
            if (value) parser.feed(decoder.decode(value, { stream: true }));
            if (done) {
              parser.feed(decoder.decode(undefined, { stream: false }));
              break;
            }
          }
        }
      } catch (cause) {
        if (stopped) return;
        const err = new RspcTransportError("rspc freshness feed disconnected", {
          cause,
          reconnectable: true,
        });
        invoke(options.onError, err);
        lastError = err;
      } finally {
        cancelReader();
      }
      if (stopped) return;
      const delay = reconnectDelay(attempt++, lastError, defaultTerminal);
      if (delay === false) return;
      if (!(await sleep(Math.max(0, delay), controller.signal))) return;
    }
  })();

  return { unsubscribe: () => stop(options.signal?.reason) };
}
