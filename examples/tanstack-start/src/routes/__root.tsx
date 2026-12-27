import type { QueryClient } from "@tanstack/react-query";
import { createRootRouteWithContext, HeadContent, Outlet, Scripts } from "@tanstack/react-router";

import type { Rspc } from "../rspc";

export const Route = createRootRouteWithContext<{ queryClient: QueryClient; rspc: Rspc }>()({
  head: () => ({ meta: [{ charSet: "utf-8" }, { title: "rspc + TanStack Start" }] }),
  component: () => (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <Outlet />
        <Scripts />
      </body>
    </html>
  ),
});
