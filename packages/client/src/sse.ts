import { type RspcError, RspcFrameworkError, RspcTransportError } from "./error";
import {
  buildRequestUrl,
  HeaderResolutionError,
  type HttpCapability,
  type HttpKit,
  parseEnvelope,
  postEnvelope,
  resolveHeadersAndContextOrAbort,
} from "./http-kit";
import { isEventStream, parseChangeEvent, reportCallbackError, splitBaseUrl } from "./protocol";
import {
  createSseParser,
  EVENT_ID_RE,
  type SseParseErrorCode,
  type SseParser,
  sseSlices,
} from "./sse-parser";
import type {
  ChangeFeedOptions,
  FeedTransportState,
  FetchLike,
  FetchRequestInit,
  HttpChangeFeedOptions,
  HttpSubscriptionOptions,
  Transport,
  TransportSubscriptionOptions,
  Unsubscribable,
} from "./types";

const DEFAULT_MAX_SSE_BUFFER_SIZE = 16 * 1024 * 1024;
const DEFAULT_RECONNECT_BASE_MS = 250;
const DEFAULT_RECONNECT_MAX_MS = 30_000;

function sseParseError(
  code: SseParseErrorCode,
  status: number,
  bufferMessage = "rspc SSE frame exceeded maximum buffer size",
): RspcTransportError {
  const message =
    code === "buffer_exceeded"
      ? bufferMessage
      : code === "id_without_data"
        ? "rspc SSE id without data"
        : "rspc SSE frame contained invalid event id";
  return new RspcTransportError(message, { status });
}

export type { FeedTransportState, HttpChangeFeedOptions, HttpSubscriptionOptions };

/**
 * Enable SSE subscriptions (`.subscribe()` / `.iterate()`) on `httpTransport()`.
 *
 * ```ts
 * import { httpTransport } from "@rspc/client";
 * import { subscriptions } from "@rspc/client/sse";
 *
 * const transport = httpTransport({
 *   url: "/rspc",
 *   subscriptions: subscriptions({ method: "GET" }),
 * });
 * ```
 */
export function subscriptions(
  opts?: HttpSubscriptionOptions,
): HttpCapability<NonNullable<Transport["subscription"]>> {
  const defaultMethod = opts?.method ?? "GET";
  const maxSseBufferSize = opts?.maxSseBufferSize ?? DEFAULT_MAX_SSE_BUFFER_SIZE;

  return (kit: HttpKit) => {
    return function executeSubscription(
      path: readonly string[],
      input: unknown,
      callOpts?: TransportSubscriptionOptions,
    ): Unsubscribable {
      // PROTOCOL.md CLIENT-07: already-aborted signal delivers nothing and does not fetch.
      if (callOpts?.signal?.aborted) {
        return { unsubscribe() {} };
      }

      const fullPath = path.join(".");
      const method = callOpts?.method ?? defaultMethod;
      // Derived controller forwards the caller's abort reason and also aborts on unsubscribe().
      const controller = new AbortController();
      let stopped = false;
      let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;

      const cancelReader = () => {
        const current = reader;
        reader = undefined;
        if (current) {
          void current.cancel().catch(() => {});
          current.releaseLock();
        }
      };

      const onExternalAbort = () => {
        stop(callOpts?.signal?.reason);
      };

      const stop = (reason?: unknown) => {
        if (stopped) return;
        stopped = true;
        if (callOpts?.signal) {
          callOpts.signal.removeEventListener("abort", onExternalAbort);
        }
        cancelReader();
        if (!controller.signal.aborted) {
          controller.abort(reason);
        }
      };

      const invokeCallback = (fn: (() => void) | undefined, stopOnThrow: boolean): boolean => {
        if (!fn) return true;
        try {
          fn();
          return true;
        } catch (err) {
          if (stopOnThrow) {
            stop();
          }
          reportCallbackError(err);
          return false;
        }
      };

      const fail = (err: RspcError<unknown, unknown>) => {
        if (stopped) return;
        stop();
        invokeCallback(callOpts?.onError ? () => callOpts.onError!(err) : undefined, false);
      };

      if (callOpts?.signal) {
        callOpts.signal.addEventListener("abort", onExternalAbort, { once: true });
      }

      void (async () => {
        try {
          // Always yield one microtask before running fallible prep so `subscribe()`
          // returns its `Unsubscribable` handle before `onError` can ever fire.
          await Promise.resolve();
          if (stopped) return;

          let url: string;
          let body: string | undefined;
          let headers: Headers;
          let fetchFn: FetchLike;

          try {
            const lastEventId = callOpts?.lastEventId;
            if (lastEventId !== undefined && !EVENT_ID_RE.test(lastEventId)) {
              throw new RspcFrameworkError("BadInput", "invalid Last-Event-ID", 0);
            }
            url = buildRequestUrl(kit.base, fullPath, method, input);
            body = method === "POST" ? postEnvelope(input) : undefined;
            headers = await resolveHeadersAndContextOrAbort(
              kit.headers,
              callOpts,
              method,
              controller.signal,
            );
            // Only the validated `lastEventId` option may populate `Last-Event-ID`.
            headers.delete("last-event-id");
            if (lastEventId !== undefined) {
              headers.set("Last-Event-ID", lastEventId);
            }
            fetchFn = kit.getFetch();
          } catch (cause) {
            if (stopped) return;
            if (cause instanceof RspcFrameworkError || cause instanceof RspcTransportError) {
              fail(cause);
            } else {
              fail(
                new RspcTransportError("failed to prepare subscription request", {
                  cause: cause instanceof HeaderResolutionError ? cause.cause : cause,
                }),
              );
            }
            return;
          }

          if (stopped) return;

          let response: Response;
          try {
            const init: FetchRequestInit = {
              method,
              headers,
              signal: controller.signal,
            };
            if (body !== undefined) init.body = body;
            if (kit.credentials !== undefined) {
              init.credentials = kit.credentials;
            }
            response = await fetchFn(url, init);
          } catch (cause) {
            if (stopped) return;
            fail(
              new RspcTransportError("rspc subscription request failed", {
                reconnectable: !(cause instanceof Error && cause.name === "AbortError"),
                cause,
              }),
            );
            return;
          }

          if (stopped) {
            void response.body?.cancel().catch(() => {});
            return;
          }

          // PROTOCOL.md CLIENT-03 / RES-03: non-SSE response is parsed as a single envelope.
          if (!isEventStream(response.headers)) {
            let text: string;
            try {
              text = await response.text();
            } catch (cause) {
              if (stopped) return;
              fail(
                new RspcTransportError("failed to read rspc response body", {
                  cause,
                  status: response.status,
                }),
              );
              return;
            }

            if (stopped) return;
            const envelope = parseEnvelope(text, response.status, false);
            fail(
              envelope instanceof Error
                ? envelope
                : new RspcTransportError("expected text/event-stream for subscription", {
                    status: response.status,
                  }),
            );
            return;
          }

          if (!response.body) {
            fail(
              new RspcTransportError("rspc SSE response had no body", {
                status: response.status,
              }),
            );
            return;
          }

          let decoder: TextDecoder;
          let parser: SseParser;
          try {
            reader = response.body.getReader();
            decoder = new TextDecoder("utf-8", { fatal: true });
            parser = createSseParser({
              maxBufferSize: maxSseBufferSize,
              strictId: true,
            });
          } catch (cause) {
            if (stopped) return;
            fail(
              new RspcTransportError("failed to initialize SSE stream reader", {
                cause,
                status: response.status,
              }),
            );
            return;
          }

          if (!invokeCallback(callOpts?.onStarted, true) || stopped) return;

          // oxlint-disable-next-line eslint/no-unmodified-loop-condition -- mutated asynchronously by stop()
          while (!stopped) {
            let readResult: ReadableStreamReadResult<Uint8Array>;
            try {
              const activeReader = reader;
              if (!activeReader) return;
              readResult = await activeReader.read();
            } catch (cause) {
              if (stopped) return;
              fail(
                new RspcTransportError("rspc subscription stream read failed", {
                  reconnectable:
                    response.ok && !(cause instanceof Error && cause.name === "AbortError"),
                  cause,
                  status: response.status,
                }),
              );
              return;
            }

            if (stopped) return;

            for (const slice of sseSlices(readResult.value)) {
              let decoded: string;
              try {
                decoded = decoder.decode(slice, { stream: slice !== undefined });
              } catch (cause) {
                fail(
                  new RspcTransportError("rspc SSE stream contained invalid UTF-8", {
                    cause,
                    status: response.status,
                  }),
                );
                return;
              }
              for (const step of parser.feed(decoded)) {
                if (step.type === "error") {
                  return fail(sseParseError(step.code, response.status));
                }
                const { data: frameData, id: eventId } = step.event;
                const envelope = parseEnvelope(frameData, response.status, true);
                const terminal =
                  envelope instanceof Error
                    ? !(envelope instanceof RspcTransportError)
                    : envelope.type === "done";
                if (terminal && eventId !== undefined) {
                  return fail(
                    new RspcTransportError("rspc terminal frame must not carry an event id", {
                      status: response.status,
                    }),
                  );
                }
                if (envelope instanceof Error) return fail(envelope);
                if (envelope.type === "done") {
                  // CLIENT-08: ignore all trailing bytes, even invalid UTF-8.
                  stop();
                  invokeCallback(callOpts?.onComplete, false);
                  return;
                }
                if (
                  !invokeCallback(
                    callOpts?.onData ? () => callOpts.onData!(envelope.data) : undefined,
                    true,
                  ) ||
                  stopped
                )
                  return;
                // RESUME-05: advance cursor only after onData succeeded and stream stays open.
                if (eventId !== undefined && callOpts?.onEventId) {
                  if (!invokeCallback(() => callOpts.onEventId!(eventId), true) || stopped) return;
                }
                if (callOpts?.waitForDemand) {
                  try {
                    await callOpts.waitForDemand();
                  } catch (cause) {
                    return fail(
                      new RspcTransportError("rspc subscription demand failed", {
                        cause,
                        status: response.status,
                      }),
                    );
                  }
                }
                if (stopped) return;
              }
            }
            if (readResult.done) {
              // PROTOCOL.md SSE-08 / CLIENT-04: EOF without terminal frame is truncation.
              fail(
                new RspcTransportError("rspc stream ended without a terminal frame", {
                  reconnectable: response.ok,
                  status: response.status,
                }),
              );
              return;
            }
          }
        } finally {
          if (callOpts?.signal) {
            callOpts.signal.removeEventListener("abort", onExternalAbort);
          }
          cancelReader();
        }
      })();

      return {
        unsubscribe() {
          stop(callOpts?.signal?.reason);
        },
      };
    };
  };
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
 * Enable the live SSE freshness change feed (`GET {url}/_changes`) on `httpTransport()`.
 *
 * ```ts
 * import { httpTransport } from "@rspc/client";
 * import { changeFeed } from "@rspc/client/sse";
 *
 * const transport = httpTransport({
 *   url: "/rspc",
 *   changeFeed: changeFeed(),
 * });
 * ```
 */
export function changeFeed(
  opts?: HttpChangeFeedOptions,
): HttpCapability<NonNullable<Transport["changeFeed"]>> {
  return (kit: HttpKit) => {
    return function openChangeFeed(feedOpts) {
      const explicitUrl = feedOpts?.url ?? opts?.url;
      // Do not forward transport credentials/headers across a caller-supplied URL override
      // unless explicitly provided on the feed options.
      const customUrl = explicitUrl !== undefined && explicitUrl !== kit.url;
      return connectChangeFeed({
        url: explicitUrl ?? kit.url,
        fetch: feedOpts?.fetch ?? kit.fetch,
        headers: feedOpts?.headers ?? (customUrl ? undefined : kit.headers),
        credentials: feedOpts?.credentials ?? (customUrl ? undefined : kit.credentials),
        maxSseBufferSize: feedOpts?.maxSseBufferSize ?? opts?.maxSseBufferSize,
        reconnect: feedOpts?.reconnect ?? opts?.reconnect,
        after: feedOpts?.after,
        signal: feedOpts?.signal,
        context: feedOpts?.context,
        contextHeaders: feedOpts?.contextHeaders,
        onEvent: feedOpts?.onEvent,
        onError: feedOpts?.onError,
        onState: feedOpts?.onState,
      });
    };
  };
}

/**
 * Connect to a scoped SSE freshness change feed (conventionally `GET {url}/_changes`).
 * Uses `fetch` + `ReadableStream`, automatically resolves headers and bound `ContextHeader`
 * providers on every attempt, sends `Last-Event-ID` on reconnect, and emits `"ready"`,
 * `"change"`, and `"resync"` events.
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

  const emitState = (state: FeedTransportState) => {
    invoke(options.onState, state);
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
    // Allow one auth-refresh retry on 401/403 under the default reconnect policy before going terminal.
    let authRetried = false;
    // oxlint-disable-next-line eslint/no-unmodified-loop-condition -- mutated asynchronously by unsubscribe()
    while (!stopped) {
      let lastError: unknown;
      let defaultTerminal = false;
      emitState({ type: "connecting", attempt });
      try {
        const fetchFn: FetchLike | undefined = options.fetch ?? globalThis.fetch;
        if (typeof fetchFn !== "function") {
          const err = new RspcTransportError("no fetch implementation available");
          invoke(options.onError, err);
          emitState({ type: "closed", error: err });
          return;
        }
        // When `after` is a dynamic resolver, its return value (including `undefined`) is authoritative.
        const effectiveAfter = typeof options.after === "function" ? options.after() : lastEventId;

        const resolvedContext =
          typeof options.context === "function" ? options.context() : options.context;

        let headers: Headers;
        try {
          headers = await resolveHeadersAndContextOrAbort(
            options.headers,
            {
              context: resolvedContext,
              contextHeaders: options.contextHeaders,
            },
            "GET",
            controller.signal,
          );
        } catch (cause) {
          if (stopped) return;
          const err =
            cause instanceof RspcFrameworkError || cause instanceof RspcTransportError
              ? cause
              : new RspcTransportError("failed to resolve freshness feed headers", {
                  cause: cause instanceof HeaderResolutionError ? cause.cause : cause,
                  reconnectable: true,
                });
          invoke(options.onError, err);
          lastError = err;
          defaultTerminal = cause instanceof RspcFrameworkError;
          if (stopped) return;
          const delay = reconnectDelay(attempt++, lastError, defaultTerminal);
          if (delay === false) {
            emitState({ type: "closed", error: lastError });
            return;
          }
          emitState({ type: "retrying", delayMs: Math.max(0, delay), error: lastError });
          if (!(await sleep(Math.max(0, delay), controller.signal))) return;
          continue;
        }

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
          const hasDynamicAuth =
            typeof options.headers === "function" ||
            (resolvedContext !== undefined && Object.keys(resolvedContext).length > 0);
          const canRetryAuth = status === 401 && hasDynamicAuth && !authRetried;
          if (canRetryAuth) authRetried = true;
          const terminal = isDefaultTerminalStatus(status) && !canRetryAuth;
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
          authRetried = false;
          reader = response.body.getReader();
          const decoder = new TextDecoder("utf-8", { fatal: true });
          const parser = createSseParser({ maxBufferSize: maxSseBufferSize });
          const handleSteps = (decoded: string) => {
            for (const step of parser.feed(decoded)) {
              if (stopped) return;
              if (step.type === "error") {
                throw sseParseError(
                  step.code,
                  response.status,
                  "rspc freshness feed SSE buffer exceeded limit",
                );
              }
              const sse = step.event;
              let parsed: unknown;
              try {
                parsed = JSON.parse(sse.data);
              } catch {
                // Do not advance `lastEventId` on malformed frames.
                continue;
              }
              const kind = sse.event ?? "change";
              if (kind === "ready" || kind === "resync") {
                if (parsed && typeof parsed === "object") {
                  const rec = parsed as Record<string, unknown>;
                  const scope = typeof rec.scope === "string" ? rec.scope : "";
                  const rev = typeof rec.rev === "string" ? rec.rev : "";
                  if (rev) lastEventId = rev;
                  else if (sse.id) lastEventId = sse.id;
                  attempt = 0;
                  invoke(options.onEvent, { type: kind, scope, rev });
                }
              } else if (kind === "change") {
                const event = parseChangeEvent(parsed);
                if (event) {
                  if (event.rev) lastEventId = event.rev;
                  else if (sse.id) lastEventId = sse.id;
                  attempt = 0;
                  invoke(options.onEvent, { type: "change", event });
                }
              }
            }
          };
          // oxlint-disable-next-line eslint/no-unmodified-loop-condition -- mutated asynchronously by unsubscribe()/cancelReader()
          while (!stopped && reader) {
            const { done, value } = await reader.read();
            if (stopped) return;
            if (value) handleSteps(decoder.decode(value, { stream: true }));
            if (done) {
              handleSteps(decoder.decode(undefined, { stream: false }));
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
      if (delay === false) {
        emitState({ type: "closed", error: lastError });
        return;
      }
      emitState({ type: "retrying", delayMs: Math.max(0, delay), error: lastError });
      if (!(await sleep(Math.max(0, delay), controller.signal))) return;
    }
  })();

  return { unsubscribe: () => stop(options.signal?.reason) };
}
