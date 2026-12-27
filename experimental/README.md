# rspc experiments

These early prototypes and their examples are unmaintained. They live in a
separate Cargo workspace with its own lockfile and are excluded from rspc
releases. Their APIs and wire formats may differ from the current library.

To check them against the local rspc crates, run this from the repository root.

```sh
cargo check --manifest-path experimental/Cargo.toml
```
