# rspc OpenAPI

Add the optional `rspc-openapi` crate to export an OpenAPI 3.2.0 document for the queries, mutations and subscriptions in an RPC router. Use the same build and mount prefix for the document and the server.

```rust
use rspc::Router;
use rspc_axum::Endpoint;

async fn get(_: (), id: u32) -> Result<u32, String> { Ok(id) }

let (procedures, types) = Router::new().query("users.get", get).build().unwrap();
let prefix = "/rspc";
let doc = rspc_openapi::export(&types, prefix, "Users", "1.0")?;
let app: axum::Router = Endpoint::new(procedures, |()| ()).mount(prefix);
assert!(doc["paths"]["/rspc/users.get"]["post"].is_object());
# Ok::<(), rspc_openapi::ExportError>(())
```

Serialize the returned `serde_json::Value` to a file or serve it yourself. Export does no I/O. It replaces the unfinished custom route registration and Swagger stub.

## Wire format

- Queries and subscriptions support GET and POST. Mutations support POST. POST sends `application/json` with `{"input":7}`, or `{"input":null}` for unit. GET uses one URL-encoded JSON value in `input`. Missing or empty GET input defaults to `null`, so unit and optional inputs can be omitted.
- Inputs use the Serde deserialize shape. Outputs and errors use the serialize shape. Recursive references point into `components.schemas`. Pass `&http_plan` when the router declares sensitive call context. Bearer mappings become an `http` bearer scheme and API keys an `apiKey` scheme, named after the context key. Other context becomes a header parameter with its required flag.
- Branch on the envelope's `type`. A unary 200 carries `ok`. A 422 can carry a domain `error` or a `middleware_error`. Middleware chooses statuses at runtime, so the document repeats its possible shapes under 422 when an explicit domain response overrides `4XX`. Missing or malformed context is a `BadContext` failure with a `reason` and, for a declared key, its `key`. Server failures use `5XX`.
- A successful query normally returns `data`. On a freshness-enabled query, send the cached `fresh.etag` in `X-Rspc-Etag` to reuse a matching value. A match returns `{"type":"ok","unchanged":true,"fresh":{...}}` with no `data`.
- A mutation can return a `change` receipt with `tags`, `evict` or both. Empty lists are omitted. Check for the receipt even on an error, since a write can commit before the call fails.
- Each single-flight `refresh` offer includes a segmented `path` and an explicit `input`. It can include `tags` and an `etag`, or a positive `pages` count and per-page `etags` with `null` for missing validators. A successful mutation can return `refreshed` entries keyed by offer index, each with `data`, `unchanged: true` or a list of pages.

## Subscriptions

Setup errors use the same `application/json` responses as unary calls. Once setup succeeds, the server sends HTTP 200 with `text/event-stream`. Each stream contains zero or more `ok` items and ends with one `done`, `error`, `middleware_error` or `failure` frame. Only `Internal` and `Unavailable` can occur as in-stream failure codes. A disconnect before a terminal frame leaves the stream incomplete.

The [OpenAPI 3.2.0 SSE rules](https://spec.openapis.org/oas/v3.2.0.html#special-considerations-for-server-sent-events) apply `itemSchema` to each parsed event. Ignore keepalive comments. Ordinary streams send only the `data` field, a string with `contentMediaType: application/json`; resumable subscriptions also accept an optional `Last-Event-ID` header and allow a validated `id` field on tracked `ok` events. Parse `data` and validate the resulting envelope against `contentSchema` separately. Draft 2020-12 validators treat that keyword as an annotation by default.

## Limits

Export fails on unresolved or opaque types, non-string map keys, invalid component names and Serde resolution errors. Use a static mount prefix with URL-unreserved segments. Headers supplied by external extractors and application-specific validation are invisible to the router. Refresh offers and results have typed envelopes, but their procedure-specific `input` and `data` are generic JSON. The schema describes valid offers. The server skips invalid candidates and applies its own byte and read budgets. Integer schemas do not guarantee lossless JavaScript numbers. The exporter creates no REST aliases, UI or batch endpoint.

## Verification

Run `cargo test -p rspc-openapi` for Axum and Draft 2020-12 validation. The TypeScript CI job also generates types with `openapi-typescript`, compiles a strict `openapi-fetch` consumer and runs it against a loopback Axum server. To include that test locally, use Node 22 or newer and run these commands from the workspace root.

```sh
pnpm install --frozen-lockfile --filter ./crates/openapi/tests/consumer
cargo test -p rspc-openapi --test rpc -- --include-ignored
```

The pinned generator treats JSON query content as a string, so the fixture uses `JSON.stringify` for GET. It accepts `itemSchema` but leaves the SSE response body typed as `unknown`. The fixture uses `parseAs: "stream"` to read the response. The generator's reference parser can fail on a literal percent sign in a procedure key, even though Axum accepts the exported `%25` path. The Rust suite covers that path separately.
