import type { Client, Procedures } from "@rspc/client";
import { hashKey } from "@tanstack/query-core";
import {
	createContext,
	createElement,
	type ReactElement,
	type ReactNode,
	useContext,
	useMemo,
} from "react";
import { createTanstackQueryUtils } from "./index";
import type {
	CreateTanstackQueryUtilsOptions,
	TanstackQueryUtils,
} from "./types";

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
		baseKey,
		children,
	}: RspcProviderProps<P>): ReactElement {
		const baseKeyHash = baseKey !== undefined ? hashKey(baseKey) : undefined;
		// biome-ignore lint/correctness/useExhaustiveDependencies: baseKeyHash is the deterministic value hash of baseKey so inline array literals stay referentially stable.
		const value = useMemo<InternalRspcContextValue<P>>(
			() => ({
				client,
				utils: createTanstackQueryUtils(
					client,
					baseKey !== undefined ? { baseKey } : undefined,
				),
			}),
			[client, baseKeyHash],
		);

		return createElement(Context.Provider, { value }, children);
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
