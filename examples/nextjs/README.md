<h1 align="center">rspc - Example with Next.js App Router</h1>
<div align="center">
 <strong>
   This example shows SSR-safe usage with Next.js App Router, React Server Components,
   <code>@rspc/tanstack-query/react</code>, and <code>@tanstack/react-query</code>.
 </strong>
</div>

<br />

- `src/rspc/shared.ts` - Isomorphic client and `QueryClient` factories
- `src/rspc/client.ts` - Client-only `createRspcContext<Procedures>()` (`RspcProvider`, `useRspc`, `useRspcClient`)
- `src/rspc/server.ts` - Per-request `React.cache()` helpers for Server Components (`getQueryClient`, `getServerRspc`)
- `app/providers.tsx` - Client `<QueryClientProvider>` and `<RspcProvider>` wrapper
- `app/rsc-prefetch/page.tsx` - Server Component prefetching queries into `<HydrationBoundary>`
- `app/using-use-query/page.tsx` - Client Component using `useRspc()` with `useQuery`
- `app/using-use-mutation/page.tsx` - Client Component using `useRspcClient()` with `useMutation`
- `app/using-use-subscription/page.tsx` - Client Component subscribing over SSE

## Getting started
1. Run `pnpm i` in the repository root folder
2. Start the Axum server with `cargo run -p example-axum`
3. Start the Next.js app with `pnpm --filter @rspc/examples-nextjs dev`
