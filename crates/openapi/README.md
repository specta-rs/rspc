# rspc OpenAPI

Add the optional `rspc-openapi` crate to export an OpenAPI 3.1 document for a unary RPC router. Use the same build and mount prefix for the document and the server.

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

- Queries support GET and POST. Mutations support POST. POST sends `application/json` with `{"input":7}`, or `{"input":null}` for unit. GET uses one URL-encoded JSON value in `input`. The document asks clients to send it explicitly even when the server could default it to null.
- Inputs use the Serde deserialize shape. Outputs and errors use the serialize shape. Recursive references point into `components.schemas`. Declared context headers carry their required flag. Authorization uses a security scheme for the entire header value.
- Branch on the envelope's `type`. A 200 carries `ok`. A 422 can carry a domain `error`, a `middleware_error` or a context `failure`. Middleware and context parsers choose statuses at runtime, so the document repeats their possible shapes under 422 when an explicit domain response overrides `4XX`. Server failures use `5XX`.

## Limits

Export fails on subscriptions (SSE), unresolved or opaque types, non-string map keys, invalid component names and Serde resolution errors. Use a static mount prefix with URL-unreserved segments. Headers supplied by external extractors and application-specific validation are invisible to the router. Mutation refresh inputs and results are generic JSON. Integer schemas do not guarantee lossless JavaScript numbers. The exporter creates no REST aliases, UI or batch endpoint.

## Verification

Run `cargo test -p rspc-openapi` for Axum and Draft 2020-12 validation. The separate Node fixture generates types with `openapi-typescript`, compiles a strict `openapi-fetch` consumer and runs it against a loopback Axum server. From the workspace root with Node 22 or newer, run

```sh
npm install --prefix crates/openapi/tests/consumer --no-package-lock --ignore-scripts
cargo test -p rspc-openapi --test rpc generated_consumer -- --ignored
```

The pinned generator treats JSON query content as a string, so the fixture uses `JSON.stringify` for GET. Its reference parser can fail on a literal percent sign in a procedure key, even though Axum accepts the exported `%25` path. The Rust suite covers that path separately.
