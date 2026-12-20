import {
  type CallOptions,
  decodeEnvelope,
  type MutationResult,
  mutationResult,
  type ProcedureKind,
  type QueryResult,
  queryResult,
  type RspcError,
  RspcFrameworkError,
  RspcTransportError,
  reportCallbackError,
  type SubscriptionCapableTransport,
  type SubscriptionOptions,
  type Unsubscribable,
} from "@rspc/client";
import { Channel, invoke } from "@tauri-apps/api/core";

const COMMAND = "plugin:rspc|handle_rpc";
const EVENT_ID_RE = /^[A-Za-z0-9._~:+/=-]{1,1024}$/;
type WireResponse = { status: number; eventId?: string; envelope: unknown };
type StreamOptions = SubscriptionOptions<unknown, unknown, unknown>;
type IpcCall =
  | {
      kind: "query";
      resolve: (value: QueryResult) => void;
      reject: (reason: unknown) => void;
    }
  | {
      kind: "mutation";
      resolve: (value: MutationResult) => void;
      reject: (reason: unknown) => void;
    }
  | { kind: "subscription"; opts: StreamOptions | undefined };

async function invokeCommand(
  path: string,
  input: unknown,
  kind: ProcedureKind,
  channel: Channel<WireResponse>,
  lastEventId?: string,
) {
  const req = {
    method: "requestV3",
    params: {
      path,
      input: input ?? null,
      kind,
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

function unsupportedOptions(opts?: CallOptions) {
  if (opts?.headers !== undefined || (opts?.context && Object.keys(opts.context).length)) {
    return new RspcFrameworkError("ContextHeader", "Tauri IPC cannot send HTTP headers", 0);
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseResponse(raw: unknown, stream: boolean) {
  if (
    !isRecord(raw) ||
    typeof raw.status !== "number" ||
    !Number.isInteger(raw.status) ||
    raw.status < 100 ||
    raw.status > 599
  )
    return new RspcTransportError("invalid rspc IPC frame");
  return decodeEnvelope(raw.envelope, raw.status, stream);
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
  const fail = (err: RspcError<unknown, unknown>, cancel = false) => {
    if (stopped) return;
    stop(cancel);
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
  invokeCommand(
    path,
    input,
    call.kind,
    channel,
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
      if (!stopped) fail(new RspcTransportError("rspc tauri invoke failed", { cause }));
    },
  );
  return { unsubscribe: onAbort };
}

function executeQuery(path: string, input: unknown, opts?: CallOptions): Promise<QueryResult> {
  const signal = opts?.signal;
  // CLIENT-07: reject with the caller's abort reason, never an RspcError.
  if (signal?.aborted) return Promise.reject(abortReason(signal));
  const unsupported = unsupportedOptions(opts);
  if (unsupported) return Promise.reject(unsupported);
  return new Promise((resolve, reject) => {
    dispatch(path, input, signal, { kind: "query", resolve, reject });
  });
}

function executeMutation(
  path: string,
  input: unknown,
  opts?: CallOptions,
): Promise<MutationResult> {
  const signal = opts?.signal;
  // CLIENT-07: reject with the caller's abort reason, never an RspcError.
  if (signal?.aborted) return Promise.reject(abortReason(signal));
  const unsupported = unsupportedOptions(opts);
  if (unsupported) return Promise.reject(unsupported);
  return new Promise((resolve, reject) => {
    dispatch(path, input, signal, { kind: "mutation", resolve, reject });
  });
}

function executeSubscription(path: string, input: unknown, opts?: StreamOptions): Unsubscribable {
  // CLIENT-07: an already-aborted signal receives no callbacks.
  if (opts?.signal?.aborted) return { unsubscribe() {} };
  const localError =
    unsupportedOptions(opts) ??
    (opts?.lastEventId !== undefined && !EVENT_ID_RE.test(opts.lastEventId)
      ? new RspcFrameworkError("BadInput", "invalid Last-Event-ID", 0)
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

  return dispatch(path, input, opts?.signal, { kind: "subscription", opts });
}

/** Protocol v3 over Tauri channels. Requires the matching Rust plugin.
 * HTTP headers and inline refreshes are unavailable. Mutation hints are preserved.
 */
export function tauriTransport(): SubscriptionCapableTransport {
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
    mutation(path, input, opts) {
      return executeMutation(path.join("."), input, opts);
    },
    subscription(path, input, opts) {
      return executeSubscription(path.join("."), input, opts);
    },
  };
}
