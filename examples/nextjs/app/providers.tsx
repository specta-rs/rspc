"use client";

import { type QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { type ReactNode, useState } from "react";
import { RspcProvider } from "../src/rspc/client";
import { createRspcClient, makeQueryClient } from "../src/rspc/shared";

let browserQueryClient: QueryClient | undefined;

function getBrowserQueryClient(): QueryClient {
	if (typeof window === "undefined") {
		// Server: always create a fresh QueryClient so concurrent SSR renders stay isolated.
		return makeQueryClient();
	}
	// Browser: reuse a single QueryClient across Suspense boundaries and navigations.
	if (!browserQueryClient) {
		browserQueryClient = makeQueryClient();
	}
	return browserQueryClient;
}

export function Providers({ children }: { children: ReactNode }) {
	const queryClient = getBrowserQueryClient();
	const [client] = useState(() => createRspcClient());

	return (
		<QueryClientProvider client={queryClient}>
			<RspcProvider client={client}>{children}</RspcProvider>
		</QueryClientProvider>
	);
}
