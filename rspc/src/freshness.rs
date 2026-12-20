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
//!
//! # Tag fields and your own ID types
//!
//! A variant field must implement [`TagSegment`]. Strings, booleans, integers, `char`, nested
//! tag enums and `&`, `Box`, `Rc` and `Arc` pointers to them already do. Enable the `uuid`
//! feature of `rspc` to use `uuid::Uuid` fields.
//!
//! Implement [`TagSegment`] for an ID newtype to use it as a field without unwrapping it at
//! every call site. See the trait for the rules an implementation must follow.
//! ```
//! use rspc::freshness::{Tag, TagPath, TagSegment};
//!
//! struct Slug(String);
//!
//! impl TagSegment for Slug {
//!     fn write_segment(&self, out: &mut TagPath) {
//!         out.push_segment(&self.0);
//!     }
//! }
//!
//! #[derive(rspc::Tag)]
//! enum PostTag {
//!     #[tag(all)]
//!     All,
//!     Slug(Slug),
//! }
//!
//! assert_eq!(PostTag::Slug(Slug("a/b".into())).canonical_key(), "PostTag/Slug/a%2Fb");
//! ```
//!
//! Floats are not valid tag fields, because equal floats can print differently:
//! ```compile_fail
//! #[derive(rspc::Tag)]
//! enum PriceTag {
//!     Above(f64),
//! }
//! ```

use std::{convert::Infallible, time::Duration};

use futures_util::StreamExt;
use rspc_procedure::freshness::FreshnessRuntime;
use serde::{Deserialize, Serialize};
use specta::Type;

pub use rspc_macros::Tag;
pub use rspc_procedure::freshness::{
    BoxFuture, ChangeEvent, ChangeListener, ChangeLog, ChangeLogError, DEFAULT_CHANGE_BYTE_BUDGET,
    DEFAULT_MAX_TAGS, FreshnessScope, InMemoryChangeLog, InvalidFreshnessScope, MAX_REVISION_SEQ,
    PreparedChange, QueryFreshness, ReplayResult, Revision, SharedChangeLog, SubscriptionGuard,
    Tag, TagPath, TagSegment, conformance,
};

/// Wire shape of a [`ChangeEvent`] delivered inside [`ChangeFeedEvent::Change`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ChangeFeedDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evict: Vec<String>,
}

impl From<ChangeEvent> for ChangeFeedDelta {
    fn from(ev: ChangeEvent) -> Self {
        Self {
            scope: ev.scope,
            from: ev.from,
            rev: ev.rev,
            tags: ev.tags,
            evict: ev.evict,
        }
    }
}

/// Live freshness change-feed item yielded by [`change_feed()`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ChangeFeedEvent {
    Ready {
        scope: String,
        rev: String,
    },
    Change {
        #[specta(inline)]
        event: ChangeFeedDelta,
    },
    Resync {
        scope: String,
        rev: String,
    },
}

impl From<rspc_procedure::freshness::ChangeFeedEvent> for ChangeFeedEvent {
    fn from(ev: rspc_procedure::freshness::ChangeFeedEvent) -> Self {
        match ev {
            rspc_procedure::freshness::ChangeFeedEvent::Ready { scope, rev } => {
                Self::Ready { scope, rev }
            }
            rspc_procedure::freshness::ChangeFeedEvent::Change { event } => Self::Change {
                event: event.into(),
            },
            rspc_procedure::freshness::ChangeFeedEvent::Resync { scope, rev } => {
                Self::Resync { scope, rev }
            }
        }
    }
}

type ChangeFeedOutputStream = futures_util::stream::Map<
    rspc_procedure::freshness::ChangeFeedStream,
    fn(
        Result<(Option<String>, rspc_procedure::freshness::ChangeFeedEvent), ChangeLogError>,
    ) -> Result<crate::Tracked<ChangeFeedEvent>, crate::Fault<Infallible>>,
>;

fn map_feed_item(
    item: Result<(Option<String>, rspc_procedure::freshness::ChangeFeedEvent), ChangeLogError>,
) -> Result<crate::Tracked<ChangeFeedEvent>, crate::Fault<Infallible>> {
    match item {
        Ok((Some(id), ev)) => Ok(crate::Tracked::new(id, ChangeFeedEvent::from(ev))),
        Ok((None, ev)) => Ok(crate::Tracked::untracked(ChangeFeedEvent::from(ev))),
        Err(err) => Err(crate::internal(err).into()),
    }
}

/// Built-in resumable subscription procedure that streams scoped freshness changes
/// (`ready`, `change`, `resync`) from the router's configured [`ChangeLog`].
///
/// Mount inside any router group that binds [`crate::Router::freshness_scope`]; the feed
/// automatically inherits all surrounding auth middleware, [`crate::ContextHeader`] parsers,
/// scope partitioning, timeouts, observability, and graceful shutdown across Axum, Tauri, and
/// [`crate::TestCaller`].
///
/// ```rust
/// use rspc::{Freshness, FreshnessScope, Router, freshness::change_feed};
///
/// let (_procedures, _types) = Router::<()>::new()
///     .freshness(Freshness::in_memory())
///     .freshness_scope(|_| Some(FreshnessScope::shared()))
///     .procedure("changes", change_feed())
///     .build()
///     .unwrap();
/// ```
#[track_caller]
pub fn change_feed<TCtx: Send + 'static>()
-> crate::Subscription<TCtx, (), ChangeFeedEvent, crate::Fault<Infallible>> {
    let builder = crate::Procedure::<TCtx, (), crate::Stream<ChangeFeedOutputStream>>::builder::<
        crate::Fault<Infallible>,
    >();
    let mut erased = (builder.build)(
        crate::ProcedureKind::Subscription,
        crate::middleware::LayerMeta::default(),
        crate::procedure::call_handler(
            move |_ctx: TCtx, (): (), meta: crate::ProcedureMeta| async move {
                let deps = meta.deps.as_ref().ok_or_else(|| {
                    crate::Fault::from(crate::internal(ChangeLogError::new(
                        "change_feed requires a router configured with Freshness::with_changelog",
                    )))
                })?;
                let changelog =
                    rspc_procedure::freshness::__private::changelog(deps).ok_or_else(|| {
                        crate::Fault::from(crate::internal(ChangeLogError::new(
                            "change_feed requires a stateful ChangeLog",
                        )))
                    })?;
                let scope = deps.scope().ok_or_else(|| {
                    crate::Fault::from(crate::internal(ChangeLogError::new(
                        "change_feed requires freshness_scope to return Some(FreshnessScope)",
                    )))
                })?;
                let stream = rspc_procedure::freshness::open_change_feed(
                    changelog,
                    scope.to_owned(),
                    meta.last_event_id(),
                )
                .await
                .map_err(|err| crate::Fault::from(crate::internal(err)))?;
                Ok::<_, crate::Fault<Infallible>>(crate::Stream(
                    stream.map(map_feed_item as fn(_) -> _),
                ))
            },
        ),
    );
    erased.freshness.is_change_feed = true;
    crate::Procedure::from_erased(erased)
}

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
///
/// Configure the change log here. Select each call's partition with
/// [`crate::Router::freshness_scope`] or [`crate::middleware::Layer::freshness_scope`].
#[derive(Debug)]
pub struct Freshness(pub(crate) FreshnessRuntime);

impl Freshness {
    /// Zero-RAM stateless freshness: emits `etag`, `tags`, and `maxAgeMs` on queries, `change`
    /// tags on mutations, supports conditional `X-Rspc-Etag` (`unchanged: true`) and SFM without
    /// maintaining a server-side revision log.
    pub fn stateless() -> Self {
        Self(FreshnessRuntime::default())
    }

    /// Stateful freshness backed by a bounded LRU/TTL [`InMemoryChangeLog`] with scoped
    /// `epoch:rev` causal tracking.
    ///
    /// Each query and mutation needs one explicit scope binding.
    pub fn in_memory() -> Self {
        Self::with_changelog(InMemoryChangeLog::new())
    }

    /// Stateful freshness backed by any [`ChangeLog`] (e.g. a shared `Arc<InMemoryChangeLog>`,
    /// [`SharedChangeLog`], or a custom Postgres / SQLite / Redis backend).
    ///
    /// Each query and mutation needs one explicit scope binding.
    pub fn with_changelog(changelog: impl ChangeLog) -> Self {
        Self(FreshnessRuntime {
            changelog: Some(SharedChangeLog::new(changelog)),
            ..Default::default()
        })
    }

    /// Cap wire tags emitted per query/mutation before collapsing to ancestor prefixes or `"*"`.
    pub fn max_tags(mut self, max: usize) -> Self {
        self.0.max_tags = max.max(1);
        self
    }
}
