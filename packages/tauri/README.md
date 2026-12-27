# @rspc/tauri

Use `tauriTransport()` with [@rspc/client](https://www.npmjs.com/package/@rspc/client)
to run typed queries, mutations and subscriptions over Tauri 2 IPC. Register
the matching [tauri-plugin-rspc](https://docs.rs/tauri-plugin-rspc) version
in the Rust application.

```ts
import { createClient } from "@rspc/client";
import { tauriTransport } from "@rspc/tauri";

import { rpc, type Procedures } from "./bindings";

const client = createClient<Procedures>({ ...rpc, transport: tauriTransport() });
```

IPC subscriptions work without `@rspc/client/sse`. To offer reads for inline
refresh after a mutation, import `singleFlight` from `@rspc/tauri` and pass
`tauriTransport({ singleFlight })`. Bundlers can drop the offer encoder when
you omit this option.

Run `pnpm bundle:check` from the repository root to measure `tauri/client`.
This row includes the client and default transport and leaves the
`@tauri-apps/api` peer external.
