/** @jsxImportSource @solidjs/web */

import { createClient, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { createTanstackQueryUtils, type inferOutput } from "@rspc/tanstack-query";
import { createSubscription } from "@rspc/tanstack-query/solid";
import {
  QueryClient,
  QueryClientProvider,
  useMutation,
  useQuery,
  skipToken,
  useQueryClient,
} from "@tanstack/solid-query";
import { createSignal, Show } from "solid-js";

// Export from Rust. Run `cargo run -p example-axum` to start server and export it!
import type { Procedures } from "../../../bindings";

const queryClient = new QueryClient({
  defaultOptions: { queries: { retry: false } },
});

const client = createClient<Procedures>({
  transport: httpTransport({
    url: "http://localhost:4000/rspc",
    subscriptions: subscriptions(),
  }),
});

const utils = createTanstackQueryUtils(client);

// Types come straight from the utils, no need to reach into `Procedures`.
type Version = inferOutput<typeof utils.newstuff>;

const label = (v: Version | undefined) => v ?? "loading";

function Example() {
  const qc = useQueryClient();
  const version = useQuery(() => utils.newstuff.queryOptions());
  const echo = useQuery(() => utils.sendMsg.queryOptions({ input: "Hello From SolidJS!" }));
  const setMessage = useMutation(() => ({
    ...utils.setMessage.mutationOptions(),
    onSuccess: () => qc.invalidateQueries({ queryKey: utils.sendMsg.pathKey() }),
  }));

  const [listening, setListening] = createSignal(true);
  const pings = createSubscription(utils.pings, () =>
    listening() ? { input: 10, onData: (i) => console.log("ping", i) } : skipToken,
  );

  return (
    <div style="background-color: rgba(255, 105, 97, .5);">
      <h1>SolidJS</h1>
      <p>Using rspc version: {label(version.data)}</p>
      <p>Echo response: {echo.data}</p>
      <p>
        Pings ({pings.status}): {pings.data ?? "none yet"}
      </p>
      <Show when={pings.error}>{(error) => <p>Error: {error().message}</p>}</Show>
      <button onClick={() => setListening((l) => !l)}>
        {listening() ? "Stop" : "Start"} pings
      </button>
      <button
        onClick={() => setMessage.mutate({ input: "Sent from SolidJS" })}
        disabled={setMessage.isPending}
      >
        Set message
      </button>
      <Show when={setMessage.data}>{(data) => <p>Server got: {data()}</p>}</Show>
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
