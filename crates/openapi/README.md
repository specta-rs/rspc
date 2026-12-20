# rspc OpenAPI

Add the optional `rspc-openapi` crate to export an OpenAPI 3.1 document for the queries and mutations in an RPC router. The exporter skips SSE subscriptions, so a router with only subscriptions produces an empty `paths` object. Use the same build and mount prefix for the document and the server.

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

- Queries support GET and POST. Mutations support POST. POST sends `application/json` with `{"input":7}`, or `{"input":null}` for unit. GET uses one URL-encoded JSON value in `input`. Missing or empty GET input defaults to `null`, so unit and optional inputs can be omitted.
- Inputs use the Serde deserialize shape. Outputs and errors use the serialize shape. Recursive references point into `components.schemas`. Declared context headers carry their required flag. Authorization uses a security scheme for the entire header value.
- Branch on the envelope's `type`. A 200 carries `ok`. A 422 can carry a domain `error`, a `middleware_error` or a context `failure`. Middleware and context parsers choose statuses at runtime, so the document repeats their possible shapes under 422 when an explicit domain response overrides `4XX`. Server failures use `5XX`.
- A successful query normally returns `data`. On a freshness-enabled query, send the cached `fresh.etag` in `X-Rspc-Etag` to reuse a matching value. A match returns `{"type":"ok","unchanged":true,"fresh":{...}}` with no `data`.
- A mutation can return a `change` receipt with `tags`, `evict` or both. Empty lists are omitted. Check for the receipt even on an error, since a write can commit before the call fails.
- Each single-flight `refresh` offer includes a segmented `path` and an explicit `input`. It can include `tags` and an `etag`, or a positive `pages` count and per-page `etags` with `null` for missing validators. A successful mutation can return `refreshed` entries keyed by offer index, each with `data`, `unchanged: true` or a list of pages.

## Limits

Export fails on unresolved or opaque types, non-string map keys, invalid component names and Serde resolution errors. Use a static mount prefix with URL-unreserved segments. Headers supplied by external extractors and application-specific validation are invisible to the router. Refresh offers and results have typed envelopes, but their procedure-specific `input` and `data` are generic JSON. The schema describes valid offers. The server skips invalid candidates and applies its own byte and read budgets. Integer schemas do not guarantee lossless JavaScript numbers. The exporter creates no REST aliases, UI or batch endpoint.

## Verification

Run `cargo test -p rspc-openapi` for Axum and Draft 2020-12 validation. The TypeScript CI job also generates types with `openapi-typescript`, compiles a strict `openapi-fetch` consumer and runs it against a loopback Axum server. To include that test locally, use Node 22 or newer and run these commands from the workspace root.

```sh
pnpm install --frozen-lockfile --filter ./crates/openapi/tests/consumer
cargo test -p rspc-openapi --test rpc -- --include-ignored
```

The pinned generator treats JSON query content as a string, so the fixture uses `JSON.stringify` for GET. Its reference parser can fail on a literal percent sign in a procedure key, even though Axum accepts the exported `%25` path. The Rust suite covers that path separately.
