/** @jsxImportSource solid-js */
import {
	type Client,
	type RspcError,
	createClient,
	httpTransport,
} from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import {
	QueryClient,
	QueryClientProvider,
	createMutation,
	createQuery,
} from "@tanstack/solid-query";
import type { Error as AppError, Procedures } from "../../bindings";

export const client = createClient<Procedures>({
	transport: httpTransport({ url: "http://localhost:4000/rspc" }),
});

export const utils = createTanstackQueryUtils(client);

function assert<T>(t: T) {}

// client
assert<Client<Procedures>>(client);

// createQuery
const { data, error } = createQuery(() => utils.newstuff.queryOptions());
assert<string | undefined>(data);
assert<RspcError<AppError> | null>(error);

const { data: data2, error: error2 } = createQuery(() =>
	utils.sendMsg.queryOptions({ input: "Hello!" }),
);
assert<string | undefined>(data2);
assert<RspcError<AppError> | null>(error2);

// createMutation
// The example router doesn't declare mutations, so build the mutation from the typed client.
// With a mutation procedure you would write
// `createMutation(() => utils.sendMsg.mutationOptions())`.
const { mutate, error: error3, data: data3 } = createMutation<
	string,
	RspcError<AppError>,
	string
>(() => ({
	mutationFn: (message: string) => client.sendMsg.query(message),
}));
mutate("Hello!");
assert<RspcError<AppError> | null>(error3);
assert<string | undefined>(data3);

// createSubscription
// The example router doesn't declare subscriptions. With a subscription procedure you would use
// `utils.pings.subscribe(null, { onData, onError, onStarted })` inside `createEffect`.

// Provider
const queryClient = new QueryClient();

function WithProvider() {
	return (
		<QueryClientProvider client={queryClient}>
			<h1>My App</h1>
		</QueryClientProvider>
	);
}
