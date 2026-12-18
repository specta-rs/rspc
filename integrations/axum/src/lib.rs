//! rspc-axum: [Axum](https://docs.rs/axum) HTTP + SSE integration for [rspc](https://github.com/specta-rs/rspc).
//!
//! ## Graceful shutdown
//!
//! Signal rspc as Axum stops accepting connections. Axum lets ordinary requests
//! finish. rspc rejects pending subscription setup with 503, ends open streams
//! and stops optional refreshes. Supervised writes can outlive their connections,
//! so wait for them before releasing shared resources.
//!
//! ```
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let (procedures, _) = rspc::Router::<()>::new().build().unwrap();
//! # let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
//! # let stop_signal = std::future::ready(());
//! let (app, rpc) = rspc_axum::Endpoint::new(procedures, |()| ())
//!     .supervise_mutations(true)
//!     .mount_with_shutdown("/rpc");
//! let signal = rpc.clone();
//! axum::serve(listener, app)
//!     .with_graceful_shutdown(async move {
//!         stop_signal.await; // Supplied by the application.
//!         signal.begin_shutdown();
//!     })
//!     .await?;
//! rpc.shutdown().await;
//! // Shared resources such as the database pool can now be closed.
//! # Ok(())
//! # }
//! ```
//!
//! Set timeouts on slow queries and external I/O. If a shutdown wait times out,
//! work may still be running. Await application-owned background tasks separately.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

mod change_feed;
#[cfg(feature = "download")]
pub mod download;
mod endpoint;
mod extractors;
mod response_meta;

pub use change_feed::{ChangeCursor, ChangeFeed, ScopedChangeFeed};
pub use endpoint::{
    DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE, DEFAULT_MAX_CONCURRENT_MUTATIONS,
    DEFAULT_MAX_INFINITE_SFM_PAGES, DEFAULT_RESPONSE_LIMIT, DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT,
    Endpoint, ShutdownHandle, SingleFlight, endpoint,
};
pub use extractors::TCtxFunc;
pub use response_meta::{ResponseMeta, ResponseMetaError};

#[cfg(feature = "upload")]
pub mod upload;

#[cfg(any(feature = "upload", feature = "download"))]
fn static_path(path: &'static str) -> &'static str {
    assert!(
        path.strip_prefix('/')
            .is_some_and(|s| s
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.~".contains(&c)))),
        "expected a static absolute file path with URL-safe segments"
    );
    path
}

#[cfg(all(
    feature = "file-typescript",
    any(feature = "upload", feature = "download")
))]
mod files;
#[cfg(all(
    feature = "file-typescript",
    any(feature = "upload", feature = "download")
))]
pub use files::FileBindings;
