import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";

import { rpc, type Procedures } from "./bindings";

export function createClerkRspc(url = "http://127.0.0.1:4001/rspc") {
  const client = createClient<Procedures>({
    ...rpc,
    transport: httpTransport({ url }),
  });
  const rspc = createTanstackQueryUtils(client, { singleFlight: true });
  return { client, rspc };
}
