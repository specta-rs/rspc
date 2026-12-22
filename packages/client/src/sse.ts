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
import { isEventStream, reportCallbackError } from "./protocol";
import {
  createSseParser,
  EVENT_ID_RE,
  type SseParseErrorCode,
  type SseParser,
  sseSlices,
} from "./sse-parser";
import type {
  FetchLike,
  FetchRequestInit,
  HttpSubscriptionOptions,
  Transport,
  TransportSubscriptionOptions,
  Unsubscribable,
} from "./types";

const DEFAULT_MAX_SSE_BUFFER_SIZE = 16 * 1024 * 1024;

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

export type { HttpSubscriptionOptions };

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
