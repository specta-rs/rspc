# Mutation outcomes

Keep using `.mutate()` for data or `.execute()` for data, invalidations and
refreshes. Both still throw on failure. To handle uncertainty explicitly,
replace one of those calls with `.outcome(input, options)`. It runs the mutation
once. Pass the same options as `.execute()`, including any required context.
You can omit options when the procedure has no context.

```ts
const outcome = await client.todos.complete.outcome(1, {
  refresh: [client.todos.get.at(1)],
});

if (outcome.write === "acknowledged") {
  const { data, invalidations, refreshed } = outcome.result;
  // A missing refresh leaves refreshed[0] undefined. Keep the invalidations.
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
