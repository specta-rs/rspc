import type { Procedure } from "@rspc/client";
import { createEffect, createSignal, onCleanup, untrack } from "solid-js";
import {
	IDLE_STATE,
	runSubscription,
	type SubscribableUtils,
	type SubscribeOptions,
	type SubscriptionState,
	subscriptionHash,
} from "./subscription";
import type {
	ProcedureTypes,
	SubscribeArgs,
	SubscriptionProcedureUtils,
} from "./types";

export type { SubscriptionState, SubscriptionStatus } from "./subscription";

/**
 * Subscribe to a subscription procedure for the lifetime of the owning scope.
 *
 * ```tsx
 * const pings = createSubscription(utils.pings, () => ({ input: null }));
 * <p>{pings.status}: {pings.data}</p>
 * ```
 *
 * `options` is tracked: return `skipToken` to disconnect, and the stream
 * reopens when the input or context IDs change. The stream closes when the
 * owner is disposed. The result's fields are reactive getters, so don't
 * destructure them.
 */
export function createSubscription<P extends Procedure>(
	procedure: SubscriptionProcedureUtils<P>,
	options: () => SubscribeArgs<P>[0],
): SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]> {
	const proc = procedure as unknown as SubscribableUtils;
	const [state, setState] =
		createSignal<SubscriptionState<unknown, unknown>>(IDLE_STATE);

	let latest: SubscribeOptions = {};

	// Resubscribe only when the identity changes, not on every new options object.
	const [hash, setHash] = createSignal<string | null>(null);
	createEffect(() => {
		const opts = options() as SubscribeOptions | symbol | undefined;
		if (typeof opts === "object") latest = opts;
		setHash(subscriptionHash(proc, opts as SubscribeOptions | undefined));
	});

	createEffect(() => {
		if (hash() === null) {
			setState(IDLE_STATE);
			return;
		}
		const stop = untrack(() => runSubscription(proc, () => latest, setState));
		onCleanup(stop);
	});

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
	} as SubscriptionState<
		ProcedureTypes<P>["output"],
		ProcedureTypes<P>["error"]
	>;
}
