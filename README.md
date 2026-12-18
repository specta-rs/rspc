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

Define your API in Rust and call it from TypeScript. Your editor knows which
procedures you can call, what they take and what they return.

```ts
const todo = await client.todos.get.query(1); // { id: 1, done: false }

if (!todo.done) {
  await client.todos.complete.mutate(todo.id);
}
```

The **query** reads a todo by ID. The **mutation** marks it complete.
Both take a number. Pass `"1"` or try to read `todo.title` and TypeScript
catches the mistake before you send a request.

On the [Rust server](examples/invalidation/src/main.rs), the `Todo` struct defines
the response. Nesting the routes under `"todos"` gives you `client.todos`.

```rust
#[derive(Clone, serde::Serialize, specta::Type)]
struct Todo {
    id: u32,
    done: bool,
}

let todos = Router::new()
    .query("get", get)
    .query("list", list)
    .procedure("complete", rspc::mutation(complete).invalidates_all(list));

let router = Router::new().nest("todos", todos);
```

rspc uses [Specta](https://github.com/specta-rs/specta) to generate
[TypeScript bindings](examples/invalidation/bindings.ts) from your router.
When you change a field in Rust, regenerate the bindings and TypeScript
shows you which callers need updating.
Use [cargo rspc](crates/cli) to check generated files in CI or regenerate
them and restart your server during development.

## Try it

For a copy you can edit, follow the [Axum and plain TypeScript starter](examples/starter).
It runs outside both workspaces using packages from this checkout until
matching alpha releases are available on crates.io and npm.

### Query invalidation

This example uses the **0.5 alpha** on `main`. You'll need Rust, Node.js 22+
and pnpm 9. Run these commands from the repository root.

```sh
pnpm install --frozen-lockfile --filter @rspc/examples-invalidation...
pnpm --filter @rspc/examples-invalidation test:e2e
```

The [test](examples/invalidation/todos.test.ts) starts a local Axum server,
completes todo 1 and checks that it moves from the open list to the completed
list. You should see one passing test. The server stops automatically.

<details>
<summary><strong>How does the Rust query work?</strong></summary>

The server keeps the todos in memory. It supplies the shared list on each
request, so the client only sends the ID.

```rust
use std::sync::Arc;
use tokio::sync::RwLock;

type Todos = Arc<RwLock<Vec<Todo>>>;

async fn get(todos: Todos, id: u32) -> Result<Todo, String> {
    todos
        .read()
        .await
        .iter()
        .find(|todo| todo.id == id)
        .cloned()
        .ok_or_else(|| "Unknown todo".into())
}
```

The handler receives the server context (`Todos`) and the client's input
(`u32`). It returns a `Todo` on success or a `String` on failure.
Register ordinary async functions with `.query`, `.mutation` or
`.subscription`. For per-route middleware or policies, use `.procedure`
with `query(get)`, `mutation(complete)` or `subscription(events)`.
See the [full server](examples/invalidation/src/main.rs) and
[procedure guide](docs/procedure-api.md).

</details>

<details>
<summary><strong>How do I connect the server and client?</strong></summary>

Enable the `typescript` feature on `rspc` as in the
[example's Cargo.toml](examples/invalidation/Cargo.toml). Building the router
gives you the procedures to serve and the types to export.

```rust
let (procedures, types) = router.build().unwrap();
rspc::Typescript::default()
    .export_to("bindings.ts", &types)
    .unwrap();
```

Mount the procedures on [Axum](integrations/axum) and supply the request
context. Here each request gets a handle to the same in-memory list.

```rust
let todos = Arc::new(RwLock::new(vec![Todo { id: 1, done: false }]));
let app = rspc_axum::Endpoint::new(procedures, move |()| todos.clone())
    .mount("/rspc");
```

The [example server](examples/invalidation/src/main.rs) starts a listener
and writes `bindings.ts` at startup. Put that file next to your client and
import the generated `Procedures` type. If the browser app and API share an
origin, use the path you mounted above.

```ts
import { createClient, httpTransport } from "@rspc/client";

import type { Procedures } from "./bindings";

const client = createClient<Procedures>({
  transport: httpTransport({ url: "/rspc" }),
});
```

The [example test](examples/invalidation/todos.test.ts) runs in Node.js, so
it uses the full URL printed by the server. It adds TanStack Query for caching.

</details>

<details>
<summary><strong>How does the UI know what to refresh?</strong></summary>

Completing a todo changes its detail view and moves it between two lists.
Even an empty completed list is now out of date. The router declares
`.invalidates_all(list)` for every successful completion. The handler
takes a final `changes: rspc::Invalidator` argument to identify the
specific todo that changed.

```rust
changes.invalidate(get, id).map_err(|e| e.to_string())?;
```

| Target                        | What happens in the [todo example](examples/invalidation)               |
| ----------------------------- | ----------------------------------------------------------------------- |
| `changes.invalidate(get, id)` | The response includes the active detail for todo 1. Todo 2 stays fresh. |
| `.invalidates_all(list)`      | Both inactive lists become stale. Each refreshes on its next read.      |

The [TanStack Query adapter](packages/tanstack-query/README.md#mutation-invalidation)
applies these hints automatically. To include active queries in the same
HTTP response, enable `.single_flight(true)` on the Rust router and opt in
on the adapter. The generated `rpc` metadata alone leaves this off.

```ts
import { freshness } from "@rspc/tanstack-query/freshness";

import { rpc, type Procedures } from "./bindings";

const client = createClient<Procedures>({ transport: httpTransport({ url: "/rspc" }), ...rpc });
const api = createTanstackQueryUtils(client, {
  freshness: freshness({ singleFlight: { maxReads: 6 } }),
});
```

Use `freshness({ singleFlight: true })` to accept server defaults. In Axum, configure
`Endpoint::single_flight` with `rspc_axum::SingleFlight`. Clients can send
fewer inputs with `maxCandidates`, request fewer matching reads with
`maxReads` or shorten the read deadline with `timeoutMs`. Remaining matches
still refetch. See the [limits and examples](packages/tanstack-query/README.md#single-flight-mutations).

A plain client opts in per call through `.execute()` with `refresh`. The usual
`.mutate()` returns the declared output alone.

```ts
const { data, invalidations, refreshed } = await client.todos.complete.execute(1, {
  refresh: [client.todos.get.at(1), client.todos.list.at(false)],
  maxReads: 1,
});
// refreshed[0] is Todo | undefined. Missing results fall back to the hints.
```

Enable this only where the write commits before returning and each query
authorizes its own read. Axum extracts a cloneable context once per request
and gives each read a [fresh clone](docs/execution-0.5.md#authentication).
[Protocol v3](PROTOCOL.md) keeps the HTTP v2 wire format, including wrapped
POST inputs. Upgrade the Tauri plugin and `@rspc/tauri` together for v3.

Rust checks the type of `id` against the input of `get`. The router checks
static targets at build time. For conditional hints, `changes.invalidate`
and `changes.invalidate_all` return a `Result` because a target might be
unregistered. An exact hint also requires a serializable input. The example
handles these errors before changing the todo.

Only successful mutations send hints. An exact hint includes the serialized
input in the response. Keep secrets out of it. Prefer whole-query invalidation
for paginated data or when the input's serialized form can differ from what
the client sent.

</details>

## Subscriptions

Use `.iterate()` on a subscription from `createClient`. The input, required
context and each yielded value follow the generated procedure types.

```ts
for await (const event of client.events.watch.iterate({ room }, { signal, capacity: 64 })) {
  await apply(event);
}
```

The first read opens the subscription. Reads settle in order. A setup or
stream error rejects one read, then the iterator is done. Breaking out of
the loop, calling `.return()` or aborting the signal cancels the subscription
and discards pending items. The client never reconnects automatically.
Use `.subscribe(input, callbacks)` for callback delivery.

HTTP pauses between items, even within a single fetch chunk. The parser
retains the current chunk and bounds incomplete frame data with
`maxSseBufferSize`. Push transports such as Tauri buffer up to `capacity`
undelivered items (a positive integer, default 1,024). Overflow discards
the queue, cancels the subscription and raises `RspcTransportError`.
Tauri separately limits [frames awaiting startup](PROTOCOL.md#tauri-ipc).

## Application errors

Return `Result<T, E>` for public errors. When a handler can also fail
privately, return `Result<T, rspc::Fault<E>>`. Use `?` for your public
`E: rspc::Error` and mark private sources explicitly.

```rust
async fn get(db: Db, id: u32) -> Result<Todo, rspc::Fault<TodoError>> {
    let row = db.find(id).await.map_err(rspc::internal)?;
    Ok(row.ok_or(TodoError::NotFound { id })?)
}
```

Only `TodoError` appears in generated bindings, procedure references and
`TestError::Domain`. Middleware can use its own `Fault<E>`. For subscriptions,
use the same error type for setup and stream items.

`rspc::internal` uses `ResolverError::internal`, which you can also call in
`Error::into_procedure_error` as in the [anyhow example](examples/anyhow/src/main.rs).
A resolver or middleware error with status 500 or higher produces a fixed `Internal` failure.
Axum and Tauri send the cause to local tracing, and `TestCaller` retains
it for assertions. Keep those diagnostics private.
Public domain errors keep their typed payload and status 422.

The TypeScript client uses a nonblank string payload or a top-level string
`message` as the message of a domain or middleware error. Other payloads keep
the generic message. This includes errors delivered over a subscription.
Treat messages as server-authored text when displaying or logging them.
Use `err.kind` and the original typed `err.error` for application logic.

## Explore

| I want to…                                             | Start here                                                                                     |
| ------------------------------------------------------ | ---------------------------------------------------------------------------------------------- |
| Build a UI with React, Vue, Solid or Svelte            | [TanStack Query](packages/tanstack-query/README.md)                                            |
| Stream updates over Server-Sent Events                 | [Subscriptions](packages/tanstack-query/README.md#streamed-subscriptions-streamedqueryoptions) |
| Resume an SSE subscription from the last applied event | [Cursor recovery example](examples/cursor-recovery)                                            |
| Render on the server                                   | [Next.js App Router](examples/nextjs)                                                          |
| Fetch posts and authors in one request                 | [Dependent reads](examples/dependent-reads)                                                    |
| Authenticate requests                                  | [Clerk](examples/auth-clerk) or [WorkOS](examples/auth-workos)                                 |
| Protect a subrouter or validate inputs                 | [Middleware and migration](rspc/middleware.md)                                                 |
| Test procedures without a server                       | [TestCaller examples](rspc/tests/references.rs)                                                |
| Understand HTTP, SSE and Tauri IPC                     | [Protocol](PROTOCOL.md)                                                                        |

<details>
<summary><strong>Where does the code live?</strong></summary>

| Package                                                                       | Role                                                          |
| ----------------------------------------------------------------------------- | ------------------------------------------------------------- |
| [`rspc`](rspc)                                                                | Router, procedures, middleware, testing and TypeScript export |
| [`rspc-procedure`](crates/procedure)                                          | Procedure execution, limits and observation                   |
| [`rspc-protocol`](crates/protocol)                                            | Shared outcomes, limits, stream state and JSON envelopes      |
| [`tauri-plugin-rspc`](integrations/tauri) and [`@rspc/tauri`](packages/tauri) | Tauri IPC                                                     |
| [`rspc-http`](crates/http)                                                    | HTTP and Server-Sent Events protocol                          |
| [`rspc-axum`](integrations/axum)                                              | Axum endpoints, request handling and graceful shutdown        |
| [`rspc-devtools`](crates/devtools)                                            | Experimental schema inspection, traces and statistics         |
| [`rspc-tracing`](crates/tracing)                                              | Tracing middleware and observer                               |
| [`@rspc/client`](packages/client)                                             | TypeScript client and HTTP transport                          |
| [`@rspc/tanstack-query`](packages/tanstack-query)                             | TanStack Query options and React context helpers              |

</details>

## Inspiration

This project is based off [tRPC](https://trpc.io) and was inspired by the bridge system [Jamie Pine](https://github.com/jamiepine) designed for [Spacedrive](https://www.spacedrive.com). A huge thanks to everyone who helped inspire this project!
