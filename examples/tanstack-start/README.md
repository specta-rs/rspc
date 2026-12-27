# TanStack Start

Server rendering, hydration and live data with one rspc client definition.

- [`src/router.tsx`](src/router.tsx) creates the `QueryClient` and the rspc client once per request.
- [`src/server.ts`](src/server.ts) empties those clients once the page is sent or the visitor
  has left. A cache with a `gcTime` otherwise stays in memory for minutes.
- [`src/rspc.ts`](src/rspc.ts) picks the transport. On the server it calls the Rust backend with
  the visitor's cookie. In the browser it uses the page's own origin.
- [`src/routes/rspc.$.ts`](src/routes/rspc.$.ts) is that origin: a streaming proxy that also carries
  subscriptions.
- [`src/routes/index.tsx`](src/routes/index.tsx) loads in the route loader, renders on the server and
  shows writes before they are answered.

The backend is the one of the [Next.js example](../nextjs). From the repository root:

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-tanstack-start...
cargo run -p example-axum --example nextjs   # in another terminal
pnpm --filter @rspc/examples-tanstack-start dev
```

Open http://127.0.0.1:3002 with a cookie `demo=blue` or `demo=green`. To run the checks CI runs:

```sh
pnpm --filter @rspc/examples-tanstack-start typecheck
pnpm --filter @rspc/examples-tanstack-start build
pnpm --filter @rspc/examples-tanstack-start verify   # needs the backend
```

`verify` calls the production build without a browser: it reads through the proxy, watches a
subscription report a write, and renders 20 pages for two accounts at once. It checks that no page
shows the other account, that the session cookie appears in no page and no header, that finished
and abandoned requests leave no queries in memory, and that the browser bundle does not contain the
backend's address.
