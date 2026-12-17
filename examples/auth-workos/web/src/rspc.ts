import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";

import { rpc, type Procedures } from "./bindings";

export function createWorkOsRspc(url = "http://127.0.0.1:4002/rspc") {
  const client = createClient<Procedures>({
    ...rpc,
    transport: httpTransport({ url }),
  });
  const rspc = createTanstackQueryUtils(client);
  return { client, rspc };
}
