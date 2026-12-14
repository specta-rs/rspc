<p align="center">
  <img width="150" height="150" src="/.github/logo.png" alt="Logo">
</p>
<h1 align="center">rspc</h1>
<div align="center">
  <strong>
    A blazing fast, end-to-end typesafe RPC framework for Rust and TypeScript.
  </strong>
</div>

<br />

<div align="center">
  <a href="https://discord.gg/JgqH8b4ycw"><img src="https://img.shields.io/discord/1011665225809924136?style=flat-square" alt="Discord"></a>
  <a href="https://crates.io/crates/rspc"><img src="https://img.shields.io/crates/v/rspc.svg?style=flat-square" alt="crates.io" /></a>
  <a href="https://crates.io/crates/rspc"><img src="https://img.shields.io/crates/d/rspc.svg?style=flat-square" alt="download count badge" /></a>
  <a href="https://docs.rs/rspc"><img src="https://img.shields.io/badge/docs-latest-blue.svg?style=flat-square" alt="docs.rs" /></a>
  <a href="https://www.npmjs.com/package/@rspc/client"><img alt="npm (scoped)" src="https://img.shields.io/npm/v/@rspc/client?style=flat-square"></a>
</div>

<br />

rspc exposes Rust queries, mutations, and Server-Sent Event (SSE) subscriptions over a clean HTTP + SSE protocol ([`PROTOCOL.md`](PROTOCOL.md)) and generates direction-aware TypeScript bindings powered by [Specta](https://github.com/specta-rs/specta).

## Quickstart

### 1. Define a Rust router and export TypeScript bindings

```rust
use std::{convert::Infallible, time::Duration};
use rspc::{Procedure, ProcedureExt, Query, ResolverError, Router};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Clone, Default)]
struct Ctx {
    user_id: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    NotFound { id: u32 },
}

impl rspc::Error for AppError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        ResolverError::from_value(self).into()
    }
}

#[derive(Deserialize, Serialize, Type)]
struct User {
    id: u32,
    name: String,
}

#[derive(Deserialize, Type)]
struct CreateUser {
    name: String,
}

fn get_user() -> Query<Ctx, u32, User, AppError> {
    Procedure::builder::<AppError>().query(|_ctx, id: u32| async move {
        if id == 0 {
            return Err(AppError::NotFound { id });
        }
        Ok(User { id, name: format!("user-{id}") })
    })
}

fn build_router() -> Router<Ctx> {
    let users = Router::<Ctx>::new()
        .register("get", get_user)
        .procedure(
            "create",
            Procedure::builder::<AppError>().mutation_with_invalidation(
                |_ctx, input: CreateUser, changes| async move {
                    let user = User { id: 1, name: input.name };
                    changes.invalidate(get_user.at(user.id))
                        .expect("get_user is registered and u32 always serializes");
                    Ok(user)
                },
            ),
        );

    Router::<Ctx>::new()
        .timeout(Some(Duration::from_secs(30)))
        .procedure(
            "version",
            Procedure::builder::<Infallible>().query(|_ctx, _: ()| async { Ok("0.5.0") }),
        )
        .nest("users", users)
}
```

Export TypeScript bindings and mount the Axum HTTP + SSE endpoint:

```rust
use axum::http::request::Parts;
use rspc_axum::Endpoint;
use rspc_devtools::Devtools;

let (procedures, types) = build_router().build()?;

// Generates direction-aware TypeScript bindings (`Deserialize` inputs, `Serialize` outputs/errors).
rspc::Typescript::default().export_to("./web/src/bindings.ts", &types)?;

// Optional local devtools (`~rspc.devtools.{schema,procedure,traces,stats}`).
let (procedures, devtools) = Devtools::new(procedures, &types).mount();

let (rpc_router, shutdown) = Endpoint::new(&procedures, |_parts: Parts| Ctx::default())
    .observer(devtools.observer())
    .expose_trace_id_header(true)
    .supervise_mutations(true)
    .mount_with_shutdown("/rspc");
```

### 2. Call from TypeScript (`@rspc/client` & `@rspc/tanstack-query`)

```ts
import { createClient, httpTransport, RspcError } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { useMutation, useQuery } from "@tanstack/react-query";
import type { Procedures } from "./bindings";

const client = createClient<Procedures>({
  transport: httpTransport({ url: "/rspc" }),
});

// Direct calls
const version = await client.version.query();
const user = await client.users.get.query(1);

// Framework-agnostic TanStack Query v5 options
const rspc = createTanstackQueryUtils(client);
const userQuery = useQuery(rspc.users.get.queryOptions({ input: 1 }));
const createUser = useMutation(rspc.users.create.mutationOptions());

// Stream an SSE subscription directly into TanStack Query cache (`experimental_streamedQuery`):
// const ticks = useQuery(rspc.events.ticks.streamedQueryOptions({ input: 5 }));
```

For React and Next.js App Router SSR / RSC usage, see [`packages/tanstack-query/README.md`](packages/tanstack-query/README.md) and [`examples/nextjs`](examples/nextjs).

### 3. Test procedures in-process (`TestCaller`)

```rust
let caller = rspc::TestCaller::new(build_router())?;
let user = caller.call(Ctx::default(), get_user.at(42)).await?;
```

## Typed references and mutation invalidation

Use `.register("get", get_user)` to give a named factory a path. You can still
use `.procedure` for inline definitions. Register each factory once per router,
including nested routers. Give intentional aliases separate factory functions.
The return types `Query<Ctx, Input, Output, Error>`, `Mutation` and
`Subscription` preserve the kind and domain error. For subscriptions the
output type is one item.

`get_user.at(42)` describes a call without running it. Rust checks the public
input before middleware. A mutation can use different middleware and a
different handler context from its target. Both share the router's root
context. A refetch runs the query's own middleware.

- `changes.invalidate(get_user.at(42))` selects one input. Use `.at(())` for a unit input.
- `changes.invalidate_all(get_user.reference())` selects every input, including
  infinite queries. Prefer this form for paginated data or if Serde defaults,
  aliases or custom serializers can change the input's JSON shape.

Queue hints before returning success. Both methods return a `Result` so you can
handle an unregistered factory or a serialization failure before committing a
write. Exact inputs require `Serialize` and appear in the response. Keep secrets
out of them. Only successful mutations send hints. Delivery depends on the
caller receiving the response.

[The TanStack adapter](packages/tanstack-query/README.md#mutation-invalidation)
applies hints automatically. With the HTTP client, pass a per-call callback.
Its return value does not change the mutation result.

```ts
const created = await client.users.create.mutate(
  { name: "Ada" },
  { onInvalidate: (hints) => console.log(hints) },
);
```

Run the [todo example](examples/invalidation) to see one detail refetch
immediately and two filtered lists refresh on their next read. The
[Clerk example](examples/auth-clerk/src/router.rs) also shows how to limit
profile invalidation to the signed-in user.

## Features

- **End-to-end TypeScript codegen**: Direction-aware serde shapes (`specta-serde` `PhasesFormat`), configurable `BigIntExportBehavior`, and optional source maps.
- **Clean HTTP + SSE transport (`PROTOCOL.md` v1)**: Sans-I/O protocol core (`rspc-http`) and Axum 0.8 adapter (`rspc-axum`) with GET/POST queries, CSRF-guarded POST mutations, and fetch-based SSE subscriptions.
- **Production server controls**: Multi-level cascading policies (`Endpoint << root Router << nested/merged Router << Procedure`) for unary timeouts (`504`), bounded response serialization (`LIM-02`), supervised mutations (`CANCEL-01`), scoped concurrency caps (`503`), and graceful shutdown (`ShutdownHandle`).
- **Observability, devtools, and testing**: Transport `CallObserver` hook, opt-in `X-Rspc-Trace-Id` header, configurable `rspc-tracing`, transport-agnostic `rspc-devtools` (Draft 2020-12 JSON Schema, redacted trace ring buffer, rolling `p50`/`p95`/`p99` stats), and in-process `TestCaller`.
- **Framework-agnostic TanStack Query v5**: `@rspc/tanstack-query` works with React, Vue, Solid, Svelte, and standalone `QueryClient` SSR/RSC, with optional `@rspc/tanstack-query/react` context helpers.

## Workspace Layout

| Crate / Package | Role |
| --- | --- |
| [`rspc`](rspc) | Router, `ProcedureBuilder`, middleware, `TestCaller`, and TypeScript exporter |
| [`rspc-procedure`](crates/procedure) | Type-erased procedure runtime, `ProcedurePolicy`, `ConcurrencyLimiter`, and `CallObserver` |
| [`rspc-http`](crates/http) | Sans-I/O HTTP + SSE implementation of [`PROTOCOL.md`](PROTOCOL.md) |
| [`rspc-axum`](integrations/axum) | Axum 0.8 HTTP + SSE adapter (`Endpoint`, `ShutdownHandle`) |
| [`rspc-devtools`](crates/devtools) | Draft 2020-12 JSON Schema catalog, redacted trace ring buffer, stats, and `~rspc.devtools.*` procedures |
| [`rspc-tracing`](crates/tracing) | Configurable `tracing` middleware and `TracingObserver` |
| [`@rspc/client`](packages/client) | Zero-dependency typed HTTP + SSE client |
| [`@rspc/tanstack-query`](packages/tanstack-query) | TanStack Query v5 option builders (`queryOptions`, `infiniteQueryOptions`, `mutationOptions`, `streamedQueryOptions`) and `/react` context |

## Inspiration

This project is based off [tRPC](https://trpc.io) and was inspired by the bridge system [Jamie Pine](https://github.com/jamiepine) designed for [Spacedrive](https://www.spacedrive.com). A huge thanks to everyone who helped inspire this project!
