# OpenTelemetry with rspc

This standalone [Axum app](src/main.rs) owns the SDK, exporters and `tracing-opentelemetry` subscriber. The rspc crates emit ordinary `tracing` spans. HTTP middleware creates one server span, and each matched procedure runs in an internal span named after its registered key. Supervised writes and single-flight reads stay in that trace.

## Run locally

From this directory, run `cargo run` and send a request from another terminal. Spans print to stdout. Metrics print periodically and on Ctrl+C.

```sh
curl -H 'traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' \
  http://127.0.0.1:4000/rpc/version
curl --json '{"input":"hello"}' http://127.0.0.1:4000/rpc/echo
```

The public listener starts a fresh trace and uses `add_link` to correlate a valid incoming W3C context. This keeps trace IDs and sampling decisions under server control. For trusted service-to-service traffic, `cargo run -- --trusted` uses `set_parent` before entering the HTTP span to continue the caller's trace. Choose this policy at a trusted boundary. Never let a request header select the policy.

## Spans and metrics

- `rpc.status_code` is the exact call outcome. Failed calls also carry `error.type`. Only `internal`, `timeout` and `unavailable` set the server-side RPC span status to error.
- SSE spans end after setup by default. Use `Endpoint::trace_subscription_streams(true)` to include idle time and body polls for finite streams. Observers still receive the terminal outcome and total duration when the stream ends.
- `Durations` records `rpc.server.call.duration` in seconds alongside a second observer. Keep trace IDs, payloads and refresh counts out of histogram labels. `CallEvent::unchanged` identifies ETag hits. The write's `single_flight` summary counts valid offers and included slots, with unchanged hits a subset of refreshed slots. A paginated slot counts once.
- For IPC, `tauri_plugin_rspc::Options::default().observer(observer).init(procedures, ctx_fn)` registers a transport observer. IPC calls have no HTTP status and create server spans.

## Browser and SSR propagation

`@rspc/client` resolves `globalThis.fetch` per request. With browser fetch instrumentation, enable propagation for your API origin. For SSR or a custom runtime, inject the active W3C context once per call. This example assumes the application registered a W3C trace context propagator.

```ts
import { context, propagation } from "@opentelemetry/api";
import { httpTransport } from "@rspc/client";

const transport = httpTransport({
  url: "https://api.example.com/rpc",
  headers() {
    const headers: Record<string, string> = {};
    propagation.inject(context.active(), headers);
    return headers;
  },
});
```

Alternatively, wrap the `Transport` methods and merge the injected fields into `opts.headers` inside the active client span. Preserve existing options, including `signal` and refresh offers. Avoid double injection if fetch is already instrumented. Keep trace headers out of `CallContext`, which participates in cache identity. For cross-origin requests, allow `traceparent` and `tracestate` in `Access-Control-Allow-Headers` alongside the headers returned by `endpoint.request_headers()`.

## Tests

`cargo test` and `cargo test --release` exercise the [in-memory exporters](src/tests.rs) through Axum without a collector or listening socket.
