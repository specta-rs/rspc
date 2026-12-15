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
the input or output. For subscriptions the span covers setup and each stream
poll. The closing event includes the stream lifetime, number of successful
items and outcome, including cancellation.

Use `tracing_verbose()` or `tracing_with_config(...)` on individual procedure
builders when you need payload logging. Avoid enabling payload logging for
procedures handling credentials or personal data.
