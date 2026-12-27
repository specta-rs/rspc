# @rspc/tauri

Use `tauriTransport()` with the matching Rust plugin for queries, mutations
and subscriptions over Tauri IPC.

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
