# Resume a counter over SSE

A viewer follows a room's private counter. The [Axum server](src/main.rs)
retains two events per counter. The [client](recovery.ts) can catch up after
a disconnect, even if a write landed between the snapshot and the first
subscription. When it falls further behind, it replaces the local value
with a new snapshot.

Run from the repository root with Rust, Node.js 22+ and pnpm.

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-cursor-recovery...
CARGO_BUILD_JOBS=2 pnpm --filter @rspc/examples-cursor-recovery test:e2e
pnpm --filter @rspc/examples-cursor-recovery typecheck
```

The [tests](recovery.test.ts) start the server on an ephemeral loopback port,
regenerate [bindings.ts](bindings.ts), exercise the regular HTTP client and
shut down the server. One test cuts a real SSE response inside the second
frame and sends the first frame twice. It holds the first application open,
checks that the checkpoint still points to the snapshot, then verifies
the exact cursor used to reconnect.

## Follow one identity

```ts
import { contextHeader, createClient, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";

import { contextHeaders, type Procedures } from "./bindings";
import { counterFeed } from "./recovery";

const client = createClient<Procedures>({
  contextHeaders,
  transport: httpTransport({ url, subscriptions: subscriptions() }),
});
let revision = 0;
const auth = contextHeader("auth", {
  id: "ada",
  value: async () => `Bearer ada:${++revision}`,
});
const feed = counterFeed(client, "lobby", auth);
// Abort this signal on sign-out or a room change, then discard the feed.
async function followLobby(signal: AbortSignal) {
  await feed.follow(signal, async ({ value }) => {
    console.log("Counter", value);
  });
}
```

The logical key is `["watch", room, auth.id]`. The provider resolves on
each request and must keep representing that viewer. Create a new feed for
a different viewer or room. Its first call always snapshots. The example
uses a mock token format for local tests. Verify credentials and derive the
viewer from the authenticated principal in a real server.

## Recovery contract

- The latest log entry is the snapshot, including its opaque UUID watermark.
  A write changes both together. The log keeps one extra watermark immediately
  before the replay window. The server checks for the next event and marks
  that version seen under the same lock, so a racing write wakes the reader.
- The server looks up `after` only in the authenticated viewer's room. An
  evicted, unknown or foreign cursor yields the typed `Expired` domain error.
  The client discards that checkpoint and snapshots again. Cursors are
  application data and may appear in request URLs. They grant no access.
- `follow` serializes asynchronous application. With this increasing counter,
  assigning absolute values and skipping older or equal events handles
  duplicates. The checkpoint advances only after success. An application
  failure rejects `follow` and drops queued events. Calling it again on the
  same feed explicitly resumes at the last successful checkpoint.
- Reconnectable subscription failures use abortable exponential backoff
  from 50 ms to 2 s. If eight events are already waiting, the client closes
  the subscription, drains accepted events and resumes. Completion stops
  the loop. Snapshot failures, malformed frames and other terminal errors
  propagate. Only explicit calls to `increment.mutate` write anything.

This is an opt-in Node example. The in-memory registry has no room eviction
or persistence. The queue limit covers application work only. Cancellation
clears pending work and signals any running callback, which must cooperate.
For durable consumers, make side effects idempotent and persist the applied
state and cursor together. A lost acknowledgement can cause redelivery.
