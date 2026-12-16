//! rspc-axum: [Axum](https://docs.rs/axum) HTTP + SSE integration for [rspc](https://github.com/specta-rs/rspc).
//!
//! ## Replacing a running endpoint
//!
//! Mount once. Build the next procedures before publishing them. Keep database
//! pools and counters in the context factory or Axum state so they outlive a swap.
//! Each generation has its own procedures, shutdown signal and in-flight counts.
//! The endpoint shares mutation and inline read permits and trace IDs across swaps.
//!
//! ```
//! use rspc_axum::Endpoint;
//! use std::{sync::{Arc, atomic::{AtomicUsize, Ordering}}, time::Duration};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let build = |version: u32| {
//!     rspc::Router::new()
//!         .procedure("read", rspc::Procedure::builder::<String>().query(
//!             move |count: Arc<AtomicUsize>, ()| async move {
//!                 Ok((version, count.load(Ordering::SeqCst)))
//!             },
//!         ))
//!         .build()
//!         .map(|(procedures, _)| procedures)
//!         .map_err(|errors| format!("{errors:?}"))
//! };
//! let count = Arc::new(AtomicUsize::new(0));
//! let (app, mut publisher): (axum::Router, _) =
//!     Endpoint::new(build(1)?, move |()| count.clone()).mount_replaceable("/rpc");
//! // Serve app as usual. Replacement updates every clone.
//! let retired = publisher.replace(build(2)?)?;
//! if !retired.drain_timeout(Duration::from_secs(5)).await {
//!     // Keep the handle to wait again before tearing down resources.
//!     eprintln!("retired generation still busy");
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Drain each retired handle and the final [current generation](ReplacementHandle::shutdown_handle)
//! before stopping the runtime. Incompatible mutation policies require a separate
//! mount after draining. Replacement never retries requests or deduplicates client retries.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

mod endpoint;
mod extractors;
mod response_meta;
mod shutdown;

pub use endpoint::{
    endpoint, Endpoint, IncompatibleMutations, ReplacementHandle, SingleFlight, DEFAULT_BODY_LIMIT,
    DEFAULT_KEEP_ALIVE, DEFAULT_MAX_CONCURRENT_MUTATIONS, DEFAULT_RESPONSE_LIMIT,
    DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT,
};
pub use extractors::TCtxFunc;
pub use response_meta::{ResponseMeta, ResponseMetaError};
pub use shutdown::ShutdownHandle;
