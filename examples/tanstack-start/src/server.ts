import handler, { createServerEntry } from "@tanstack/react-start/server-entry";

import { releaseClients, trackRequest } from "./clients";

// Start's own handler, plus an end: once the page is sent, or the visitor has left, the caches of the
// request are emptied. Without this a `gcTime` timer keeps every visitor's data in memory for minutes.
export default createServerEntry({
  fetch: (request) =>
    trackRequest(async (clients) => {
      const response = await handler.fetch(request);
      if (!response.body) {
        releaseClients(clients);
        return response;
      }
      const reader = response.body.getReader();
      const body = new ReadableStream<Uint8Array>({
        async pull(controller) {
          try {
            const { done, value } = await reader.read();
            if (!done) return controller.enqueue(value);
            controller.close();
          } catch (error) {
            controller.error(error);
          }
          releaseClients(clients);
        },
        async cancel(reason) {
          releaseClients(clients);
          await reader.cancel(reason);
        },
      });
      return new Response(body, response);
    }),
});
