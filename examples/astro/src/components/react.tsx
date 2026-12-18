import { createClient, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { useSubscription } from "@rspc/tanstack-query/react";
import { QueryClient, QueryClientProvider, useMutation, useQuery } from "@tanstack/react-query";
import React, { useState } from "react";

// Export from Rust. Run `cargo run -p example-axum` to start server and export it!
import type { Procedures } from "../../../bindings";

const queryClient = new QueryClient();

const transport = httpTransport({
  url: "http://localhost:4000/rspc",
  subscriptions: subscriptions(),
  // Include cookies for cross-origin requests:
  //   credentials: "include",
});

const client = createClient<Procedures>({ transport });

export const utils = createTanstackQueryUtils(client);

function Example({ name }: { name: string }) {
  const [pingCount, setPingCount] = useState(10);
  const { data: version } = useQuery(utils.newstuff.queryOptions());
  const { data: cached } = useQuery(utils.cached.queryOptions());
  const { data: echo } = useQuery(utils.sendMsg.queryOptions({ input: "Hello From Frontend!" }));
  const { error } = useQuery(
    utils.validator.queryOptions({
      input: { mail: "not-an-email" },
      retry: false,
    }),
  );
  const { mutate, isPending } = useMutation(utils.setMessage.mutationOptions());

  return (
    <div
      style={{
        border: "black 1px solid",
      }}
    >
      <h1>{name}</h1>
      <p>Using rspc version: {version}</p>
      <p>Echo response: {echo}</p>
      <p>Error returned: {error?.message}</p>
      <p>Cached query: {cached}</p>
      <ExampleSubscription count={pingCount} />
      <button onClick={() => setPingCount((c) => c + 1)}>Restart with {pingCount + 1} pings</button>
      <button onClick={() => mutate({ input: "Hello!" })} disabled={isPending}>
        Send Msg!
      </button>
    </div>
  );
}

function ExampleSubscription({ count }: { count: number }) {
  const [i, setI] = useState(0);
  // Changing the input (`count`) resubscribes. Unmounting closes the stream.
  const pings = useSubscription(utils.pings, {
    input: count,
    onData: () => setI((n) => n + 1),
  });

  return (
    <p>
      Pings received: {i} ({pings.status}, latest {pings.data ?? "none"})
    </p>
  );
}

export default function App() {
  return (
    <React.StrictMode>
      <div
        style={{
          backgroundColor: "rgba(50, 205, 50, .5)",
        }}
      >
        <h1>React</h1>
        <QueryClientProvider client={queryClient}>
          <Example name="HTTP Transport" />
        </QueryClientProvider>
      </div>
    </React.StrictMode>
  );
}
