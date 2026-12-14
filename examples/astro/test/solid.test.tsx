/** @jsxImportSource solid-js */
import {
	type Client,
	type RspcError,
	createClient,
	httpTransport,
} from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import {
	createSubscription,
	type SubscriptionStatus,
} from "@rspc/tanstack-query/solid";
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
const {
	mutate,
	error: error3,
	data: data3,
} = createMutation(() => utils.setMessage.mutationOptions());
mutate({ input: "Hello!" });
assert<RspcError<AppError> | null>(error3);
assert<string | undefined>(data3);

// createSubscription
const pings = createSubscription(utils.pings, () => ({ input: 5 }));
assert<number | undefined>(pings.data);
assert<RspcError<AppError> | undefined>(pings.error);
assert<SubscriptionStatus>(pings.status);

// Provider
const queryClient = new QueryClient();

function WithProvider() {
	return (
		<QueryClientProvider client={queryClient}>
			<h1>My App</h1>
		</QueryClientProvider>
	);
}
