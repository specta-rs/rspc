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
	useMutation,
	useQuery,
} from "@tanstack/react-query";
import type { Error as AppError, Procedures } from "../../bindings";

export const client = createClient<Procedures>({
	transport: httpTransport({ url: "http://localhost:4000/rspc" }),
});

export const utils = createTanstackQueryUtils(client);

function assert<T>(t: T) {}

// client
assert<Client<Procedures>>(client);

// useQuery
const { data, error } = useQuery(utils.newstuff.queryOptions());
assert<string | undefined>(data);
assert<RspcError<AppError> | null>(error);

const { data: data2, error: error2 } = useQuery(
	utils.sendMsg.queryOptions({ input: "Hello!" }),
);
assert<string | undefined>(data2);
assert<RspcError<AppError> | null>(error2);

// useMutation
// The example router doesn't declare mutations, so build the mutation from the typed client.
// With a mutation procedure you would write `useMutation(utils.sendMsg.mutationOptions())`.
const { mutate, error: error3, data: data3 } = useMutation<
	string,
	RspcError<AppError>,
	string
>({
	mutationFn: (message: string) => client.sendMsg.query(message),
});
mutate("Hello!");
assert<RspcError<AppError> | null>(error3);
assert<string | undefined>(data3);

// useSubscription
// The example router doesn't declare subscriptions. With a subscription procedure you would use
// `utils.pings.subscribe(null, { onData, onError, onStarted })` inside a `useEffect`.

// Provider
const queryClient = new QueryClient();

function WithProvider() {
	return (
		<QueryClientProvider client={queryClient}>
			<h1>My App</h1>
		</QueryClientProvider>
	);
}
