# HTTP and CDN caching

By default, every rspc HTTP response sends `Cache-Control: no-store` (or
`private, no-store` for contextual, resumable, or scoped calls). Applications
that want browser or CDN caching opt in per `GET` query using the existing
[`ResponseMeta`](../integrations/axum/src/response_meta.rs) handle. No router,
procedure, codegen, or client API changes are required.

## Opting in with `ResponseMeta`

Install `ResponseMeta` on your Axum `Endpoint` and stage standard HTTP or CDN
headers inside the query handler:

```rust
use rspc_axum::{Endpoint, ResponseMeta};

#[derive(Clone, Default)]
struct Ctx {
    reply: ResponseMeta,
}

async fn list_products(ctx: Ctx, category: String) -> Result<Vec<Product>, String> {
    ctx.reply
        .set("Cache-Control", "public, max-age=0, s-maxage=60, stale-while-revalidate=300")
        .ok();
    ctx.reply.append("Vary", "Accept-Language").ok();
    ctx.reply
        .set("Surrogate-Key", format!("products category-{category}"))
        .ok();
    // ...
}

let app = Endpoint::new(procedures, |()| Ctx::default())
    .response_meta(|ctx, reply| ctx.reply = reply)
    .mount("/rspc");
```

You can also use RFC 9213 targeted headers (`CDN-Cache-Control`,
`Cloudflare-CDN-Cache-Control`, `Vercel-CDN-Cache-Control`, `Surrogate-Control`,
`X-Accel-Expires`, or `Edge-Control`) to cache at the CDN while leaving
`Cache-Control: no-store` for browsers:

```rust
ctx.reply.set("CDN-Cache-Control", "max-age=60").ok();
ctx.reply.set("Cache-Tag", "products").ok();
```

## What rspc handles automatically

- **Weak full-body `ETag` and `304 Not Modified`**: Any cacheable `GET` query
  automatically emits a weak `ETag` (`W/"<hash>"`) computed over the full
  serialized JSON envelope (including `fresh` metadata if present), so outer
  compression layers stay RFC 9110 compliant. Matching `If-None-Match`
  preconditions (including lists, weak comparison, and `*`) return a bodyless
  `304 Not Modified` preserving `ETag`, cache directives, `Vary`, and staged
  application headers.
- **Safe stripping on ineligible responses**: Cache-directive headers
  (`Cache-Control`, `CDN-Cache-Control`, `*-CDN-Cache-Control`,
  `Surrogate-Control`, `Expires`, `X-Accel-Expires`, `Edge-Control`) are only
  honored on `GET` queries returning a full `200 ok` envelope without
  `Set-Cookie`. They are stripped on `POST`, subscriptions, `Set-Cookie`
  (forced `private, no-store`), `X-Rspc-Etag` `200 { unchanged: true }`
  responses (forced `private, no-store`), and errors (and rejected at write
  time on `ResponseMeta::on_middleware_error`).
- **`Vary` merging**: Staged `Vary` headers merge with transport-managed entries
  (such as `CallContext` headers), deduplicating case-insensitively and
  canonicalizing any list containing `*` to `*`.
- **Trace header suppression**: When `expose_trace_id_header(true)` is enabled,
  `X-Rspc-Trace-Id` is omitted on cacheable responses so per-request trace IDs
  are not stored and served to other clients.

## Client setup for public CDN queries

`@rspc/client` already sends queries via `GET` by default. Because `credentials`
is configured per transport and authenticated requests often carry cookies or
`Authorization` headers (which bypass CDNs or risk shared-cache leaks), create
a separate public transport when calling CDN-cached queries from a browser:

```ts
import { createClient, httpTransport } from "@rspc/client";

import type { Procedures } from "./bindings";

export const publicClient = createClient<Procedures>({
  transport: httpTransport({
    url: "/rspc",
    credentials: "omit",
  }),
});
```

## Three rules to keep in mind

rspc does not police which procedures you mark cacheable. Before setting cache
headers on a query, check these three rules:

1. **CDN hits bypass the server completely.** `ctx_fn`, auth middleware,
   authorization checks, rate limits, and logging do not run on a cache hit.
   Under RFC 9111, setting `public` or `s-maxage` alongside an `Authorization`
   header permits shared caches to store the response. Only cache intentionally
   shared data, and strip credentials on the client transport.
2. **Do not combine CDN caching with `change_feed()` or versioned queries.**
   Versioned queries carry `fresh.rev` watermarks; if a CDN serves an older
   cached revision after a client has seen a newer change, freshness checks
   reject the response (`FRESH-11`). Leave CDN-cached queries unscoped or mark
   them `.unversioned()`.
3. **Prefer `max-age=0, s-maxage=N` (or `CDN-Cache-Control`) and check your CDN
   cache key.** Browser `max-age` survives logout and ignores CDN purges. Most
   CDNs also ignore arbitrary `Vary` headers unless added to the cache key, and
   must be configured to include the `?input=` query string in the cache key
   (or purge / version the base URL on deploys). Remember that outer Tower
   layers run after rspc and can still rewrite headers.
