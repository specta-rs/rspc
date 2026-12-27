# rspc tracing

[![docs.rs](https://img.shields.io/crates/v/rspc-tracing)](https://docs.rs/rspc-tracing)

> [!CAUTION]
> This crate is still a work in progress. You can use it but we can't guarantee that it's API won't change.

Support for [tracing](https://github.com/tokio-rs/tracing) with rspc to collect detailed span information.

## Example

```rust
use rspc::{Procedure, Router};

let router = Router::<()>::new()
    .procedure("version", Procedure::builder::<String>()
        .query(|_, _: ()| async { Ok(3) }))
    .with(rspc_tracing::tracing);
```

The default layer works on a router or an individual procedure. It records
the procedure name, kind, duration and outcome without requiring `Debug` on
the input or output. By default a subscription span ends when setup completes.
Use `tracing_streams` or `TracingConfig::trace_subscription_streams(true)` to
include every stream poll and idle time. The closing event includes lifetime,
number of successful items and outcome, including cancellation.

Axum and Tauri already create transport spans. Add this middleware for a nested
resolver span or for in-process calls. See the [OpenTelemetry example](https://github.com/specta-rs/rspc/tree/main/examples/otel)
for application-owned propagation and metrics.

Use `tracing_verbose()` or `tracing_with_config(...)` on individual procedure
builders when you need payload logging. Avoid enabling payload logging for
procedures handling credentials or personal data.
