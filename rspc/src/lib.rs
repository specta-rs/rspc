//! rspc is a framework for building typesafe web backends in Rust.
//!
//! Powered by [Specta](https://docs.rs/specta)'s powerful language exporting, rspc comes with integrations for [Axum](https://docs.rs/axum) and [Tauri](https://docs.rs/tauri) out of the box. This project brings the next level developer experience inspired by [tRPC](https://trpc.io) to your Rust stack.
//!
//! ## WARNING
//!
//! Checkout the official docs at <https://rspc.dev>. This documentation is generally written **for authors of middleware and adapter**.
//!
// #![forbid(unsafe_code)] // TODO
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

#[cfg(feature = "contract-diff")]
#[cfg_attr(docsrs, doc(cfg(feature = "contract-diff")))]
pub mod diff;
pub mod freshness;
pub mod middleware;

mod cursor;
mod error;
mod extension;
mod handler;
mod languages;
mod manifest;
mod procedure;
mod reference;
mod resume;
mod router;
mod serde_format;
mod stream;
pub mod testing;
mod types;

pub use cursor::{Cursor, CursorBuilder, CursorInitial, CursorPath, ResolvedCursor, TypedCursor};
pub use error::{Error, Failure, Fault, Internal, internal};
pub use extension::Extension;
pub use freshness::{
    __private, ChangeFeedEvent, Deps, Freshness, FreshnessScope, Tag, change_feed,
};
pub use handler::{ProcedureTarget, Route, mutation, query, subscription};
#[allow(unused)]
pub use languages::*;
pub use manifest::{HttpContextBinding, HttpContextBindings, OperationManifest};
pub use procedure::{
    ErasedProcedure, Many, Procedure, ProcedureBuilder, ProcedureMeta, ResolverInput,
    ResolverOutput, Single, StreamItem, TrackedItem,
};
pub use reference::{
    Call, Mutation, MutationKind, ProcedureExt, ProcedureRef, Query, QueryKind, Subscription,
    SubscriptionKind, Unary,
};
pub use resume::{LastEventId, Tracked};
pub use router::{LayeredRouter, Router, RouterBuildError, RouterPlan};
pub use rspc_procedure::{
    CallContext, ContextArg, ContextEntry, ContextErrorReason, ContextSpec, MAX_CONTEXT_BYTES,
    MAX_CONTEXT_ENTRIES, MAX_CONTEXT_VALUE_BYTES, ParsedContext, PrepareError, PreparedCall,
    is_valid_context_key, is_valid_context_value,
};
pub use specta::FormatError;
pub use stream::Stream;
pub use testing::{TestCaller, TestError, TestItem, TestSubscription};
pub use types::{ProcedureInfo, Types};

// We only re-export types that are useful for a general user.
pub use rspc_procedure::{
    CallEvent, CallObserver, CallOutcome, DynInput, MAX_EVENT_ID_BYTES, ProcedureError,
    ProcedureKind, ProcedureStream, Procedures, ResolverError, SingleFlightSummary, State,
    is_valid_event_id,
};

// TODO: Potentially remove these once Axum stuff is sorted.
pub use rspc_procedure::{DynOutput, ProcedureStreamMap};
