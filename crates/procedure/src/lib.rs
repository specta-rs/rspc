//! Interface for a single type-erased operation that the server can execute.
//!
//! HTTP integrations should prefer to depend on this crate instead of `rspc`.
//!
//! TODO: Describe all the types and why the split?
//! TODO: This is kinda like `tower::Service`
//! TODO: Why this crate doesn't depend on Specta.
//! TODO: Discuss the traits that need to be layered on for this to be useful.
//! TODO: Discuss how middleware don't exist here.
//!
//! TODO: Results must be `'static` because they have to escape the closure.
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

mod context_header;
mod dyn_input;
mod dyn_output;
mod error;
pub mod freshness;
mod kind;
mod logger;
mod procedure;
mod procedures;
mod resume;
mod state;
mod stream;

pub use context_header::{
    ContextHeader, ContextHeaderFailure, ContextHeaderParseError, ContextHeaderParser,
    ContextHeaderSpec, FromContextHeader, HeaderLookup, HeaderLookupResult, ParsedContextHeaders,
    RegisteredContextHeader, is_reserved_header_name, is_valid_context_key, is_valid_field_value,
    is_valid_header_name, parse_context_headers,
};
pub use dyn_input::DynInput;
pub use dyn_output::DynOutput;
pub use error::{DeserializeError, DowncastError, ProcedureError, ResolverError};
pub use kind::ProcedureKind;
pub use logger::{CallEvent, CallObserver, CallOutcome};
pub use procedure::{
    ConcurrencyLimit, ConcurrencyLimiter, ConcurrencyPermit, Procedure, ProcedureFreshness,
    ProcedurePolicy,
};
pub use procedures::Procedures;
pub use resume::{MAX_EVENT_ID_BYTES, is_valid_event_id, parse_last_event_id};
pub use state::State;
pub use stream::{ProcedureStream, ProcedureStreamMap, StreamFreshness};
