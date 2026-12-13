//! `rspc-devtools`: Schema introspection, redacted trace ring buffer, and runtime latency stats
//! for [`rspc`].
//!
//! Mounts read-only introspection procedures (`~rspc.devtools.schema`, `~rspc.devtools.procedure`,
//! `~rspc.devtools.traces`, `~rspc.devtools.stats`) on a built [`Procedures`] router and provides
//! a [`CallObserver`] with automatic secret redaction and rolling latency percentiles
//! (`p50`/`p95`/`p99`).
//!
//! **Security warning**: Devtools exposes internal failure diagnostics (caught panic payloads,
//! serialization errors, source paths, and redacted trace previews). Mount only in local
//! development or behind trusted operator authentication.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true",
    html_favicon_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true"
)]

mod schema;
mod store;
mod types;

use std::sync::Arc;

use rspc::Types;
use rspc_procedure::{
    CallObserver, DeserializeError, Procedure, ProcedureError, ProcedureKind, ProcedureStream,
    Procedures,
};

pub use schema::{build_schema, procedure_schema_bundle};
pub use store::{DevtoolsConfig, DevtoolsStore, DEFAULT_TRACE_CAPACITY};
pub use types::{
    ContextHeaderMetadata, DevtoolsSchema, PolicyMetadata, ProcedureSchema, ProcedureStats,
    SourceLocation, TraceEntry, TraceFilter,
};

/// Built-in procedure key serving the full [`DevtoolsSchema`] JSON catalog.
pub const DEVTOOLS_SCHEMA_KEY: &str = "~rspc.devtools.schema";
/// Built-in procedure key serving one procedure's JSON Schema bundle with minimal transitive `$defs`.
pub const DEVTOOLS_PROCEDURE_KEY: &str = "~rspc.devtools.procedure";
/// Built-in procedure key serving filtered recent [`TraceEntry`] records.
pub const DEVTOOLS_TRACES_KEY: &str = "~rspc.devtools.traces";
/// Built-in procedure key serving rolling [`ProcedureStats`] latencies and error rates.
pub const DEVTOOLS_STATS_KEY: &str = "~rspc.devtools.stats";

/// Builder for attaching devtools to a built [`Procedures`] router.
pub struct Devtools<'a, TCtx> {
    procedures: Procedures<TCtx>,
    types: &'a Types,
    config: DevtoolsConfig,
}

impl<'a, TCtx: Send + Sync + 'static> Devtools<'a, TCtx> {
    /// Start configuring devtools for `procedures` and its exported `types`.
    pub fn new(procedures: impl Into<Procedures<TCtx>>, types: &'a Types) -> Self {
        Self {
            procedures: procedures.into(),
            types,
            config: DevtoolsConfig::default(),
        }
    }

    /// Replace the [`DevtoolsConfig`].
    pub fn config(mut self, config: DevtoolsConfig) -> Self {
        self.config = config;
        self
    }

    /// Set the maximum number of recent traces retained in the ring buffer (default 500).
    pub fn capacity(mut self, capacity: usize) -> Self {
        self.config = self.config.capacity(capacity);
        self
    }

    /// Replace the list of case-insensitive field substrings redacted in stored trace previews.
    pub fn redact_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config = self.config.redact_keys(keys);
        self
    }

    /// Append an additional case-insensitive field substring to redact in stored trace previews.
    pub fn add_redact_key(mut self, key: impl Into<String>) -> Self {
        self.config = self.config.add_redact_key(key);
        self
    }

    /// Build the [`DevtoolsSchema`], mount `~rspc.devtools.{schema,procedure,traces,stats}` onto
    /// the router, and return `(procedures, DevtoolsHandle)`.
    pub fn mount(mut self) -> (Procedures<TCtx>, DevtoolsHandle) {
        let schema = Arc::new(build_schema(&self.procedures, self.types));
        let store = Arc::new(DevtoolsStore::new(self.config, &schema));

        let schema_proc = Arc::clone(&schema);
        self.procedures.insert(
            DEVTOOLS_SCHEMA_KEY.into(),
            Procedure::new(ProcedureKind::Query, move |_ctx, _input| {
                let snapshot = (*schema_proc).clone();
                ProcedureStream::from_future(async move { Ok(snapshot) })
            }),
        );

        let schema_one = Arc::clone(&schema);
        self.procedures.insert(
            DEVTOOLS_PROCEDURE_KEY.into(),
            Procedure::new(ProcedureKind::Query, move |_ctx, input| {
                let key: String = match input.deserialize() {
                    Ok(v) => v,
                    Err(err) => {
                        return ProcedureStream::from(ProcedureError::Deserialize(
                            DeserializeError::custom(err),
                        ));
                    }
                };
                let bundle = procedure_schema_bundle(&schema_one, &key);
                ProcedureStream::from_future(async move { Ok(bundle) })
            }),
        );

        let store_traces = Arc::clone(&store);
        self.procedures.insert(
            DEVTOOLS_TRACES_KEY.into(),
            Procedure::new(ProcedureKind::Query, move |_ctx, input| {
                let filter: Option<TraceFilter> = match input.deserialize() {
                    Ok(v) => v,
                    Err(err) => {
                        return ProcedureStream::from(ProcedureError::Deserialize(
                            DeserializeError::custom(err),
                        ));
                    }
                };
                let traces = store_traces.traces(&filter.unwrap_or_default());
                ProcedureStream::from_future(async move { Ok(traces) })
            }),
        );

        let store_stats = Arc::clone(&store);
        self.procedures.insert(
            DEVTOOLS_STATS_KEY.into(),
            Procedure::new(ProcedureKind::Query, move |_ctx, _input| {
                let stats = store_stats.stats();
                ProcedureStream::from_future(async move { Ok(stats) })
            }),
        );

        let handle = DevtoolsHandle { schema, store };
        (self.procedures, handle)
    }
}

/// Mount devtools with default settings (500-entry trace ring buffer, default secret redaction).
pub fn mount<TCtx: Send + Sync + 'static>(
    procedures: impl Into<Procedures<TCtx>>,
    types: &Types,
) -> (Procedures<TCtx>, DevtoolsHandle) {
    Devtools::new(procedures, types).mount()
}

/// Runtime handle to mounted devtools providing the [`CallObserver`] for `Endpoint::observer` and
/// direct schema/trace/stats access.
#[derive(Clone)]
pub struct DevtoolsHandle {
    schema: Arc<DevtoolsSchema>,
    store: Arc<DevtoolsStore>,
}

impl DevtoolsHandle {
    /// Return a [`CallObserver`] to attach to `rspc_axum::Endpoint::observer(...)`.
    pub fn observer(&self) -> Arc<dyn CallObserver> {
        Arc::clone(&self.store) as Arc<dyn CallObserver>
    }

    /// Borrow the generated [`DevtoolsSchema`] catalog.
    pub fn schema(&self) -> &DevtoolsSchema {
        &self.schema
    }

    /// Return the compact JSON Schema bundle (with minimal transitive `$defs`) for one procedure.
    pub fn procedure_schema(&self, key: &str) -> Option<serde_json::Value> {
        procedure_schema_bundle(&self.schema, key)
    }

    /// Query recent traces matching `filter` (newest first).
    pub fn traces(&self, filter: &TraceFilter) -> Vec<TraceEntry> {
        self.store.traces(filter)
    }

    /// Return rolling call counts and p50/p95/p99 latencies per procedure.
    pub fn stats(&self) -> Vec<ProcedureStats> {
        self.store.stats()
    }

    /// Clear all recorded traces and rolling stats.
    pub fn clear_traces(&self) {
        self.store.clear();
    }
}
