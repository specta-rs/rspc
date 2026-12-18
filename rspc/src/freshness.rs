//! End-to-end cache freshness: enum-only hierarchical [`Tag`]s, request-scoped [`Deps`],
//! stateless `etag`s, and causal `epoch:rev` [`ChangeLog`]s.
//!
//! # Enum-only tags (strings and structs are forbidden at compile time)
//!
//! Raw strings cannot be passed to [`Deps`] or `.reads(...)` / `.writes(...)`:
//! ```compile_fail
//! fn bad(deps: rspc::Deps) {
//!     deps.read("todos");
//! }
//! ```
//!
//! Owned `String`s are also rejected:
//! ```compile_fail
//! fn bad(deps: rspc::Deps) {
//!     deps.write(String::from("todos"));
//! }
//! ```
//!
//! `#[derive(rspc::Tag)]` rejects structs and unions:
//! ```compile_fail
//! #[derive(rspc::Tag)]
//! struct NotAnEnum {
//!     id: u32,
//! }
//! ```
//!
//! Valid enum tags compose hierarchically with `#[tag(all)]` and nested enums:
//! ```
//! #[derive(rspc::Tag)]
//! enum TodoTag {
//!     #[tag(all)]
//!     All,
//!     Id(u32),
//! }
//!
//! #[derive(rspc::Tag)]
//! enum AppTag {
//!     Todos(TodoTag),
//!     Profile(u32),
//! }
//!
//! let _ = rspc::Router::<()>::new()
//!     .procedure("list", rspc::query(|_: ()| async { Ok::<_, String>(()) }).reads([AppTag::Todos(TodoTag::All)]))
//!     .procedure("edit", rspc::mutation(|_: ()| async { Ok::<_, String>(()) }).writes([AppTag::Todos(TodoTag::Id(7))]));
//! ```

use std::{fmt, sync::Arc, time::Duration};

pub use rspc_macros::Tag;
pub use rspc_procedure::freshness::{
    BoxFuture, ChangeEvent, ChangeListener, ChangeLog, ChangeLogError, DEFAULT_CHANGE_BYTE_BUDGET,
    DEFAULT_MAX_TAGS, InMemoryChangeLog, MAX_REVISION_SEQ, PreparedChange, QueryFreshness,
    ReplayResult, Revision, SharedChangeLog, SubscriptionGuard, Tag, TagSegment, conformance,
};

#[doc(hidden)]
pub mod __private {
    pub use rspc_procedure::freshness::{__private::SealedTag, Tag, TagPath, TagSegment};
}

/// Request-scoped dependency recorder extracted by handlers (`async fn(ctx, input, deps: Deps)`)
/// or accessed from middleware via [`crate::ProcedureMeta::deps`].
///
/// Public methods only accept enum-derived [`Tag`] values — raw strings are rejected at compile time.
#[derive(Clone, Default, Debug)]
pub struct Deps(pub(crate) rspc_procedure::freshness::Deps);

impl Deps {
    pub(crate) fn from_raw(inner: rspc_procedure::freshness::Deps) -> Self {
        Self(inner)
    }

    pub(crate) fn detached() -> Self {
        Self(rspc_procedure::freshness::Deps::new())
    }

    /// The freshness partition scope extracted for this call (e.g. `Some("org:acme")`), if any.
    pub fn scope(&self) -> Option<&str> {
        self.0.scope()
    }

    /// Non-destructively snapshot pending static + dynamic writes/evicts into a bounded
    /// [`PreparedChange`] to persist inside your database transaction.
    ///
    /// Returns `None` if unscoped, empty, or backed by a non-transactional [`ChangeLog`].
    pub fn pending_change(&self) -> Option<PreparedChange> {
        self.0.pending_change()
    }

    /// Register a [`ChangeEvent`] already persisted inside your database transaction.
    ///
    /// Infallible and self-healing: skips re-recording those tags post-handler, triggers the
    /// advisory [`ChangeLog::on_committed`] wakeup, and degrades safely to conservative
    /// invalidation if anything in the event is mismatched or invalid.
    pub fn mark_committed(&self, event: ChangeEvent) {
        self.0.mark_committed(event);
    }

    /// Record a read dependency tag (queries).
    pub fn read(&self, tag: impl Tag) {
        self.0.read(tag);
    }

    /// Record multiple read dependency tags (queries).
    pub fn read_all<T: Tag>(&self, tags: impl IntoIterator<Item = T>) {
        self.0.read_all(tags);
    }

    /// Record a write invalidation tag (mutations). Released only on `Ok`.
    pub fn write(&self, tag: impl Tag) {
        self.0.write(tag);
    }

    /// Record multiple write invalidation tags (mutations). Released only on `Ok`.
    pub fn write_all<T: Tag>(&self, tags: impl IntoIterator<Item = T>) {
        self.0.write_all(tags);
    }

    /// Record an immediate cache eviction tag (mutations, e.g. deleting a resource). Released only
    /// on `Ok`.
    pub fn evict(&self, tag: impl Tag) {
        self.0.evict(tag);
    }

    /// Record multiple cache eviction tags (mutations).
    pub fn evict_all<T: Tag>(&self, tags: impl IntoIterator<Item = T>) {
        self.0.evict_all(tags);
    }

    /// Declare a maximum age for time-dependent queries (e.g. `WHERE due_at < NOW()`).
    pub fn max_age(&self, duration: Duration) {
        self.0.max_age(duration);
    }

    /// Mark this query read as unversioned (e.g. read from a lagging replica) so `rev` is omitted.
    pub fn unversioned(&self) {
        self.0.unversioned();
    }
}

/// Router-level freshness configuration attached via [`crate::Router::freshness`].
pub struct Freshness<TCtx> {
    pub(crate) changelog: Option<SharedChangeLog>,
    pub(crate) scope_extractor: Option<rspc_procedure::freshness::ScopeExtractor<TCtx>>,
    pub(crate) max_tags: usize,
}

impl<TCtx> fmt::Debug for Freshness<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Freshness")
            .field("has_changelog", &self.changelog.is_some())
            .field("has_scope_extractor", &self.scope_extractor.is_some())
            .field("max_tags", &self.max_tags)
            .finish()
    }
}

impl<TCtx> Freshness<TCtx> {
    /// Zero-RAM stateless freshness: emits `etag`, `tags`, and `maxAgeMs` on queries, `change`
    /// tags on mutations, supports conditional `X-Rspc-Etag` (`unchanged: true`) and SFM without
    /// maintaining a server-side revision log.
    pub fn stateless() -> Self {
        Self {
            changelog: None,
            scope_extractor: None,
            max_tags: DEFAULT_MAX_TAGS,
        }
    }

    /// Stateful freshness backed by a bounded LRU/TTL [`InMemoryChangeLog`] with scoped
    /// `epoch:rev` causal tracking.
    ///
    /// Defaults to a single `"default"` scope; call [`Self::scope`] for multi-tenant isolation.
    pub fn in_memory() -> Self {
        Self::with_changelog(InMemoryChangeLog::new())
    }

    /// Stateful freshness backed by any [`ChangeLog`] (e.g. a shared `Arc<InMemoryChangeLog>`,
    /// [`SharedChangeLog`], or a custom Postgres / SQLite / Redis backend).
    ///
    /// Defaults to a single `"default"` scope; call [`Self::scope`] for multi-tenant isolation
    /// (strongly recommended for database-backed per-scope counter logs).
    pub fn with_changelog(changelog: impl ChangeLog) -> Self {
        Self {
            changelog: Some(SharedChangeLog::new(changelog)),
            scope_extractor: Some(Arc::new(|_| Some("default".to_owned()))),
            ..Self::stateless()
        }
    }

    /// Extract the freshness cache partition scope (e.g. `format!("org:{}", ctx.org_id)`) from
    /// the request context.
    ///
    /// Returning `None` leaves that individual call unscoped / unversioned.
    pub fn scope(
        mut self,
        extract: impl Fn(&TCtx) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.scope_extractor = Some(Arc::new(extract));
        self
    }

    /// Cap wire tags emitted per query/mutation before collapsing to ancestor prefixes or `"*"`.
    pub fn max_tags(mut self, max: usize) -> Self {
        self.max_tags = max.max(1);
        self
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        rspc_procedure::freshness::FreshnessRuntime,
        Option<rspc_procedure::freshness::ScopeExtractor<TCtx>>,
    ) {
        (
            rspc_procedure::freshness::FreshnessRuntime {
                changelog: self.changelog,
                max_tags: self.max_tags,
            },
            self.scope_extractor,
        )
    }
}
