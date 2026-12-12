import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { QueryClient } from "@tanstack/react-query";

// Export from Rust. Run `cargo run -p example-axum` to start the server and export it!
import type { Procedures } from "../../bindings";

export const transport = httpTransport({ url: "http://localhost:4000/rspc" });

export const client = createClient<Procedures>({
	transport,
});

export const queryClient = new QueryClient({
	defaultOptions: {
		queries: {
			retry: false, // If you want to retry when requests fail, remove this.
		},
	},
});

// Per-procedure TanStack Query helpers, for example `utils.sendMsg.queryOptions("Hello!")`.
export const utils = createTanstackQueryUtils(client);
