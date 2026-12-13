/** @jsxImportSource solid-js */

import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import {
	QueryClient,
	QueryClientProvider,
	createMutation,
	createQuery,
} from "@tanstack/solid-query";

// Export from Rust. Run `cargo run -p example-axum` to start server and export it!
import type { Procedures } from "../../../bindings";

const queryClient = new QueryClient();

const client = createClient<Procedures>({
	transport: httpTransport({ url: "http://localhost:4000/rspc" }),
});

const utils = createTanstackQueryUtils(client);

function Example() {
	const echo = createQuery(() =>
		utils.sendMsg.queryOptions({ input: "Hello From SolidJS!" }),
	);
	// The example router doesn't declare any mutation procedures, so call the query directly.
	// For a mutation procedure you would write:
	//   const sendMsg = createMutation(() => utils.sendMsg.mutationOptions());
	const sendMsg = createMutation(() => ({
		mutationFn: (message: string) => client.sendMsg.query(message),
	}));

	return (
		<div style="background-color: rgba(255, 105, 97, .5);">
			<h1>SolidJS</h1>
			<p>{echo.data}</p>
			<button
				onClick={() => sendMsg.mutate("Sending")}
				disabled={sendMsg.isPending}
			>
				Send Msg!
			</button>
			{/* TODO: Finish SolidJS example */}
		</div>
	);
}

function App() {
	return (
		<QueryClientProvider client={queryClient}>
			<Example />
		</QueryClientProvider>
	);
}

export default App;
