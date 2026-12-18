import { createClient, type HttpTransportOptions, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { QueryClient } from "@tanstack/react-query";

import type { Procedures } from "./bindings";

export function createRspcClient(options: HttpTransportOptions) {
  return createClient<Procedures>({
    transport: httpTransport({ ...options, subscriptions: subscriptions() }),
  });
}

export function makeQueryClient() {
  return new QueryClient({
    defaultOptions: { queries: { staleTime: 30_000, retry: false } },
  });
}

export function baseKey(account: string) {
  return ["demo", account];
}
