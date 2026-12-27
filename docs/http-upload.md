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
- `Stage::commit(self, deps)` is a write like any mutation. See
  [receipts](#receipts).
- `Stage::write` receives raw chunks sequentially. For disk storage, use a
  temporary file that unlinks on drop. Only `Stage::commit` may publish,
  for example by atomically renaming the file. The adapter waits for the
  closing boundary, optional CRLF and HTTP EOF before calling commit. No
  other fields or epilogue are allowed. Keep rollback armed until publication,
  including when a write or commit future is dropped. A lost response after
  publication leaves the outcome unknown.
- If authentication, staging, writing or commit unwinds, the adapter drops
  any pending stage and returns the fixed `500 Internal` JSON response.
  The stage owns cleanup. A panic after publication cannot undo the write.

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
`Bearer` prefix. A key used by file routes alone can be bound too, once the RPC
bindings are exported from the plan that includes it, as above. See
[call context](call-context.md#keys-that-only-a-file-route-uses).

## Receipts

An upload changes data that queries have cached. It says so like a mutation does:

```rust
let photos = upload::operation::<PhotoMeta, PhotoId, PhotoError>("/files/photos", config)
    .context::<SessionToken, AuthError>()
    .writes([AppTag::Photos]); // or `deps.write(...)` inside `commit`

let (routes, _) = plan.bind();
let app = photos.mount_scoped(
    app,
    &routes, // the same context mapping and change log as the RPC endpoint
    |user: &User| FreshnessScope::new(format!("org:{}", user.org)).ok(),
    authenticate,
    begin_photo,
);
```

The reply then carries `change` with a revision, and the change feeds of that partition
report the upload to other clients. `mount` and `mount_with` send the tags without a revision.

`commit` runs through the driver that runs mutations, so the same rules apply. Tags
reach the client only if it succeeds. With a
[transactional change log](transactional-changelog.md), store `deps.pending_change()` in
the transaction that publishes the file and call `deps.mark_committed(event)`: the reply
then names the change even if a later step fails, times out or exceeds a limit.

On the client, an upload is a mutation:

```tsx
import { uploadMutationOptions } from "@rspc/tanstack-query";

const upload = useMutation(uploadMutationOptions(rspc, files.photos, { baseUrl }));
upload.mutate({ meta: { album: 42 }, file });
```

It settles after the reads named by its receipt are up to date, and `error.write` tells a
refused upload (`"rejected"`) from one that may have been stored (`"unknown"`).

Without `useMutation`, call the upload yourself:

```ts
import { reconcileChange } from "@rspc/tanstack-query/freshness";

const { data, change } = await upload.execute({ album: 42 }, file);
if (change) await reconcileChange(queryClient, rspc, change);
```

`upload.outcome(...)` takes the same arguments and never rejects. It resolves to the
[outcomes](../packages/client/README.md) of a mutation: `acknowledged` with the same result,
`rejected` or `unknown`.

### Refresh in the same reply

Like a single-flight mutation, an upload can answer the reads it makes stale. Both sides opt
in. Mount the route with `mount_single_flight`, which takes one more function, from the
authenticated principal to the root context of your router:

```rust
let app = photos.mount_single_flight(app, &routes, scope, |user| Ctx::for_user(user), authenticate, begin_photo);
```

On the client pass `singleFlight: true` to `uploadMutationOptions`, or `refresh` to `execute`. Each
read runs with its own middleware on the headers of the upload, after the file is stored. Reads
that fail, or do not fit the budget, are left to an ordinary refetch.

## On the wire

Fetch sets the multipart boundary for a JSON text field named `meta`, an optional JSON
field named `refresh` with the offers of SFM-01, and one `file` Blob, in this order.
Responses use the existing unary JSON envelopes and error classes. The helper sends one
request with redirects disabled. It has no IPC, batching or replay path.

An early rejection can race a streaming request. If the connection closes
before Fetch receives the JSON error, callers see a transport failure.
The helper never buffers or resubmits the file to recover that error.
