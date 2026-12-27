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
//!
//! ## Tower layers around the endpoint
//!
//! Response layers wrap both JSON and long-lived SSE streams, including subscriptions
//! and [`rspc::freshness::change_feed`] streams mounted under the same prefix.
//!
//! ### Timeouts
//!
//! Prefer [`Endpoint::timeout`] for typed `504 Timeout` failures on slow queries and
//! mutations, and [`Endpoint::subscription_setup_timeout`] for subscription setup.
//! Neither ends open streams. Configure `tower_http::timeout` layers accordingly.
//!
//! | Layer | Effect on rspc |
//! | --- | --- |
//! | `TimeoutLayer` | Bounds the time until response headers. It does not end an open stream. A call that is still running gets the layer's status with an empty body, so the client reports a transport error instead of `Timeout`. Set it above the endpoint timeouts. |
//! | `ResponseBodyTimeoutLayer` | Ends a stream when no bytes are sent for the duration. Set [`Endpoint::keep_alive`] (default 15 seconds) below it. |
//! | `ResponseBodyDeadlineLayer` (tower-http 0.7) | Ends every stream at the deadline, however active. Keep it off the endpoint. |
//!
//! `Router::layer` wraps only the routes added before it. To keep a body deadline on
//! the rest of the application, merge the endpoint afterwards:
//!
//! ```
//! # use std::time::Duration;
//! # use tower_http::timeout::ResponseBodyDeadlineLayer;
//! # let (procedures, _) = rspc::Router::<()>::new().build().unwrap();
//! let rpc = rspc_axum::Endpoint::new(procedures, |()| ()).mount("/rspc");
//! let app = axum::Router::new()
//!     .route("/healthz", axum::routing::get(|| async { "ok" }))
//!     .layer(ResponseBodyDeadlineLayer::new(Duration::from_secs(30)))
//!     .merge(rpc);
//! # let _: axum::Router = app;
//! ```
//!
//! ### Compression
//!
//! Since tower-http 0.5.2, `CompressionLayer::new()` skips `text/event-stream`.
//! `compress_when` replaces that predicate, so exclude SSE explicitly.
//!
//! ```
//! # use tower_http::compression::{CompressionLayer, predicate::{NotForContentType, Predicate, SizeAbove}};
//! # let (procedures, _) = rspc::Router::<()>::new().build().unwrap();
//! let compression = CompressionLayer::new().compress_when(
//!     SizeAbove::new(1024).and(NotForContentType::SSE),
//! );
//! let app = rspc_axum::Endpoint::new(procedures, |()| ()).mount("/rspc").layer(compression);
//! # let _: axum::Router = app;
//! ```
//!
//! Otherwise streams can be compressed despite `Cache-Control: no-transform`. Before
//! async-compression 0.4.31, sparse events could stall until the encoder buffer filled.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

#[cfg(feature = "download")]
pub mod download;
mod endpoint;
mod extractors;
mod response_meta;

pub use endpoint::{
    DEFAULT_BODY_LIMIT, DEFAULT_KEEP_ALIVE, DEFAULT_MAX_CONCURRENT_MUTATIONS,
    DEFAULT_MAX_INFINITE_SFM_PAGES, DEFAULT_RESPONSE_LIMIT, DEFAULT_SUBSCRIPTION_SETUP_TIMEOUT,
    Endpoint, ShutdownHandle, SingleFlight, endpoint,
};
pub use extractors::TCtxFunc;
pub use response_meta::{ResponseMeta, ResponseMetaError};
pub use rspc_http::{HttpContext, HttpContextError, HttpMapping, HttpRoutes};

#[cfg(feature = "upload")]
pub mod upload;

#[cfg(any(feature = "upload", feature = "download"))]
fn file_span(req: &axum::extract::Request, kind: &str) -> rspc_procedure::telemetry::CallSpan {
    // Use the registered template, never a request path containing IDs or filenames.
    let key = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("_OTHER", axum::extract::MatchedPath::as_str);
    rspc_procedure::telemetry::CallSpan::rpc(key, kind)
}

#[cfg(any(feature = "upload", feature = "download"))]
pub(crate) fn default_file_mapping<H: rspc_procedure::ContextArg>() -> HttpMapping {
    #[allow(clippy::panic)]
    match HttpContext::new().include_context::<H>().build_mapping() {
        Ok(mapping) => mapping,
        Err(err) => panic!("{err}"),
    }
}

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
