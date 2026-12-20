# Request-scoped rspc with Next.js App Router

Choose blue or green to try server rendering, a browser query, a mutation
and a live counter. Each demo account has a separate in-memory counter.
The [loopback backend](../axum/examples/nextjs.rs) accepts two public cookie
values for demonstration only. Anyone can choose either account. Use a
verified session in a real app.

## Run locally

From the repository root, install the locked dependencies and run the backend.
Starting it also regenerates the checked-in bindings.

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-nextjs...
cargo run -p example-axum --example nextjs
```

In another terminal run `pnpm --filter @rspc/examples-nextjs dev` and open
[localhost on port 3001](http://localhost:3001). Open the live counter,
increment it, change accounts and switch back.

## Request boundaries

- [server.ts](src/rspc/server.ts) reads `cookies()` before entering fetch
  or query callbacks. This lets Next handle dynamic rendering directly.
  React caches the clients per request. Only the demo selector is forwarded.
  Its transport passes `cache: "no-store"`, because Next can otherwise store
  a query's `GET` response in its Data Cache.
- [The server page](app/rsc-prefetch/page.tsx) awaits `fetchQuery` so errors
  reach Next. It dehydrates the same key used by the browser.
- [The layout](app/layout.tsx) remounts providers on account changes so
  observers and streams are discarded with the old cache. Use a fresh
  public partition on each sign-in and coordinate switches between tabs
  in production.
- The browser uses a same-origin rewrite for the loopback API. Check that
  your hosting proxy supports long-lived unbuffered SSE responses.

## Verify the production build

Leave the backend running, stop the development server and run these commands.

```sh
pnpm --filter @rspc/examples-nextjs typecheck
pnpm --filter @rspc/examples-nextjs build
pnpm --filter @rspc/examples-nextjs start
```

Run `node examples/nextjs/verify.mjs` in another terminal. It checks the
prerender manifest, anonymous rejection, an increment delivered over SSE
and 20 concurrent server renders split between the two accounts.
