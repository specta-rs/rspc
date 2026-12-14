import type { Client, Procedure, Procedures } from "@rspc/client";
import { hashKey } from "@tanstack/query-core";
import {
	createContext,
	createElement,
	type ReactElement,
	type ReactNode,
	useContext,
	useEffect,
	useInsertionEffect,
	useMemo,
	useRef,
	useState,
} from "react";
import { createTanstackQueryUtils } from "./index";
import { scopedKey } from "./scope";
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
import type {
	CreateTanstackQueryUtilsOptions,
	ProcedureTypes,
	SubscribeArgs,
	SubscriptionProcedureUtils,
	TanstackQueryUtils,
} from "./types";

export type { SubscriptionState, SubscriptionStatus } from "./subscription";

export interface RspcProviderProps<P extends Procedures>
	extends CreateTanstackQueryUtilsOptions {
	/** The `@rspc/client` instance scoped to this React subtree. */
	client: Client<P>;
	children: ReactNode;
}

export interface RspcContext<P extends Procedures> {
	/** React provider supplying `client` and its memoized TanStack Query utils to descendants. */
	RspcProvider: (props: RspcProviderProps<P>) => ReactElement;
	/** Read the memoized `TanstackQueryUtils<P>` from the nearest `<RspcProvider>`. */
	useRspc: () => TanstackQueryUtils<P>;
	/** Read the underlying `@rspc/client` `Client<P>` from the nearest `<RspcProvider>`. */
	useRspcClient: () => Client<P>;
}

interface InternalRspcContextValue<P extends Procedures> {
	client: Client<P>;
	utils: TanstackQueryUtils<P>;
}

/**
 * Create an SSR-safe React context (`RspcProvider`, `useRspc`, `useRspcClient`)
 * bound to your router's generated `Procedures` type.
 *
 * Each call creates an isolated React context with no module-level mutable state,
 * so concurrent SSR renders and multiple rspc routers can coexist safely.
 */
export function createRspcContext<P extends Procedures>(): RspcContext<P> {
	const Context = createContext<InternalRspcContextValue<P> | null>(null);
	Context.displayName = "RspcContext";

	// biome-ignore lint/correctness/noComponentHookFactories: createRspcContext is a module-level context factory called once per router.
	function RspcProvider({
		client,
		baseKey: root,
		scope,
		singleFlight,
		children,
	}: RspcProviderProps<P>): ReactElement {
		const baseKey = scopedKey(root, scope);
		const baseKeyHash = hashKey(baseKey);
		const policyKey =
			typeof singleFlight === "object" ? hashKey([singleFlight]) : singleFlight;
		// biome-ignore lint/correctness/useExhaustiveDependencies: compare inline keys and read limits by value.
		const value = useMemo<InternalRspcContextValue<P>>(
			() => ({
				client,
				utils: createTanstackQueryUtils(client, { baseKey, singleFlight }),
			}),
			[client, baseKeyHash, policyKey],
		);

		// Remount observers on account changes so placeholderData cannot carry
		// a previous account's value into the new render.
		return createElement(
			Context.Provider,
			{ value, key: JSON.stringify(scope) },
			children,
		);
	}
	RspcProvider.displayName = "RspcProvider";

	// biome-ignore lint/correctness/noComponentHookFactories: createRspcContext is a module-level context factory called once per router.
	function useRspc(): TanstackQueryUtils<P> {
		const ctx = useContext(Context);
		if (ctx === null) {
			throw new Error(
				"useRspc must be used within an <RspcProvider> created by createRspcContext()",
			);
		}
		return ctx.utils;
	}

	// biome-ignore lint/correctness/noComponentHookFactories: createRspcContext is a module-level context factory called once per router.
	function useRspcClient(): Client<P> {
		const ctx = useContext(Context);
		if (ctx === null) {
			throw new Error(
				"useRspcClient must be used within an <RspcProvider> created by createRspcContext()",
			);
		}
		return ctx.client;
	}

	return {
		RspcProvider,
		useRspc,
		useRspcClient,
	};
}

/**
 * Subscribe to a subscription procedure for the lifetime of a component.
 *
 * ```tsx
 * const pings = useSubscription(utils.pings, { input: null, onData: console.log });
 * pings.status; // "connecting" | "active" | "complete" | "error"
 * pings.data; // latest value
 * ```
 *
 * Pass `skipToken` to stay disconnected. The hook resubscribes when the input,
 * the context IDs or the client changes and closes the stream on unmount. A
 * stream that completed or errored stays closed until one of those changes,
 * or `skipToken` is passed and then removed.
 * Callbacks always see the latest render without resubscribing.
 */
export function useSubscription<P extends Procedure>(
	procedure: SubscriptionProcedureUtils<P>,
	...args: SubscribeArgs<P>
): SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]> {
	const opts = args[0] as SubscribeOptions | symbol | undefined;
	const proc = procedure as unknown as SubscribableUtils;
	const hash = subscriptionHash(proc, opts as SubscribeOptions | undefined);
	// The hash doesn't cover the client, so a new client in <RspcProvider> reopens the stream too.
	const client = proc[UTILS_CLIENT];

	// The utils proxy is a new object on every access, so read it through a ref.
	// Update it on commit so a discarded concurrent render can't leave its callbacks behind.
	// Insertion effects run before the effect below, so a new stream sees this render's options.
	const latest = useRef({ proc, opts, hash, client });
	useInsertionEffect(() => {
		latest.current = { proc, opts, hash, client };
	});

	const [stored, setStored] = useState<TaggedSubscriptionState>({
		hash: null,
		client,
		state: IDLE_STATE,
	});

	// `hash` and `client` identify the stream; everything else is read through `latest`.
	useEffect(() => {
		if (hash === null) {
			setStored({ hash: null, client, state: IDLE_STATE });
			return;
		}
		return runSubscription(
			latest.current.proc,
			() => {
				// A commit for a new input lands before this effect's cleanup closes the old
				// stream. Don't hand the old stream's events to the new render's callbacks.
				const current = latest.current;
				if (current.hash !== hash || current.client !== client) return {};
				return (current.opts ?? {}) as SubscribeOptions;
			},
			(state) => setStored({ hash, client, state }),
		);
	}, [hash, client]);

	// Until the effect runs for a new stream, `stored` still holds the old stream's state.
	return stateForHash(stored, hash, client) as SubscriptionState<
		ProcedureTypes<P>["output"],
		ProcedureTypes<P>["error"]
	>;
}
