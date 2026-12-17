import type { Procedure } from "@rspc/client";
import { createEffect, createMemo, createSignal, untrack } from "solid-js";

import {
  IDLE_STATE,
  runSubscription,
  type SubscribableUtils,
  type SubscribeOptions,
  type SubscriptionState,
  stateForHash,
  subscriptionHash,
  type TaggedSubscriptionState,
  UTILS_CLIENT,
} from "./subscription";
import type { ProcedureTypes, SubscribeArgs, SubscriptionProcedureUtils } from "./types";

export type { SubscriptionState, SubscriptionStatus } from "./subscription";

/**
 * Subscribe to a subscription procedure for the lifetime of the owning scope.
 *
 * ```tsx
 * const pings = createSubscription(utils.pings, () => ({ input: null }));
 * <p>{pings.status}: {pings.data}</p>
 * ```
 *
 * Pass a procedure accessor for a reactive client view.
 * `options` is tracked: return `skipToken` to disconnect, and the stream
 * reopens when the input or context IDs change. The stream closes when the
 * owner is disposed. Connection loss and Unavailable trigger backoff unless
 * `reconnect: false`. Normal completion and other failures are terminal by default.
 * The result's fields are reactive getters, so don't destructure them.
 */
export function createSubscription<P extends Procedure, B = unknown>(
  procedure: SubscriptionProcedureUtils<P, B> | (() => SubscriptionProcedureUtils<P, B>),
  options: () => SubscribeArgs<P, B>[0],
): SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]> {
  // Utils are callable proxies too. Only an accessor lacks the client symbol.
  const proc = createMemo(
    () =>
      (typeof procedure === "function" && !(procedure as unknown as SubscribableUtils)[UTILS_CLIENT]
        ? procedure()
        : procedure) as unknown as SubscribableUtils,
  );
  const root = createMemo(() => proc()[UTILS_CLIENT]);
  const [stored, setStored] = createSignal<TaggedSubscriptionState>({
    hash: null,
    client: undefined,
    state: IDLE_STATE,
  });

  // Memos compute on creation, so the first render (and SSR, where effects
  // don't run) already knows whether the stream is skipped.
  const opts = createMemo(() => options() as SubscribeOptions | symbol | undefined);
  // Equal hashes don't notify, so new options objects with the same identity
  // don't resubscribe.
  const hash = createMemo(() => subscriptionHash(proc(), opts() as SubscribeOptions | undefined));
  // Read per event so callbacks see the latest options without resubscribing.
  // `undefined` and `skipToken` read as `{}`, so no stale input carries over.
  const latest = (): SubscribeOptions => {
    const current = untrack(opts);
    return typeof current === "object" ? current : {};
  };

  // The compute half tracks the hash; the apply half opens the stream and
  // returns its cleanup, which runs before the next stream or on dispose.
  createEffect(
    () => ({ hash: hash(), client: root() }),
    ({ hash: current, client }) => {
      if (current === null) {
        setStored({ hash: null, client, state: IDLE_STATE });
        return;
      }
      // Once the options move to another stream, this one's events get no callbacks.
      return runSubscription(
        { subscribe: (options) => untrack(proc).subscribe(options) },
        () =>
          untrack(hash) === current && untrack(root) === client ? latest() : { reconnect: false },
        (state) => setStored({ hash: current, client, state }),
      );
    },
  );

  // Until the effect opens the stream, report `connecting` rather than `idle`.
  const state = () => stateForHash(stored(), hash(), root());

  return {
    get status() {
      return state().status;
    },
    get data() {
      return state().data;
    },
    get error() {
      return state().error;
    },
  } as SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]>;
}
