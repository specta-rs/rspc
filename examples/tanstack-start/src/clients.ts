import { AsyncLocalStorage } from "node:async_hooks";

import type { QueryClient } from "@tanstack/react-query";

type Clients = Set<QueryClient>;
const current = new AsyncLocalStorage<Clients>();
/** Requests whose response is still being sent. */
const open = new Set<Clients>();

/** Run one request. Clients created meanwhile belong to it. */
export async function trackRequest(run: (clients: Clients) => Promise<Response>) {
  const clients: Clients = new Set();
  open.add(clients);
  try {
    return await current.run(clients, () => run(clients));
  } catch (error) {
    releaseClients(clients);
    throw error;
  }
}

export function releaseClients(clients: Clients) {
  for (const client of clients) client.clear();
  open.delete(clients);
}

export const ownClient = (client: QueryClient) => current.getStore()?.add(client);

/** What is still in memory, for `verify.mjs`. */
export function openQueries() {
  let count = 0;
  for (const clients of open) {
    for (const client of clients) count += client.getQueryCache().getAll().length;
  }
  return count;
}
