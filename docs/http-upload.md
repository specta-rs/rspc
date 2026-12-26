# HTTP uploads

Enable the `upload` feature on `rspc-axum` and mount one POST route per
operation alongside `/rspc`. The [loopback fixture](../integrations/axum/examples/upload_server.rs)
and [TypeScript test](../packages/client/src/upload.test.ts) exercise both ends.

```rust
use rspc_axum::upload::{self, Config};

let config = Config {
    origin: Some("https://app.example".into()),
    ..Config::default()
};
let photos = upload::operation::<PhotoMeta, PhotoId, PhotoError>("/files/photos", config)
    .context::<SessionToken, AuthError>();
let files = rspc_axum::FileBindings::default().upload("photos", &photos);

// One plan maps the context of procedures and file routes to headers.
let plan = HttpContext::new()
    .bearer::<SessionToken>()
    .include_entries(&files.context_entries())
    .include_uploads(true)
    .compile(router.compile()?)?;
let cors = CorsLayer::new().allow_headers(plan.request_headers());
std::fs::write("files.ts", files.export_with(plan.mapping())?)?;
let app = photos.mount_with(app, plan.mapping(), authenticate, begin_photo);
```

- `authenticate(SessionToken, HeaderMap)` runs before any body read. Its first
  argument is the same call context a middleware function takes: a type
  implementing `CallContext`, `Option` of one, a tuple, or `()`. Return a
  principal or the error of your auth middleware, which reaches the client as
  the same `middleware_error`. Without `.context::<C, E>()` an operation takes no
  context and authentication cannot fail. `mount` and `export` replace
  `mount_with` and `export_with` when no key is sensitive. Configure an exact
  browser origin and restrict CORS preflight to trusted origins. By default
  only clients without an Origin header are accepted. All clients must send
  `X-Rspc-Upload: 1`.
- `begin_photo(principal, metadata)` receives deserialized JSON after the
  adapter has checked both part headers. Authorize the destination here and
  return a private [`Stage`](../integrations/axum/src/upload.rs). Keep any
  required guards in the stage. Set `Stage::Output = PhotoId` and
  `Stage::Error = PhotoError`. Use `upload::Error::public` for public domain
  errors and `upload::Error::internal` for private storage failures.
- `Stage::write` receives raw chunks sequentially. For disk storage, use a
  temporary file that unlinks on drop. Only `Stage::commit` may publish,
  for example by atomically renaming the file. The adapter waits for the
  closing boundary, optional CRLF and HTTP EOF before calling commit. No
  extra fields or epilogue are allowed. Keep rollback armed until publication,
  including when a write or commit future is dropped. A lost response after
  publication leaves the outcome unknown.

Defaults allow 64 KiB of metadata, a 16 MiB file and 17 MiB total including
framing. The parser bounds outstanding input to the metadata limit plus
64 KiB. Each route admits eight concurrent requests with a 15 second idle
limit on reads and writes and a 120 second overall deadline through commit.

```ts
import { createUpload, withContext } from "@rspc/client";

import { files } from "./files";

const session = withContext(client, { session: { id: user.id, value: getToken } });
const upload = createUpload(session, files.photos, { baseUrl });
const photo = await upload({ album: 42 }, file, { signal });
```

Enable `file-typescript` to generate a standalone module from the same
declarations you mount. Derive `specta::Type` for the metadata, result and
public error. A build step can export without mounting or opening storage.
Chain `.download("photo", &photo)` before exporting to include both routes.
Use unique names and static absolute paths containing URL-safe segments.
The base URL can include an outer mount prefix. The generated `maxBytes`
describes the file limit. The server enforces all limits including framing.
The RPC manifest and RPC OpenAPI exporter cover only the JSON router.
An operation without call context takes no view: `createUpload(files.photos)`.
The view resolves the raw session value, and the generated route adds the
`Bearer` prefix. `withContext` only accepts keys that some procedure of the
router declares, so a key used by file routes alone cannot be bound.

Fetch sets the multipart boundary for a JSON text field named `meta` followed by
one `file` Blob. Responses use the existing unary JSON envelopes and error
classes. The helper sends one request with redirects disabled. It has no IPC,
JSON cache, batching, refresh or replay path.

An early rejection can race a streaming request. If the connection closes
before Fetch receives the JSON error, callers see a transport failure.
The helper never buffers or resubmits the file to recover that error.
