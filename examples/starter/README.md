# Axum and plain TypeScript starter

Read a todo, mark it complete, then read it again over HTTP. The server
keeps one todo in memory and starts fresh on each run.

## Run from a checkout

The matching `0.5.0-alpha.0` packages aren't available together on crates.io
and npm. Start from the rspc repository root with Bash, stable Rust and Cargo,
Node.js 22.18+ with native TypeScript support, and pnpm 9.5.0.

```sh
pnpm install --frozen-lockfile --filter @rspc/client...
CARGO_BUILD_JOBS=2 scripts/check-starter.sh --keep
```

The script prints the directory it creates outside the workspaces. In that
copy it installs a tarball built by `pnpm pack` and patches `rspc` and
`rspc-axum` to the checkout. Keep the checkout in place while using the copy.
Omit `--keep` to remove the directory automatically as CI does.

Expect two reads of the same todo with different values.

```text
Before { id: 1, done: false }
After { id: 1, done: true }
```

From the printed directory, run `pnpm dev` to repeat the demo. It exports
[bindings.ts](bindings.ts), runs strict TypeScript checking, starts Axum on an
available loopback port, and passes the URL to [client.ts](client.ts).
The runner stops the server after the client finishes or fails.
The checkout script also checks for binding drift and adds a type test that
fails if the query accepts a string ID.

## Change the response

In the copy, rename `done` to `completed` throughout [src/main.rs](src/main.rs).
Run `pnpm dev` and look for the two errors in `client.ts`. Update both field
accesses and run it again. To check changes without opening a socket, use
`cargo run -- --export` followed by `pnpm typecheck`.

## Verify a release

The checkout check tests local Rust sources and the packaged JS client.
The repository's release workflow only publishes Rust crates. Once matching
versions are published to both registries, run `scripts/check-starter.sh --registry`
from the repository root to repeat the check without either override.
Verify that passes before recommending a fresh copy with just `pnpm install`
and `pnpm dev`.
