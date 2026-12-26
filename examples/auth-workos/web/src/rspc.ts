import { createClient, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { freshness } from "@rspc/tanstack-query/freshness";

import { rpc, type Procedures } from "./bindings";

export function createWorkOsRspc(url = "http://127.0.0.1:4002/rspc") {
  const client = createClient<Procedures>({
    ...rpc,
    transport: httpTransport({ url, subscriptions: subscriptions() }),
  });
  const rspc = createTanstackQueryUtils(client, {
    freshness: freshness({ singleFlight: true }),
  });
  return { client, rspc };
}
