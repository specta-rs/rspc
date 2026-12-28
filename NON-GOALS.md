# `rspc` Non-Goals

Designs that `rspc` refuses permanently, with the reasons. [`PRINCIPLES.md`](PRINCIPLES.md)
defines what the library is. This file records proposals that keep coming back.

## 1. No server-side coupling of mutations to queries

A mutation never names a query or supplies its result: no `deps.seed(query, input)`, no
`deps.seed_value(...)`, no `set(path, value)`.

- Every mutation would have to know the shape of every query that shows its data. With N mutations
  and M queries that is an N x M maintenance problem, and a forgotten pair is a silent stale read.
- A value supplied by a mutation skips the query's own resolver. That risks bypassing
  authorization the resolver performs, and loses the tags it records at run time, so nothing can
  invalidate the value later.

Mutations declare what changed (`deps.write`, `.writes([...])`). Which queries that affects is
decided by the queries' own tags. An application that needs a created row at once returns it from
the mutation, or uses a client-driven mechanism, where the client that needs a read asks for it.

## 2. No client-side serialization of RPC calls

The client never queues, locks or scopes calls to make its own behavior correct.

- Any other client may call the same procedures at the same time. An order that only one client
  enforces is not an invariant, and code that relies on it is wrong as soon as a second tab opens.
- It makes independent writes wait for each other.

Overlap is handled where it is visible instead: revisions and causal ordering decide what a read
contains. TanStack Query's `scope` remains available to applications that want a queue. `rspc`
neither requires it nor sets it.

## 3. No server-side RPC privacy taxonomy or handler-isolation sandbox

`rspc` does not introduce `PublicRouter`, `Isolated<K>`, `State`/`Ambient` context splits, or
framework-level policing of which procedures may be CDN-cached.

- Whether a response is safe for a shared cache depends on application auth, tenancy, headers, and
  proxy rules that live outside the RPC layer. Trying to prove publicness in Rust types duplicates
  middleware, fragments router composition, and still cannot inspect outer Tower layers or CDN
  configuration.
- Policing intersections between HTTP caching, `CallContext`, and freshness forces synthetic
  builder rules that fight ordinary procedure composition.

Instead, `rspc` defaults safely to `no-store` (or `private, no-store`), lets applications opt
into HTTP and CDN caching per `GET` query via `ResponseMeta` with objective wire-level safety
guards, and documents the caching traps clearly in [HTTP and CDN caching](docs/http-caching.md).

## 4. No built-in server-side output cache or CDN/storage drivers

Core `rspc` crates never include an in-process response cache, `#[derive(CacheKey)]` query memoizer,
Redis/Memcached store, or CDN purge SDK.

- Server-side caching belongs either in the application's data/service layer (where cache keys,
  tenant boundaries, and consistency with the database are known) or in standard HTTP/CDN proxies
  controlled by `Cache-Control`, `CDN-Cache-Control`, `ETag`, and `Surrogate-Key`/`Cache-Tag`.
- Shipping storage or CDN drivers inside `rspc` violates [`PRINCIPLES.md`](PRINCIPLES.md) by
  coupling the RPC layer to concrete infrastructure.

## 5. No independent HTTP request batching (`?batch=1`)

`rspc` does not batch unrelated RPC calls into a single HTTP request envelope.

- HTTP/2 and HTTP/3 already multiplex concurrent `GET` and `POST` calls over one connection without
  collapsing HTTP status codes, breaking HTTP/CDN cache keys, or tying independent error/timeout
  lifecycles together.
- The one latency-critical dependent round trip (reading fresh data right after a write) is handled
  explicitly by [single-flight mutations](docs/single-flight-mutations.md).
