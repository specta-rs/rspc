//! rspc-axum: [Axum](https://docs.rs/axum) HTTP + SSE integration for [rspc](https://github.com/specta-rs/rspc).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

mod endpoint;
mod extractors;

pub use endpoint::{
    endpoint, Endpoint, ShutdownHandle, SingleFlight, DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE,
    DEFAULT_MAX_CONCURRENT_MUTATIONS, DEFAULT_RESPONSE_LIMIT,
};
pub use extractors::TCtxFunc;
