import { dehydrate, HydrationBoundary } from "@tanstack/react-query";

import { getServerRpc } from "../../src/rspc/server";
import { PrefetchedView } from "./prefetched-view";

export default async function RscPrefetchPage() {
  const server = await getServerRpc();
  if (!server) return null;
  // Surface unexpected failures to the route error boundary.
  await server.cache.fetchQuery(server.rpc.counter.queryOptions());
  return (
    <main>
      <h1>Hydrated counter</h1>
      <HydrationBoundary state={dehydrate(server.cache)}>
        <PrefetchedView />
      </HydrationBoundary>
    </main>
  );
}
