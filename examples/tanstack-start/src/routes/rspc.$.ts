import { createFileRoute } from "@tanstack/react-router";

import { BACKEND } from "../rspc";

/** Same-origin access for the browser. Bodies stream both ways, including subscriptions. */
function proxy({ request }: { request: Request }) {
  const { pathname, search } = new URL(request.url);
  return fetch(new Request(`${BACKEND}${pathname}${search}`, request));
}

export const Route = createFileRoute("/rspc/$")({
  server: { handlers: { GET: proxy, POST: proxy } },
});
