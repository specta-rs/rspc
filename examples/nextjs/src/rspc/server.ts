import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { cookies } from "next/headers";
import { cache } from "react";

import { baseKey, createRspcClient, makeQueryClient } from "./shared";

// Let Next handle request-time rendering before entering transport or query error handling.
export const getAccount = cache(async () => {
  const value = (await cookies()).get("demo")?.value;
  return value === "blue" || value === "green" ? value : null;
});

export const getServerRpc = cache(async () => {
  const account = await getAccount();
  if (!account) return null;
  const client = createRspcClient({
    url: "http://127.0.0.1:4011/rspc",
    headers: { cookie: `demo=${account}` },
    fetch: (url, init) => fetch(url, { ...init, cache: "no-store" }),
  });
  return {
    cache: makeQueryClient(),
    rpc: createTanstackQueryUtils(client, { baseKey: baseKey(account) }),
  };
});
