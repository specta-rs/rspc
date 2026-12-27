# cargo rspc

Install from the repository root with `cargo install --path crates/cli`.
Try the [fixture](https://github.com/specta-rs/rspc/blob/main/crates/cli/tests/fixture/src/main.rs) from its own directory.

```sh
cd crates/cli/tests/fixture
cargo rspc dev generated --watch src --server target/debug/fixture -- cargo run -- generate
# Stop with Ctrl-C, then verify the same export.
cargo rspc check generated -- cargo run -- generate
```

The fixture writes its loopback address to `address`. Change `VERSION` to
rename the query and restart the server. Set it to `bad-map` to reproduce
a failed source-map write. The previous server and bindings stay in place.

## Application contract

- Everything after `--` is a command and its arguments. It runs in the current
  directory with `RSPC_OUT_DIR` pointing to an empty staging directory. Export
  every file there, including declarations and maps. Exit nonzero on any
  failure. Keep paths in generated content independent of the staging name.
- Branch into generation before opening listeners or starting services. Use
  `Router::compile` and export `plan.contract()` as the fixture does. Call
  `plan.bind()` only when starting the application. Use `plan.bind_with_state(state)`
  if an extension needs initial values before setup hooks run.
- **Dedicate the entire output directory to generated files.** Dev removes
  every stale file, including nested files. Use regular files, no symlinks,
  and a single writer. An empty export is treated as an error.

`check` compares relative paths and bytes without writing to the destination.
It exits nonzero on generation errors or any missing, changed or stale files.

`dev` runs the command initially and polls watched file paths and modification
times every 250 ms. Repeat `--watch` for other source directories or manifests.
Keep inputs separate from bindings and build products. The command must also
build the executable at `--server`. Dev runs a private copy without arguments.
It restarts even when bindings match, skips identical directory updates and
preserves modification times on unchanged files across updates.

The replacement uses two directory renames. Readers may briefly see a missing
directory. Dev rolls back on rename or spawn failure, with no crash recovery
or readiness check. It kills and waits for the direct child on restart or
exit. There is no request draining or live patching.

## Compare contracts

`diff` checks whether a **head server can serve base clients**. Have your generator
save the canonical snapshot alongside the bindings.

```rust
let snapshot = plan.contract().operation_manifest()?.canonical_contract();
std::fs::write(out.join("contract.json"), snapshot)?;
```

Use `http_plan.contract().canonical_contract()?` on both sides to compare HTTP
headers, schemes, sensitivity and file-route context. These can change even
when the transport-neutral operation hashes match.

```sh
cargo rspc diff base.json head.json
cargo rspc diff base.json --fail-on breaking -- cargo run -- generate
cargo rspc diff base.json --contract nested/contract.json --format json --fail-on warning -- cargo run -- generate
```

`diff` runs the generator once, redirects its stdout to stderr and reads
`contract.json` (or the relative `--contract` path) from the temporary
`RSPC_OUT_DIR`. It leaves the base and published bindings untouched.

- `--format text` (default) groups findings by operation and severity.
  `--format json` prints `baseHash`, `headHash`, a `summary` with `breaking`,
  `warning` and `safe` counts, and `findings`. Each finding includes the original
  `operation` path segments (empty for HTTP), `path`, `severity`, `code` and `message`.
- `--fail-on none` (default) exits 0. `--fail-on breaking` exits 1 for breaks,
  `--fail-on warning` for warnings or breaks. Both still print the full report.
  Invalid snapshots, usage and generator failures exit 2.
- Rust callers can enable the `rspc` feature `contract-diff` and call
  `rspc::diff::diff_contracts(&base_json, &head_json)` for the same report.

### How to read findings

Servers can safely accept more inputs or return fewer possible outputs,
domain errors and middleware errors. The comparison follows recursive types
and generic arguments, ignoring Rust names, docs and named-field order.
It cannot verify application behavior or hidden custom serialization.

| Rule codes                                                                                                                                                                                            | Compatibility                                                                                                                                                                                                                                                        |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `OperationAdded`, `OperationRemoved`, `OperationKindChanged`, `ResumableAdded`, `ResumableRemoved`                                                                                                    | Adding an operation or resume support is safe. Removal or a kind change breaks callers.                                                                                                                                                                              |
| `CursorAdded`, `CursorRemoved`, `CursorChanged`                                                                                                                                                       | Adding pagination or a previous path is safe. Removing pagination, moving paths, rejecting the old first cursor or allowing a missing next cursor breaks callers.                                                                                                    |
| `ContextAdded`, `ContextOptional`, `ContextRequired`, `ContextRemoved`, `ContextSensitivityChanged`                                                                                                   | Adding an optional key or relaxing a requirement is safe. Portable calls reject undeclared keys. Removing keys, requiring new values or changing provider sensitivity breaks callers.                                                                                |
| `HttpHeaderChanged`, `HttpSchemeChanged`, `HttpSensitivityChanged`, `HttpRouteContextAdded`, `HttpRouteContextRemoved`, `HttpRouteContextRequired`, `HttpRouteContextOptional`, `HttpMetadataChanged` | Binding changes and lost bindings break callers. A file key is required if any included route requires it. Adding an optional key or relaxing a requirement is safe. One-sided HTTP metadata gives a warning.                                                        |
| `FieldAdded`, `FieldRemoved`, `FieldRequired`, `FieldOptional`, `NullableAdded`, `NullableRemoved`                                                                                                    | New required inputs and lost output fields break callers. Removed inputs are safe unless the new object rejects unknown keys. Additional output fields are safe. Omission and nullability are checked separately.                                                    |
| `VariantAdded`, `VariantRemoved`, `OutputEnumWidened`, `MiddlewareErrorAdded`, `MiddlewareErrorRemoved`                                                                                               | Losing an input variant breaks callers. New output or error variants and new middleware errors warn about exhaustive clients. The reverse changes are safe.                                                                                                          |
| `EnumRepresentationChanged`, `VariantSkipChanged`, `VariantOrderChanged`                                                                                                                              | Changed tags and skip flags break callers. Reordering untagged variants warns about matching order.                                                                                                                                                                  |
| `PrimitiveChanged`, `IntegerPrecision`, `TypeChanged`, `TupleArityChanged`, `ListLengthChanged`, `ListUniquenessChanged`                                                                              | Type and tuple arity changes break callers. Numeric ranges and list constraints follow direction, including inside maps and tuples. Platform widths warn only between integers. Outputs widening past JavaScript's safe integer range break with `IntegerPrecision`. |
| `OpaqueCodecChanged`, `AttributesChanged`, `UnresolvedType`, `IntersectionChanged`                                                                                                                    | Review warnings for custom codecs, unfamiliar attributes, unresolved types or changed intersection membership.                                                                                                                                                       |
