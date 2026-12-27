import { QueryClient } from "@tanstack/react-query";
import { createRouter } from "@tanstack/react-router";
import { setupRouterSsrQueryIntegration } from "@tanstack/react-router-ssr-query";
import { createIsomorphicFn } from "@tanstack/react-start";

import { ownClient } from "./clients";
import { routeTree } from "./routeTree.gen";
import { createRspc } from "./rspc";

// The server entry clears the client when the response is sent.
const register = createIsomorphicFn()
  .server(ownClient)
  .client(() => {});

// Start calls this once per request on the server and once in the browser. Creating both clients
// here is what keeps visitors apart: nothing that holds data lives at module level.
export function getRouter() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { staleTime: 30_000, retry: false } },
  });
  register(queryClient);
  const router = createRouter({ routeTree, context: { queryClient, rspc: createRspc() } });
  // Streams what loaders and suspense queries fetched into the browser's cache.
  setupRouterSsrQueryIntegration({ router, queryClient });
  return router;
}

declare module "@tanstack/react-router" {
  interface Register {
    router: ReturnType<typeof getRouter>;
  }
}
