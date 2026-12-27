# rspc-protocol

This crate implements the transport-independent part of the
[rspc protocol](https://github.com/specta-rs/rspc/blob/main/PROTOCOL.md).
It encodes call results and drives subscription streams. Transport adapters
provide I/O, cancellation and timers.
