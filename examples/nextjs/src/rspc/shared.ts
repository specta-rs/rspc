import {
	createClient,
	type HttpTransportOptions,
	httpTransport,
} from "@rspc/client";
import { QueryClient } from "@tanstack/react-query";

// Export from Rust. Run `cargo run -p example-axum` to start the server and export it!
import type { Procedures } from "../../../bindings";

export const RSPC_URL =
	process.env.NEXT_PUBLIC_RSPC_URL ?? "http://localhost:4000/rspc";

export function createRspcTransport(options?: {
	headers?: HttpTransportOptions["headers"];
}) {
	return httpTransport({
		url: RSPC_URL,
		...(options?.headers !== undefined ? { headers: options.headers } : {}),
	});
}

export function createRspcClient(options?: {
	headers?: HttpTransportOptions["headers"];
}) {
	return createClient<Procedures>({
		transport: createRspcTransport(options),
	});
}

export function makeQueryClient() {
	return new QueryClient({
		defaultOptions: {
			queries: {
				// Avoid immediate client-side refetches right after RSC hydration.
				staleTime: 30_000,
				retry: false, // Remove this if you want automatic retries on failure.
			},
		},
	});
}
