# Project summaries and details

Run from the repository root with Rust. The example uses `TestCaller` in
process and regenerates [bindings.ts](bindings.ts).

```sh
cargo run -p example-projections
cargo test -p example-projections
```

[Four queries](src/projects.rs) expose two views. Use `summary(id)` or
`summaries()` for the project name and ID. Use `detail(id)` or `details()`
when the screen also needs notes. The server supplies the caller's team and
permission to read notes. All four queries filter by team. The detail queries
check permission before looking up any notes.

`ProjectSummary::from` copies just the public fields. Serde renames `name` to
`projectName` and flattens the summary into each detail. The storage row
keeps `team_id` and `notes_key` private and derives neither `Serialize` nor
`Type`. Rust callers can read `summary.name` and `detail.summary.name`.
Remove `#[specta(inline)]` from `ProjectSummary` to export a named TypeScript
type like `ProjectDetail`. The Rust types and JSON stay the same.

For team 7 the two summary queries skip all note lookups. The detail queries
perform one for project 1 and two for the visible list. The example counts
in-memory map lookups and separately prints compact JSON payload sizes.
These measurements exclude transport framing and database costs.

The Rust tests check typed calls, authorization, exact JSON and binding drift.
With TypeScript installed, also check [client field access](typecheck.ts).

```sh
tsc --strict --noEmit examples/projections/typecheck.ts
```
