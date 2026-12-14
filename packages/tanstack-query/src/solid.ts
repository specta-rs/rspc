import type { Procedure } from "@rspc/client";
import {
	createEffect,
	createMemo,
	createSignal,
	onCleanup,
	untrack,
} from "solid-js";
import {
	IDLE_STATE,
	runSubscription,
	type SubscribableUtils,
	type SubscribeOptions,
	type SubscriptionState,
	stateForHash,
	subscriptionHash,
	type TaggedSubscriptionState,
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
	const [stored, setStored] = createSignal<TaggedSubscriptionState>({
		hash: null,
		client: undefined,
		state: IDLE_STATE,
	});

	let latest: SubscribeOptions = {};

	// A memo computes on creation, so the first render (and SSR, where effects
	// don't run) already knows whether the stream is skipped. Equal hashes don't
	// notify, so new options objects with the same identity don't resubscribe.
	const hash = createMemo(() => {
		const opts = options() as SubscribeOptions | symbol | undefined;
		// Reset on `undefined` too, or the next stream would reuse the previous input.
		latest = typeof opts === "object" ? opts : {};
		return subscriptionHash(proc, opts as SubscribeOptions | undefined);
	});

	createEffect(() => {
		const current = hash();
		if (current === null) {
			setStored({ hash: null, client: undefined, state: IDLE_STATE });
			return;
		}
		const stop = untrack(() =>
			runSubscription(
				proc,
				() => latest,
				(state) => setStored({ hash: current, client: undefined, state }),
			),
		);
		onCleanup(stop);
	});

	// Until the effect opens the stream, report `connecting` rather than `idle`.
	const state = () => stateForHash(stored(), hash(), undefined);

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
