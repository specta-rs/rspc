import { createFileRoute } from "@tanstack/react-router";

import { openQueries } from "../clients";

/** How many queries of other requests are still cached on the server. */
export const Route = createFileRoute("/health")({
  server: { handlers: { GET: () => Response.json({ openQueries: openQueries() }) } },
});
