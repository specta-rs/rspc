import type { RspcError, SubscriptionObserver, Unsubscribable } from "@rspc/client";
import { hashKey, type SkipToken, skipToken } from "@tanstack/query-core";

/**
 * - `idle`: skipped with `skipToken` or waiting on idle context, nothing is connected.
 * - `connecting`: the request is open but the server has not started the stream.
 * - `active`: the stream started; `data` holds the latest value once one arrives.
 * - `complete`: the server ended the stream. `data` keeps the last value.
 * - `error`: the stream failed. `data` keeps the last value received before the error.
 */
export type SubscriptionStatus = "idle" | "connecting" | "active" | "complete" | "error";

export interface SubscriptionState<TData, TError> {
  status: SubscriptionStatus;
  /** The most recent value from the stream. */
  data: TData | undefined;
  error: TError | undefined;
}

export const IDLE_STATE: SubscriptionState<never, never> = /* @__PURE__ */ Object.freeze({
  status: "idle",
  data: undefined,
  error: undefined,
});

/**
 * State tagged with the subscription it came from, so a hook can tell when the
 * stored state belongs to an earlier input.
 */
export interface TaggedSubscriptionState {
  hash: string | null;
  client: unknown;
  state: SubscriptionState<unknown, unknown>;
}

const CONNECTING_STATE: SubscriptionState<never, never> = /* @__PURE__ */ Object.freeze({
  status: "connecting",
  data: undefined,
  error: undefined,
});

/**
 * The state to render for `hash` on `client`. If `stored` came from another
 * subscription (the input or client changed, or `skipToken` was passed, and the
 * effect hasn't run yet), report a fresh state instead of the previous stream's data.
 */
export function stateForHash(
  stored: TaggedSubscriptionState,
  hash: string | null,
  client: unknown,
): SubscriptionState<unknown, unknown> {
  if (stored.hash === hash && stored.client === client) return stored.state;
  return hash === null ? IDLE_STATE : CONNECTING_STATE;
}

type StreamError = RspcError<unknown, unknown>;
export type ReconnectResult =
  | number
  | false
  | {
      delay: number;
      /** Override the resume event ID for the next attempt (`null` clears it to start fresh). */
      lastEventId?: string | null | undefined;
    };
export type Reconnect<E> = false | ((attempt: number, error: E | null) => ReconnectResult);

export type SubscribeOptions = Partial<SubscriptionObserver<unknown, unknown, unknown>> & {
  reconnect?: Reconnect<StreamError>;
  lastEventId?: string | undefined;
  onEventId?: ((id: string) => void) | undefined;
  input?: unknown;
  [key: string]: unknown;
};

/**
 * Reads the root `@rspc/client` instance shared by sibling views. `Symbol.for` keeps it
 * the same symbol across the separately bundled entry points.
 */
export const UTILS_CLIENT: unique symbol = Symbol.for("@rspc/tanstack-query/client");

/** The parts of a subscription procedure's utils the hooks use. */
export interface SubscribableUtils {
  readonly [UTILS_CLIENT]?: unknown;
  subscribe(opts: SubscribeOptions): Unsubscribable;
  subscriptionKey(opts: { input?: unknown }): unknown;
}

export function isSkipToken(value: unknown): value is SkipToken {
  // Recognise both the local `skipToken` and a `skipToken` symbol imported from
  // another ESM/CJS copy of `@tanstack/query-core`.
  return value === skipToken || typeof value === "symbol";
}

/** Stable identity for the subscription, or `null` when skipped or idle on context. Changes resubscribe. */
export function subscriptionHash(
  procedure: SubscribableUtils,
  opts: SubscribeOptions | SkipToken | undefined,
): string | null {
  if (isSkipToken(opts)) return null;
  const key = procedure.subscriptionKey({ input: opts?.input }) as readonly unknown[];
  if ((key.at(-1) as { skipped?: boolean } | undefined)?.skipped) return null;
  return hashKey(key);
}

/** Keep callback exceptions out of the transport, which would close the stream. */
function call<A extends unknown[], R>(
  fn: ((...args: A) => R) | undefined,
  ...args: A
): R | undefined {
  try {
    return fn?.(...args);
  } catch (err) {
    const reporter = globalThis.reportError;
    if (typeof reporter === "function") reporter(err);
    else console.error("rspc: subscription callback threw an error", err);
  }
}

function defaultReconnect(attempt: number, error: StreamError | null) {
  if (
    !(error?.kind === "transport" && error.reconnectable) &&
    !(error?.kind === "framework" && error.code === "Unavailable")
  )
    return false;

  // Leave room for jitter even at the 30-second ceiling.
  const delay = Math.min(1_000 * 2 ** attempt, 25_000);
  return Math.round(delay * (1 + Math.random() * 0.2));
}

const HEALTHY_RESET_MS = 30_000;

/**
 * Open a subscription and report each state change to `setState`.
 * `getOptions` is read on every event so callers can pass the latest callbacks
 * without resubscribing. A callback that throws is reported and the stream
 * keeps running. Returns a function that closes the subscription.
 */
export function runSubscription(
  procedure: Pick<SubscribableUtils, "subscribe">,
  getOptions: () => SubscribeOptions,
  setState: (state: SubscriptionState<unknown, unknown>) => void,
): () => void {
  let disposed = false;
  let attempt = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let sub: Unsubscribable | undefined;
  // Resume cursor of this logical subscription: undefined until an event ID is committed (the
  // caller's `lastEventId` seeds those attempts), null once a reconnect policy cleared it.
  let cursor: string | null | undefined;
  let state: SubscriptionState<unknown, unknown> = CONNECTING_STATE;
  const update = (next: Partial<SubscriptionState<unknown, unknown>>) => {
    state = { ...state, ...next };
    setState(state);
  };

  function connect(customRetry = false) {
    if (disposed) return;
    timer = undefined;
    // A hook owns cancellation. Keep its reconnect policy out of the transport.
    const { signal: _signal, reconnect, lastEventId: seed, ...options } = getOptions();
    // A new render may have disabled reconnects or switched keys before cleanup.
    if (attempt > 0 && (reconnect === false || (customRetry && !reconnect))) return;
    update({ status: "connecting", error: undefined });
    let ended = false;
    let activeSince: number | undefined;
    // An event ID is committed only when `onData` returned for its item.
    let dataDelivered = true;
    function finish(error: StreamError | null) {
      if (disposed || ended) return;
      ended = true;
      if (activeSince !== undefined && Date.now() - activeSince >= HEALTHY_RESET_MS) {
        attempt = 0;
      }
      if (error === null) {
        update({ status: "complete" });
        call(getOptions().onComplete);
      } else {
        update({ status: "error", error });
        call(getOptions().onError, error);
      }
      const { reconnect: latestReconnect } = getOptions();
      if (latestReconnect === false || disposed) return;
      const decision = call(latestReconnect ?? defaultReconnect, attempt++, error);
      if (disposed) return;
      const { delay, lastEventId } =
        typeof decision === "object" && decision !== null ? decision : { delay: decision };
      if (typeof delay !== "number" || !Number.isFinite(delay) || delay < 0) return;
      if (lastEventId !== undefined) cursor = lastEventId;
      timer = setTimeout(
        () => connect(latestReconnect !== undefined),
        Math.min(delay, 2_147_483_647),
      );
    }
    const lastEventId = cursor === undefined ? seed : (cursor ?? undefined);
    const current = procedure.subscribe({
      ...options,
      ...(lastEventId !== undefined ? { lastEventId } : {}),
      onStarted() {
        if (disposed || ended) return;
        activeSince ??= Date.now();
        update({ status: "active" });
        call(getOptions().onStarted);
      },
      onData(value) {
        if (disposed || ended) return;
        activeSince ??= Date.now();
        dataDelivered = false;
        update({ status: "active", data: value });
        const onData = getOptions().onData;
        call(() => {
          onData?.(value);
          dataDelivered = true;
        });
      },
      onEventId(id) {
        if (disposed || ended || !dataDelivered) return;
        cursor = id;
        call(getOptions().onEventId, id);
      },
      onError: finish,
      onComplete: () => finish(null),
    });
    // A synchronous callback during a retry can dispose the owner before
    // subscribe returns its handle.
    if (disposed) current.unsubscribe();
    else sub = current;
  }

  connect();
  return () => {
    disposed = true;
    clearTimeout(timer);
    sub?.unsubscribe();
  };
}
