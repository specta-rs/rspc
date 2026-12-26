import {
  type CallOptions,
  decodeEnvelope,
  isRspcError,
  type MutationCallOptions,
  type MutationResult,
  mutationAttempt,
  mutationResult,
  type ProcedureKind,
  type QueryResult,
  queryResult,
  type RspcError,
  RspcFrameworkError,
  RspcTransportError,
  reportCallbackError,
  type SubscriptionCapableTransport,
  type Transport,
  type TransportCall,
  type TransportContext,
  type TransportSubscriptionOptions,
  type Unsubscribable,
  type WriteAttempt,
} from "@rspc/client";
import { Channel, invoke } from "@tauri-apps/api/core";

const COMMAND = "plugin:rspc|handle_rpc";
const EVENT_ID_RE = /^[A-Za-z0-9._~:+/=-]{1,1024}$/;
type WireResponse = { eventId?: string; envelope: unknown };
type IpcCall =
  | {
      kind: "query";
      resolve: (value: QueryResult) => void;
      reject: (reason: unknown) => void;
    }
  | {
      kind: "mutation";
      attempt: WriteAttempt | undefined;
      resolve: (value: MutationResult) => void;
      reject: (reason: unknown) => void;
    }
  | { kind: "subscription"; opts: TransportSubscriptionOptions | undefined };

async function invokeCommand(
  path: string,
  input: unknown,
  kind: ProcedureKind,
  channel: Channel<WireResponse>,
  context?: Record<string, string>,
  lastEventId?: string,
) {
  const req = {
    method: "requestV3",
    params: {
      path,
      input: input ?? null,
      kind,
      ...(context !== undefined ? { context } : {}),
      ...(lastEventId !== undefined ? { lastEventId } : {}),
    },
  };
  return invoke(COMMAND, { req, channel });
}

function sendAbort(channel: Channel<WireResponse>): void {
  // The request is no longer interesting, so a failing abort is ignored.
  void invoke(COMMAND, {
    req: { method: "abort", params: channel.id },
    channel,
  }).catch(() => {});
}

function abortReason(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
}

function untilAborted<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return promise;
  if (signal.aborted) {
    void promise.catch(() => {});
    return Promise.reject(abortReason(signal));
  }
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(abortReason(signal));
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
        return undefined;
      },
      (err) => {
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
  });
}

function unsupportedOptions(opts?: CallOptions) {
  if (opts?.headers !== undefined || opts?.method !== undefined) {
    return new RspcFrameworkError(
      "BadContext",
      "Tauri IPC cannot send HTTP headers or HTTP method overrides",
      undefined,
      undefined,
      "invalid",
    );
  }
}

async function resolveIpcContext(
  context: TransportContext | undefined,
  signal?: AbortSignal,
): Promise<Record<string, string> | undefined> {
  if (!context) return undefined;
  const values = await untilAborted(context.resolve(signal), signal);
  const out: Record<string, string> = {};
  let hasAny = false;
  // Validate values before JSON serialization so non-string entries (such as `undefined`,
  // which `JSON.stringify` would silently omit) fail locally with structured BadContext.
  for (const [key, value] of Object.entries(values)) {
    if (typeof value !== "string") {
      throw new RspcFrameworkError(
        "BadContext",
        `context "${key}" must be a string`,
        undefined,
        undefined,
        "invalid",
        key,
      );
    }
    out[key] = value;
    hasAny = true;
  }
  return hasAny ? out : undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseResponse(raw: unknown, stream: boolean) {
  if (!isRecord(raw) || !("envelope" in raw)) {
    return new RspcTransportError("invalid rspc IPC frame");
  }
  return decodeEnvelope(raw.envelope, undefined, stream);
}

function startError(raw: unknown): RspcError<unknown, unknown> | undefined {
  if (isRecord(raw)) {
    if (raw.type === "started") return;
    if (raw.type === "failed") {
      const error = parseResponse(raw.frame, false);
      if (error instanceof Error) return error;
    }
  }
  return new RspcTransportError("invalid rspc IPC command result");
}

// Limit frames racing the start acknowledgement. The producer is cancelled
// once registration resolves, just like an early caller abort.
const MAX_PENDING_FRAMES = 1024;

function dispatch(
  path: string,
  input: unknown,
  context: Record<string, string> | undefined,
  signal: AbortSignal | undefined,
  call: IpcCall,
): Unsubscribable {
  const channel = new Channel<WireResponse>();
  let stopped = false;
  let invoked = false;
  let abortRequested = false;
  // Unary frames settle immediately. Streams buffer until onStarted.
  let queue: unknown[] | undefined = call.kind === "subscription" ? [] : undefined;

  const stop = (cancel = false) => {
    if (stopped) return;
    stopped = true;
    signal?.removeEventListener("abort", onAbort);
    // oxlint-disable-next-line unicorn/prefer-add-event-listener -- Tauri Channel is not a DOM EventTarget
    channel.onmessage = () => {};
    queue = undefined;
    if (cancel) {
      abortRequested = true;
      if (invoked) sendAbort(channel);
    }
  };
  const onAbort = () => {
    if (stopped) return;
    if (call.kind === "mutation" && call.attempt) call.attempt.phase = "cancelled";
    if (call.kind !== "subscription" && signal) call.reject(abortReason(signal));
    stop(true);
  };
  const notify = (fn?: () => void) => {
    try {
      fn?.();
    } catch (err) {
      stop(true);
      reportCallbackError(err);
    }
  };
  const fail = (err: RspcError<unknown, unknown>, cancel = false, fromInvokeReject = false) => {
    if (stopped) return;
    stop(cancel);
    if (call.kind === "mutation" && call.attempt && !fromInvokeReject) {
      call.attempt.phase = err instanceof RspcTransportError ? "protocol" : "response";
    }
    if (call.kind !== "subscription") return call.reject(err);
    const onError = call.opts?.onError;
    if (onError) notify(() => onError(err));
  };

  const handle = (raw: unknown) => {
    if (stopped) return;
    const response = parseResponse(raw, call.kind === "subscription");
    const eventId = isRecord(raw) ? raw.eventId : undefined;
    // RESUME-04: only an `ok` subscription frame may carry a (valid) event ID.
    const tracked =
      call.kind === "subscription" &&
      !(response instanceof Error) &&
      response.type === "ok" &&
      typeof eventId === "string" &&
      EVENT_ID_RE.test(eventId);
    if (eventId !== undefined && !tracked) {
      return fail(
        new RspcTransportError("invalid rspc IPC frame eventId"),
        call.kind === "subscription",
      );
    }
    if (response instanceof Error) {
      return fail(response, call.kind === "subscription" && response instanceof RspcTransportError);
    }
    if (call.kind === "query") {
      if (response.type === "done") return fail(new RspcTransportError("unexpected done"));
      const result = queryResult(response);
      stop();
      call.resolve(result);
    } else if (call.kind === "mutation") {
      if (response.type === "done") return fail(new RspcTransportError("unexpected done"));
      const result = mutationResult(response);
      stop();
      call.resolve(result);
    } else if (response.type === "done") {
      stop();
      notify(call.opts?.onComplete);
    } else {
      const onData = call.opts?.onData;
      if (onData) notify(() => onData(response.data));
      const onEventId = call.opts?.onEventId;
      if (!stopped && tracked && onEventId) notify(() => onEventId(eventId));
    }
  };

  // oxlint-disable-next-line unicorn/prefer-add-event-listener -- Tauri Channel is not a DOM EventTarget
  channel.onmessage = (raw) => {
    if (!queue) return handle(raw);
    if (queue.length >= MAX_PENDING_FRAMES)
      return fail(new RspcTransportError("rspc IPC startup buffer overflow"), true);
    queue.push(raw);
  };
  signal?.addEventListener("abort", onAbort, { once: true });
  if (call.kind === "mutation" && call.attempt) call.attempt.phase = "transport";
  invokeCommand(
    path,
    input,
    call.kind,
    channel,
    context,
    call.kind === "subscription" ? call.opts?.lastEventId : undefined,
  ).then(
    (raw) => {
      invoked = true;
      // Wait for registration so an early abort finds its task.
      if (abortRequested) return sendAbort(channel);
      if (stopped) return undefined;
      const error = startError(raw);
      if (error) return fail(error);
      if (call.kind !== "subscription" || !queue) return undefined;
      const pending = queue;
      queue = undefined;
      notify(call.opts?.onStarted);
      for (const frame of pending) {
        if (stopped) break;
        handle(frame);
      }
      return undefined;
    },
    (cause) => {
      if (!stopped)
        fail(new RspcTransportError("rspc tauri invoke failed", { cause }), false, true);
    },
  );
  return { unsubscribe: onAbort };
}

async function executeQuery(
  path: string,
  input: unknown,
  opts?: CallOptions & TransportCall,
): Promise<QueryResult> {
  const signal = opts?.signal;
  // CLIENT-07: reject with the caller's abort reason, never an RspcError.
  if (signal?.aborted) throw abortReason(signal);
  const unsupported = unsupportedOptions(opts);
  if (unsupported) throw unsupported;
  const context = await resolveIpcContext(opts?.context, signal);
  if (signal?.aborted) throw abortReason(signal);
  return new Promise((resolve, reject) => {
    dispatch(path, input, context, signal, { kind: "query", resolve, reject });
  });
}

async function executeMutation(
  path: string,
  input: unknown,
  opts: (MutationCallOptions & TransportCall) | undefined,
  attempt: WriteAttempt | undefined,
): Promise<MutationResult> {
  const signal = opts?.signal;
  if (attempt) attempt.phase = "local";
  // CLIENT-07: reject with the caller's abort reason, never an RspcError.
  if (signal?.aborted) {
    if (attempt) attempt.phase = "cancelled";
    throw abortReason(signal);
  }
  const unsupported = unsupportedOptions(opts);
  if (unsupported) throw unsupported;
  let context: Record<string, string> | undefined;
  if (opts?.context) {
    if (attempt) attempt.phase = "provider";
    try {
      context = await resolveIpcContext(opts.context, signal);
    } catch (err) {
      if (attempt && signal?.aborted && Object.is(err, abortReason(signal))) {
        attempt.phase = "cancelled";
      }
      throw err;
    }
    if (attempt) attempt.phase = "local";
  }
  if (signal?.aborted) {
    if (attempt) attempt.phase = "cancelled";
    throw abortReason(signal);
  }
  return new Promise((resolve, reject) => {
    dispatch(path, input, context, signal, { kind: "mutation", attempt, resolve, reject });
  });
}

function executeSubscription(
  path: string,
  input: unknown,
  opts?: TransportSubscriptionOptions,
): Unsubscribable {
  // CLIENT-07: an already-aborted signal receives no callbacks.
  if (opts?.signal?.aborted) return { unsubscribe() {} };
  const localError =
    unsupportedOptions(opts) ??
    (opts?.lastEventId !== undefined && !EVENT_ID_RE.test(opts.lastEventId)
      ? new RspcFrameworkError("BadInput", "invalid Last-Event-ID")
      : undefined);
  if (localError) {
    let cancelled = false;
    queueMicrotask(() => {
      if (cancelled || opts?.signal?.aborted) return;
      try {
        opts?.onError?.(localError);
      } catch (err) {
        reportCallbackError(err);
      }
    });
    return {
      unsubscribe() {
        cancelled = true;
      },
    };
  }

  if (!opts?.context) {
    return dispatch(path, input, undefined, opts?.signal, { kind: "subscription", opts });
  }

  let cancelled = false;
  let active: Unsubscribable | undefined;
  const signal = opts.signal;
  void resolveIpcContext(opts.context, signal).then(
    (context) => {
      if (cancelled || signal?.aborted) return undefined;
      active = dispatch(path, input, context, signal, { kind: "subscription", opts });
      return undefined;
    },
    (cause) => {
      if (cancelled || signal?.aborted) return;
      const err = isRspcError(cause)
        ? cause
        : new RspcTransportError("rspc subscription context failed", { cause });
      try {
        opts.onError?.(err);
      } catch (cbErr) {
        reportCallbackError(cbErr);
      }
    },
  );
  return {
    unsubscribe() {
      cancelled = true;
      active?.unsubscribe();
    },
  };
}

/** Protocol v3 over Tauri channels. Requires the matching Rust plugin.
 * HTTP headers, HTTP method overrides, and inline refreshes are unavailable.
 * Transport-neutral CallContext values and mutation hints are preserved.
 */
export function tauriTransport(): SubscriptionCapableTransport {
  const mutation: Transport["mutation"] = (path, input, opts) => {
    const attempt = mutationAttempt(opts, mutation);
    return executeMutation(path.join("."), input, opts, attempt);
  };
  return {
    async query(path, input, opts) {
      const res = await executeQuery(path.join("."), input, opts);
      if (res.unchanged) {
        throw new RspcTransportError(
          'rspc unexpected "unchanged" response on non-conditional call',
        );
      }
      return res.data;
    },
    queryFresh(path, input, opts) {
      return executeQuery(path.join("."), input, opts);
    },
    mutation,
    subscription(path, input, opts) {
      return executeSubscription(path.join("."), input, opts);
    },
  };
}
