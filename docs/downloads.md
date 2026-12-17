# HTTP downloads

Enable the `download` feature on `rspc-axum` and mount one operation per path
beside `/rspc`. See the [loopback example](../integrations/axum/examples/download_server.rs)
and [TypeScript tests](../packages/client/src/download.e2e.test.ts).

```rust
use rspc_axum::download::{self, Limits};

let photo = download::operation::<PhotoId, PhotoError, Denied>(
    "/files/photo",
    Limits {
        max_bytes: 8 * 1024 * 1024,
        concurrency: 4.try_into()?,
        timeout: std::time::Duration::from_secs(30),
        allowed_origin: Some("https://app.example".parse()?),
    },
);
let bindings = rspc_axum::FileBindings::default().download("photo", &photo).export()?;
std::fs::write("files.ts", bindings)?;
let app = photo.mount(
    app,
    authorize, // HeaderMap -> Future<Result<User, Denied>>
    open_photo, // (Arc<User>, PhotoId) -> Future<Result<Download, PhotoError>>
);
```

Enable `file-typescript` to export the standalone module and derive
`specta::Type` for the input and both public errors. The same operation
declares the path and maximum byte count for Axum and the consumer.
The client may request a smaller `maxBytes`. See [uploads](http-upload.md)
for combined export and base URL handling. File routes are independent of
the RPC manifest, RPC OpenAPI export, IPC, cache keys and refreshes.

```ts
import { createDownload } from "@rspc/client";

import { files } from "./files";

const download = createDownload(files.photo, { baseUrl });
const result = await download(id, { headers: { authorization }, signal });
if (!result.ok) throw result.error;
await result.stream.pipeTo(destination);
```

- Send one POST with `Content-Type: application/json` and `{"input": ...}`.
  If present, Origin must match exactly. For cross-origin browser clients,
  configure CORS on the application and expose Content-Disposition and
  Content-Encoding. Disable response compression on this route.
- The operation acquires a slot and authorizes from headers before reading
  input. Check access to the specific resource and open it in the second
  callback. Both callbacks return **public** errors. Authorization failures
  use 403 middleware envelopes and open failures use 422 domain envelopes.
  Input envelopes and error responses are capped at 64 KiB each.
- Return a filename of 1–255 ASCII letters, digits, underscores or hyphens
  with spaces and periods allowed inside. Use a concrete media type without
  parameters, excluding JSON, +json and event streams. An optional length
  must fit the byte budget and match the actual stream.
- Produce nonempty chunks of at most 64 KiB on demand. The timeout covers
  setup, then each producer read. Configure slow socket write limits at
  the HTTP server or proxy. The body holds the authorization context and
  permit through EOF, failure or disconnect.
- A successful open only confirms headers. Consume or cancel the stream.
  A read error, timeout or size violation breaks the body without appending
  an envelope. Treat partial files as incomplete until the stream ends.
