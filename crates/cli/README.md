# cargo rspc

Install from the repository root with `cargo install --path crates/cli`.
Try the [fixture](tests/fixture/src/main.rs) from its own directory.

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
