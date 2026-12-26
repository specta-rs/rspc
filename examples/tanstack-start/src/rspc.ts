import { createClient, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { optimistic } from "@rspc/tanstack-query/optimistic";
import { createIsomorphicFn } from "@tanstack/react-start";
import { getRequestHeader } from "@tanstack/react-start/server";

// The backend is shared with the Next.js example, and so are its generated bindings.
import type { Procedures } from "../../nextjs/src/rspc/bindings";

export const BACKEND = "http://127.0.0.1:4011";

// Rendering on the server calls the Rust backend directly, on behalf of the visitor. The browser
// goes through the same-origin route in `routes/rspc.$.ts`, which carries the cookie by itself.
const transport = createIsomorphicFn()
  .server(() =>
    httpTransport({
      url: `${BACKEND}/rspc`,
      subscriptions: subscriptions(),
      // Read per call, so a client can never keep the cookie of another request.
      headers: () => ({ cookie: getRequestHeader("cookie") ?? "" }),
    }),
  )
  .client(() => httpTransport({ url: "/rspc", subscriptions: subscriptions() }));

export const createRspc = () =>
  createTanstackQueryUtils(createClient<Procedures>({ transport: transport() }), {
    optimistic: optimistic(),
  });
export type Rspc = ReturnType<typeof createRspc>;
