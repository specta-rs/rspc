# Mutation outcomes

Keep using `.mutate()` for data or `.execute()` for data, `change` metadata and
refreshes. Both still throw on failure. To handle uncertainty explicitly,
replace one of those calls with `.outcome(input, options)`. It runs the mutation
once. Pass the same options as `.execute()`, including any required context.
You can omit options when the procedure has no context.

```ts
const outcome = await client.todos.complete.outcome(1, {
  refresh: [client.todos.get.at(1)],
});

// For create mutations whose output carries a new scalar ID, use `.fromResult(...)`
// (0–4 nested JSON member names) to evaluate a single-flight query in the same POST:
const created = await client.todos.create.execute(
  { title: "Ship it" },
  {
    refresh: [
      client.todos.get.fromResult("id"), // reads wire `result.id`
      client.todos.list.at(null), // mixes freely with `.at(...)`
    ],
  },
);
// created.refreshed is typed as [Todo | undefined, Todo[] | undefined]

if (outcome.write === "acknowledged") {
  const { data, change, refreshed } = outcome.result;
  // A missing refresh leaves refreshed[0] undefined. Reconcile from `change`.
} else {
  if (outcome.write === "unknown") {
    // Reconcile with the server before deciding whether to submit again.
  }
  if (outcome.failure.kind === "domain") {
    // outcome.failure.error has the procedure's declared error type.
  }
}
```

The [HTTP protocol](../../PROTOCOL.md#7-order-of-checks) determines what the
client can prove about execution.

- **Rejected** means the handler never ran. Examples include local input
  preparation, a failed header provider, cancellation before dispatch and an
  HTTP admission failure with its matching code and status. This covers
  `NotFound`, `MethodNotAllowed`, `UnsupportedMediaType`, `PayloadTooLarge`,
  `BadInput`, `ContextHeader` and `Unavailable`.
- **Acknowledged** means the procedure reported success. The application owns
  database commit semantics. Optional reads may fail independently. Protocol
  v3 buffers the reply, so the client needs the complete primary envelope.
- **Unknown** includes a lost or malformed reply, cancellation after dispatch,
  timeout, internal failure, and domain or middleware errors. Application
  errors carry no rollback guarantee. Custom transports, including wrappers
  around HTTP and Tauri IPC, can confirm success by resolving. Once invoked,
  their failures leave the write unknown even if they throw a familiar code.

`WriteOutcome` and `WriteFailure` are exported types. Narrow `failure.kind`
separately from `write`. The usual `domain`, `middleware`, `framework` and
`transport` errors keep their fields. HTTP framing and decoding failures use
`protocol` with the original transport error as `cause`. For `local`,
`provider` and `cancelled`, inspect `cause` for the original exception or
abort value, which may be a primitive. Keep these diagnostics private.

The client never replays a mutation. Retrying safely requires an independent
application guarantee such as an idempotency key.

## Converting wire values

Rust generates the JSON shapes. Applications choose which fields to convert.
For example, if both directions of `wide.get` use a decimal string on the wire,
the client can expose a `bigint` without redefining the router.

```ts
import { createClient, httpTransport, type ProcedureCodecs, u64 } from "@rspc/client";

import { manifest, type Procedures } from "./bindings";

const codecs = {
  wide: { get: { input: u64, output: u64 } },
} satisfies ProcedureCodecs<Procedures>;
const transport = httpTransport({ url: "/rspc" });
const client = createClient({ transport, manifest, codecs });
const id = await client.wide.get.query(9007199254740993n); // bigint
```

With compact bindings, import `rpc` and use
`createClient<Procedures, typeof codecs>({ transport, ...rpc, codecs })`.
An input encoder must produce the server's deserialization shape. Output
and error decoders must accept the corresponding serialization shape and
validate the data they receive. Other fields keep their generated types.
For cache persistence see [wire codecs and hydration](../tanstack-query/README.md#wire-codecs-and-hydration).

## Calling from a Next.js server

Queries are `GET` requests. In Next.js 14 the App Router stores server `fetch`
responses in its Data Cache by default and ignores the `Cache-Control: no-store`
that rspc sends. Unless the route already renders dynamically, a Server
Component keeps getting the first response. Next.js 15 and later no longer
cache at request time, but a page prerendered at build time still contains the
build-time response. Opt out in the transport you create on the server:

```ts
const transport = httpTransport({
  url: "http://127.0.0.1:4000/rspc",
  fetch: (input, init) => fetch(input, { ...init, cache: "no-store" }),
});
```

Transports created in the browser are unaffected.
