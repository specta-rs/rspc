# Transports and hosts

One router serves any of these. Procedures, middleware and types do not change.

| Where                                   | Use                                                       |
| --------------------------------------- | --------------------------------------------------------- |
| Axum                                    | [`Endpoint::mount`](../integrations/axum/src/endpoint.rs) |
| hyper, Lambda or anything else on Tower | [`Endpoint::into_service`](#tower-hosts)                  |
| Any other Rust HTTP server              | [`rspc_http::HttpHost`](#hosts-without-tower)             |
| A Tauri window                          | [`tauri-plugin-rspc`](#tauri)                             |
| Your own channel                        | [A custom transport](#custom-transports)                  |
| A Rust test                             | [`TestCaller`](../rspc/tests/references.rs)               |

## Tower hosts

```rust
let service = Endpoint::new(routes, move |()| ctx.clone())
    .into_service::<hyper::body::Incoming>("/rspc");
http1::Builder::new()
    .serve_connection(io, TowerToHyperService::new(service))
    .await?;
```

The type parameter is the request body of the host. This is the whole endpoint, with
single-flight mutations, subscriptions, limits and tracing. A
[test](../integrations/axum/tests/hosts.rs) serves it with hyper alone. The context function
gets no Axum state here. There is no crate per host, because each would repeat this call.

## Hosts without Tower

`HttpHost` in [`rspc-http`](../crates/http/src/host.rs) decides everything the protocol says
about a request, and does no I/O. It depends on neither Axum nor Tokio. You bring bytes, timers
and tasks:

```rust
let host = HttpHost::new(routes, "/rspc");
let ready = match host.route(&parts) {
    HostDecision::Respond(rejection) => return rejection.response,
    HostDecision::Ready(ready) => ready,
    HostDecision::ReadBody(mut body) => {
        while let Some(chunk) = next_chunk().await {
            body.push(&chunk)?;
        }
        body.finish(&parts.headers)?
    }
};
```

`host.open(ready, ctx)` starts the call. `host.respond(frame, ..)` builds the JSON response of a
unary call, and `host.sse_headers(..)` with `HttpHost::sse_event(frame)` the event stream of a
subscription. The [test](../crates/http/tests/host.rs) contains a complete host in 50 lines.

It leaves to you what needs a runtime: timeouts, concurrency limits, panics in your context
function, keep-alive comments and graceful shutdown. `ReadyCall::candidates` holds the refresh
offers of a mutation. Ignoring them is correct, because clients then refetch. To answer them, drive
[`rspc_protocol::refresh::Epilogue`](../crates/protocol/src/refresh.rs), which every built-in
transport uses.

## Tauri

[`tauri-plugin-rspc`](../integrations/tauri) and [`@rspc/tauri`](../packages/tauri) send calls over
IPC. Call context, change receipts and change feeds work as over HTTP. Inline refreshes of
single-flight mutations are opt-in, so that other applications do not ship the encoder:

```ts
import { singleFlight, tauriTransport } from "@rspc/tauri";

const client = createClient<Procedures>({
  ...rpc,
  transport: tauriTransport({ singleFlight }),
});
```

## Custom transports

A transport is an object with `query`, `mutation` and, if it can push, `subscription`. With the
last one it is a `SubscriptionCapableTransport`, and `subscribe`, `iterate`, change feeds and
streamed queries become available, in types and at run time:

```ts
import { createClient, type SubscriptionCapableTransport } from "@rspc/client";

const transport: SubscriptionCapableTransport = {
  query: (path, input, opts) => channel.request(path.join("."), input, opts),
  mutation: async (path, input) => ({
    data: await channel.request(path.join("."), input),
    refreshed: [],
  }),
  subscription(path, input, opts) {
    const stop = channel.listen(path.join("."), input, {
      onItem: opts?.onData,
      onEnd: opts?.onComplete,
    });
    opts?.onStarted?.();
    return { unsubscribe: stop };
  },
};
```

A [test](../packages/client/src/receipts.test.ts) runs calls, callbacks and iterators over such a
channel. For call context, await `opts.context?.resolve()` on each call and send the values. On the
Rust side, `rspc_protocol::Call` runs a procedure and yields its encoded frames. The
[message driver](../crates/protocol/tests/message.rs) shows a whole server side, including inline
refreshes.

### WebSockets

rspc has no built-in WebSocket transport today. Future support is open, and one built outside the
repository plugs into the interface above.

Until then, a subscription and ordinary mutations make a two-way channel over HTTP, which is
[tested](../integrations/axum/tests/hosts.rs) as a chat room. Each message is authorized with a
fresh token and has its own typed reply, and `Last-Event-ID` resumes a lost stream. A WebSocket is
better at many small messages per second in both directions, such as cursors or game input.

On HTTP/1.1 a browser opens six connections per origin, and every open stream holds one. Serve
HTTP/2, or share one change feed.

## Flow control

A slow reader must slow the procedure down, not fill a queue.

| Transport  | How                                                                                                             |
| ---------- | --------------------------------------------------------------------------------------------------------------- |
| HTTP SSE   | The connection. `iterate()` stops reading the body until the loop asks for more                                 |
| Tauri IPC  | Credit. The plugin sends at most 256 items ahead of the client, which returns credit as its consumer takes them |
| In process | Polling                                                                                                         |

`subscribe({ onData })` consumes on arrival. Use `iterate()` when work per item takes time.

## HTTP and CDN caching

Responses default to `no-store`. Successful `GET` queries can opt into HTTP or
CDN caching via `ResponseMeta` with automatic weak full-body `ETag` and `304`
support. See [HTTP and CDN caching](http-caching.md).
