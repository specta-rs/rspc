//! Freshness tags, causal `epoch:rev` change logs, ETag hashing, and cursor-chained infinite SFM.
//!
//! All user-facing tags are enum-only (enforced via the sealed [`Tag`] trait and `#[derive(Tag)]`).
//! Internally, encoded hierarchical tag paths use `%2F`-escaped `/`-delimited segments so prefix
//! matching (`a == b || a.starts_with(b + "/") || b.starts_with(a + "/")`) is collision-proof and
//! identical in both Rust and TypeScript.

#[path = "freshness_conformance.rs"]
pub mod conformance;

use futures_core::Stream;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt,
    future::Future,
    num::{
        NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize, NonZeroU8,
        NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
    },
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Universal scope wildcard tag (matches every tag in the same scope).
pub const WILDCARD_TAG: &str = "*";

/// Default maximum distinct tags emitted per query or mutation before collapsing siblings upward.
pub const DEFAULT_MAX_TAGS: usize = 32;

/// Default serialized byte budget for a mutation's `change` tags + evict lists.
/// Tags are deterministically collapsed upward until they fit, so `change` metadata stays bounded
/// without ever causing a committed mutation to fail response-size checks (`LIM-02`).
pub const DEFAULT_CHANGE_BYTE_BUDGET: usize = 4_096;

/// Default soft cap on active idle scopes kept in [`InMemoryChangeLog`] before LRU eviction.
/// Scopes with live subscribers remain pinned until their subscribers disconnect.
pub const DEFAULT_MAX_SCOPES: usize = 10_000;

/// Default maximum retained events per scope in [`InMemoryChangeLog`].
pub const DEFAULT_MAX_EVENTS_PER_SCOPE: usize = 1_024;

/// Default idle TTL for scopes in [`InMemoryChangeLog`].
pub const DEFAULT_SCOPE_TTL: Duration = Duration::from_secs(15 * 60);

/// Maximum revision sequence number representable identically in Rust (`u64`) and JavaScript
/// (`Number.MAX_SAFE_INTEGER`, `2^53 - 1`).
pub const MAX_REVISION_SEQ: u64 = 9_007_199_254_740_991;

/// Hard bound on pending per-scope live delivery events queued while a drain loop is active.
const MAX_PENDING_DELIVERY_EVENTS: usize = 4_096;

/// Error returned when constructing a [`FreshnessScope`] from an empty or whitespace-only string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InvalidFreshnessScope;

impl fmt::Display for InvalidFreshnessScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("freshness scope must not be empty or whitespace-only")
    }
}

impl std::error::Error for InvalidFreshnessScope {}

/// Validated, non-empty freshness partition scope (for example `"org:acme"`, `"user:42"`,
/// or [`FreshnessScope::shared()`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FreshnessScope(String);

impl FreshnessScope {
    /// Validate a freshness scope partition name.
    ///
    /// Rejects empty and whitespace-only strings, which would collide with unscoped client keys.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidFreshnessScope> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(InvalidFreshnessScope);
        }
        Ok(Self(value))
    }

    /// Explicit shared partition (`"default"`) for single-tenant routers.
    pub fn shared() -> Self {
        Self("default".to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl AsRef<str> for FreshnessScope {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FreshnessScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[doc(hidden)]
pub mod __private {
    /// Sealed marker trait implemented only by `#[derive(Tag)]` on enums.
    pub trait SealedTag {}

    impl<T: SealedTag + ?Sized> SealedTag for &T {}

    /// Bind the call's single effective freshness scope (precedence is resolved at build time).
    pub fn bind_scope(deps: &super::Deps, scope: super::FreshnessScope) {
        if let Some(ctx) = &deps.ctx {
            // Bind outside the assertion: `debug_assert!` does not evaluate its argument in release.
            let bound = ctx.scope.set(scope.into_string());
            debug_assert!(bound.is_ok(), "freshness scope already bound");
        }
    }

    /// Capture the watermark on the same collector the encoder will finalize.
    pub fn capture_head(
        deps: &super::Deps,
    ) -> Option<impl Future<Output = Result<(), super::ChangeLogError>> + Send + use<>> {
        use super::ChangeLog;
        let ctx = deps.ctx.as_ref()?;
        let log = ctx.changelog.as_ref()?;
        let scope = ctx.scope.get()?;
        if deps.lock().unversioned {
            return None;
        }
        let (log, scope, deps) = (log.clone(), scope.clone(), deps.clone());
        Some(async move {
            let rev = log.head(&scope).await?;
            deps.lock().rev = Some(rev);
            Ok(())
        })
    }

    /// Internal router binding hook for pre-validated enum static read tags.
    pub fn push_static_read(deps: &super::Deps, canonical: String) {
        deps.lock().reads.push(canonical);
    }

    /// Internal router binding hook for pre-validated enum static write tags.
    pub fn push_static_write(deps: &super::Deps, canonical: String) {
        deps.lock().writes.push(canonical);
    }

    /// Internal router binding hook for pre-validated enum static eviction tags.
    pub fn push_static_evict(deps: &super::Deps, canonical: String) {
        deps.lock().evicts.push(canonical);
    }

    /// Access the router's configured [`super::SharedChangeLog`] for built-in change-feed subscriptions.
    pub fn changelog(deps: &super::Deps) -> Option<super::SharedChangeLog> {
        deps.ctx.as_ref()?.changelog.clone()
    }
}

/// Builds a hierarchical [`Tag`] from the raw values supplied by [`TagSegment`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TagPath {
    segments: Vec<String>,
}

impl TagPath {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a raw value, escaping `%` and `/` exactly once to prevent forged separators.
    pub fn push_segment(&mut self, seg: impl AsRef<str>) {
        self.segments.push(escape_segment(seg.as_ref()));
    }

    /// The escaped segments appended so far.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// Join the segments into the wire/storage key. An empty path is the wildcard `"*"`.
    pub fn into_wire(self) -> String {
        if self.segments.is_empty() {
            WILDCARD_TAG.to_owned()
        } else {
            self.segments.join("/")
        }
    }
}

/// Escape `%` and `/` inside a single tag segment.
pub fn escape_segment(raw: &str) -> String {
    if !raw.contains('%') && !raw.contains('/') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            c => out.push(c),
        }
    }
    out
}

/// Sealed enum-only freshness tag.
///
/// Derive with `#[derive(rspc::Tag)]` on an enum. Raw strings and structs cannot implement `Tag`.
pub trait Tag: __private::SealedTag {
    /// Root namespace name of this tag enum.
    const ROOT_NAME: &'static str;

    /// Encode this tag's canonical hierarchical segments into `out`.
    fn write_tag(&self, out: &mut TagPath);

    /// Encode this tag as its canonical wire/storage key (e.g. `"TodoTag/Project/A"`).
    fn canonical_key(&self) -> String {
        let mut path = TagPath::new();
        self.write_tag(&mut path);
        path.into_wire()
    }
}

impl<T: Tag + ?Sized> Tag for &T {
    const ROOT_NAME: &'static str = T::ROOT_NAME;

    fn write_tag(&self, out: &mut TagPath) {
        (**self).write_tag(out);
    }
}

/// Valid payload field inside a `#[derive(Tag)]` enum variant.
///
/// Supports strings, booleans, integers (including `NonZero*`), `char`, derived tag enums,
/// and `&`, `Box`, `Rc` or `Arc` around any segment. Enable `uuid` for `uuid::Uuid`.
/// Floats lack a canonical spelling. Equal zeros print as `0` and `-0`, and `NaN != NaN`.
///
/// For ID structs, implement this trait manually. Pass raw text to [`TagPath::push_segment`]
/// or delegate to the wrapped value.
///
/// ```
/// use rspc_procedure::freshness::{TagPath, TagSegment};
///
/// struct OrderId(u64);
///
/// impl TagSegment for OrderId {
///     fn write_segment(&self, out: &mut TagPath) {
///         self.0.write_segment(out);
///     }
/// }
/// ```
///
/// Invalidation compares encoded text. Normalize equal IDs to the same segment and
/// keep distinct IDs distinct. Clients and change logs require stable encoding across
/// processes and releases. Write one segment per ID unless you intend a hierarchy
/// where a shorter prefix matches every descendant.
pub trait TagSegment {
    /// Append this value's canonical segments to `out`.
    fn write_segment(&self, out: &mut TagPath);
}

macro_rules! impl_pointer_segment {
    ($($ptr:ty),*) => {
        $(
            impl<T: TagSegment + ?Sized> TagSegment for $ptr {
                fn write_segment(&self, out: &mut TagPath) {
                    (**self).write_segment(out);
                }
            }
        )*
    };
}

impl_pointer_segment!(&T, Box<T>, Rc<T>, Arc<T>);

impl TagSegment for str {
    fn write_segment(&self, out: &mut TagPath) {
        out.push_segment(self);
    }
}

impl TagSegment for String {
    fn write_segment(&self, out: &mut TagPath) {
        out.push_segment(self.as_str());
    }
}

impl TagSegment for Cow<'_, str> {
    fn write_segment(&self, out: &mut TagPath) {
        out.push_segment(self.as_ref());
    }
}

impl TagSegment for bool {
    fn write_segment(&self, out: &mut TagPath) {
        out.push_segment(if *self { "true" } else { "false" });
    }
}

impl TagSegment for char {
    fn write_segment(&self, out: &mut TagPath) {
        let mut buf = [0u8; 4];
        out.push_segment(self.encode_utf8(&mut buf));
    }
}

/// Uses the same lowercase hyphenated text as UUID display and JSON serialization.
#[cfg(feature = "uuid")]
#[cfg_attr(docsrs, doc(cfg(feature = "uuid")))]
impl TagSegment for uuid::Uuid {
    fn write_segment(&self, out: &mut TagPath) {
        let mut buf = uuid::Uuid::encode_buffer();
        out.push_segment(self.as_hyphenated().encode_lower(&mut buf));
    }
}

macro_rules! impl_int_segment {
    ($($ty:ty),* $(,)?) => {
        $(
            impl TagSegment for $ty {
                fn write_segment(&self, out: &mut TagPath) {
                    out.push_segment(self.to_string());
                }
            }
        )*
    };
}

impl_int_segment!(
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    NonZeroU8,
    NonZeroU16,
    NonZeroU32,
    NonZeroU64,
    NonZeroU128,
    NonZeroUsize,
    NonZeroI8,
    NonZeroI16,
    NonZeroI32,
    NonZeroI64,
    NonZeroI128,
    NonZeroIsize,
);

/// Symmetric hierarchical prefix matcher over canonical wire tags.
///
/// - `"*"` matches everything.
/// - `"TodoTag/Project/A"` matches `"TodoTag/Project/A"` and `"TodoTag/Project/A/Rows/false"`,
///   and does NOT match `"TodoTag/Project/A2"`.
pub fn tag_matches(a: &str, b: &str) -> bool {
    if a == WILDCARD_TAG || b == WILDCARD_TAG || a == b {
        return true;
    }
    a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

/// Returns `true` if any read tag matches any write/evict tag.
pub fn tags_hit(reads: &[String], writes: &[String]) -> bool {
    reads
        .iter()
        .any(|r| writes.iter().any(|w| tag_matches(r, w)))
}

/// Deduplicate, prune ancestor-subsumed tags, and deterministically collapse siblings upward if
/// count exceeds `max_tags`.
///
/// Collapsing only widens coverage, so soundness is preserved even on high-cardinality lists.
pub fn normalize_and_collapse_tags(tags: Vec<String>, max_tags: usize) -> Vec<String> {
    let max_tags = max_tags.max(1);
    let mut set: BTreeSet<String> = tags.into_iter().filter(|t| !t.is_empty()).collect();
    if set.is_empty() {
        return Vec::new();
    }
    if set.contains(WILDCARD_TAG) {
        return vec![WILDCARD_TAG.to_owned()];
    }

    // Remove tags subsumed by a shorter ancestor prefix already in the set.
    let pruned: Vec<String> = set
        .iter()
        .filter(|tag| {
            !set.iter().any(|other| {
                other.len() < tag.len()
                    && tag
                        .strip_prefix(other.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .cloned()
        .collect();
    set = pruned.into_iter().collect();

    while set.len() > max_tags {
        // Deterministically find the deepest parent prefix shared by multiple entries (breaking
        // ties lexicographically so identical tag sets always collapse identically).
        let mut parent_counts: BTreeMap<String, usize> = BTreeMap::new();
        for tag in &set {
            if let Some((parent, _)) = tag.rsplit_once('/') {
                *parent_counts.entry(parent.to_owned()).or_insert(0) += 1;
            }
        }
        let best_parent = parent_counts
            .into_iter()
            .max_by(|(p1, c1), (p2, c2)| {
                (*c1 > 1, p1.matches('/').count(), *c1, std::cmp::Reverse(p1)).cmp(&(
                    *c2 > 1,
                    p2.matches('/').count(),
                    *c2,
                    std::cmp::Reverse(p2),
                ))
            })
            .map(|(p, _)| p);

        let Some(parent) = best_parent else {
            // Even top-level root namespaces exceed `max_tags` -> collapse to universal wildcard.
            return vec![WILDCARD_TAG.to_owned()];
        };
        let prefix = format!("{parent}/");
        set.retain(|t| !t.starts_with(&prefix));
        set.insert(parent);
    }

    set.into_iter().collect()
}

// Use the wire serializer's exact escaping without allocating an oversized JSON buffer.
fn tags_json_bytes(tags: &[String]) -> usize {
    struct Counter(usize);

    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, tags)
        .expect("writing strings to a byte counter cannot fail");
    counter.0
}

fn widen_one_step(mut list: Vec<String>) -> Vec<String> {
    if list.len() > 1 {
        let next_cap = list.len() - 1;
        return normalize_and_collapse_tags(list, next_cap);
    }
    // Single tag still too large: step up one parent segment, or fall back to `"*"`.
    let only = list.pop().unwrap_or_default();
    if let Some((parent, _)) = only.rsplit_once('/') {
        vec![parent.to_owned()]
    } else {
        vec![WILDCARD_TAG.to_owned()]
    }
}

/// Normalize and collapse `(writes, evicts)` to `max_tags` each, and further widen upward if
/// needed so the compact JSON pair `[writes, evicts]` fits in `byte_budget`.
///
/// Widening only expands invalidation/eviction coverage (never drops tags), ensuring bounded
/// wire `change` payloads without ever failing a committed mutation. If even the wildcard
/// pair cannot fit (13 bytes for two nonempty lists), coverage takes precedence.
pub fn collapse_change_to_budget(
    writes: Vec<String>,
    evicts: Vec<String>,
    max_tags: usize,
    byte_budget: usize,
) -> (Vec<String>, Vec<String>) {
    let mut writes = normalize_and_collapse_tags(writes, max_tags);
    let mut evicts = normalize_and_collapse_tags(evicts, max_tags);

    let mut w_bytes = tags_json_bytes(&writes);
    let mut e_bytes = tags_json_bytes(&evicts);
    // Include the outer brackets and comma of the pair.
    while w_bytes.saturating_add(e_bytes).saturating_add(3) > byte_budget {
        let w_can = !writes.is_empty() && !writes.iter().any(|t| t == WILDCARD_TAG);
        let e_can = !evicts.is_empty() && !evicts.iter().any(|t| t == WILDCARD_TAG);
        if !w_can && !e_can {
            break;
        }
        if w_can && (!e_can || w_bytes >= e_bytes) {
            writes = widen_one_step(writes);
            w_bytes = tags_json_bytes(&writes);
        } else {
            evicts = widen_one_step(evicts);
            e_bytes = tags_json_bytes(&evicts);
        }
    }

    (writes, evicts)
}

/// Compute a deterministic, collision-resistant 24-hex-char (96-bit) SHA-256 ETag of JSON bytes.
pub fn compute_etag(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(24);
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    use std::fmt::Write;
    for byte in &digest[..12] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Parsed causal revision token `<epoch>:<seq>`.
///
/// `epoch` MUST match `[A-Za-z0-9_-]+` and `seq` MUST be an unsigned decimal integer in
/// `0..=MAX_REVISION_SEQ` (`2^53 - 1`, matching JS `Number.MAX_SAFE_INTEGER`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub epoch: String,
    pub seq: u64,
}

impl Revision {
    pub fn parse(raw: &str) -> Option<Self> {
        let (epoch, seq_raw) = raw.split_once(':')?;
        if epoch.is_empty()
            || !epoch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return None;
        }
        if seq_raw.is_empty() || !seq_raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let seq = seq_raw.parse::<u64>().ok()?;
        if seq > MAX_REVISION_SEQ {
            return None;
        }
        Some(Self {
            epoch: epoch.to_owned(),
            seq,
        })
    }

    pub fn format(epoch: &str, seq: u64) -> String {
        format!("{epoch}:{seq}")
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.epoch, self.seq)
    }
}

/// Generate a unique epoch identifier that never repeats across server restarts or LRU evictions.
pub fn fresh_epoch() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut x = nanos ^ count.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    format!("{x:016x}")
}

/// Freshness metadata returned alongside a query result (`fresh`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryFreshness {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub etag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
}

/// Change metadata returned by a mutation (`change`) or pushed over a freshness change-feed subscription.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeEvent {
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

impl ChangeEvent {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.evict.is_empty()
    }

    /// Invalidate the whole scope without certifying a revision. Budget the wildcard
    /// together with any evictions, even if the original event only contained evictions.
    pub fn wildcard(scope: Option<String>, evict: Vec<String>, max_tags: usize) -> Self {
        let (tags, evict) = collapse_change_to_budget(
            vec![WILDCARD_TAG.to_owned()],
            evict,
            max_tags,
            DEFAULT_CHANGE_BYTE_BUDGET,
        );
        Self {
            scope,
            tags,
            evict,
            ..Self::default()
        }
    }

    /// Merge two sequential committed/recorded change events into one bounded event.
    /// Widens to an uncertified scope wildcard when scopes or revisions cannot merge cleanly.
    pub fn merge(self, second: Self, max_tags: usize) -> Self {
        let mut tags = self.tags;
        tags.extend(second.tags);
        let mut evict = self.evict;
        evict.extend(second.evict);
        let merged_revs = match (
            self.rev.as_deref().and_then(Revision::parse),
            second.from.as_deref().and_then(Revision::parse),
            second.rev.as_deref().and_then(Revision::parse),
        ) {
            (Some(r1), Some(f2), Some(r2))
                if self.scope == second.scope
                    && r1.epoch == f2.epoch
                    && f2.epoch == r2.epoch
                    && r2.seq > f2.seq =>
            {
                if f2.seq == r1.seq {
                    // Strictly adjacent: first.from -> second.rev has no missing intervening events.
                    Some((self.from, second.rev))
                } else if f2.seq > r1.seq {
                    // Another writer committed in between; report `second.from` so clients that have
                    // not seen the intervening revision detect the gap and self-heal.
                    Some((second.from, second.rev))
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some((from, rev)) = merged_revs {
            let (tags, evict) =
                collapse_change_to_budget(tags, evict, max_tags, DEFAULT_CHANGE_BYTE_BUDGET);
            Self {
                scope: self.scope,
                from,
                rev,
                tags,
                evict,
            }
        } else {
            Self::wildcard(self.scope.or(second.scope), evict, max_tags)
        }
    }
}

/// Live freshness change-feed item yielded by a resumable `change_feed()` subscription.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ChangeFeedEvent {
    Ready { scope: String, rev: String },
    Change { event: ChangeEvent },
    Resync { scope: String, rev: String },
}

const CHANGE_FEED_CHANNEL_CAPACITY: usize = 256;

struct FeedQueue {
    events: VecDeque<ChangeEvent>,
    overflowed: bool,
    closed: bool,
    waker: Option<Waker>,
}

enum FeedPhase {
    Initial(VecDeque<(Option<String>, ChangeFeedEvent)>),
    Live,
    Resyncing(BoxFuture<'static, Result<String, ChangeLogError>>),
    Closed,
}

/// Transport-agnostic live change-feed stream implementing subscribe-before-replay ordering,
/// deduplication, gap/epoch resync detection, and bounded-queue overflow recovery.
pub struct ChangeFeedStream {
    scope: String,
    changelog: SharedChangeLog,
    phase: FeedPhase,
    queue: Arc<Mutex<FeedQueue>>,
    last_emitted: Option<Revision>,
    _guard: SubscriptionGuard,
}

fn feed_event_id(rev: Option<&str>) -> Option<String> {
    rev.filter(|id| crate::is_valid_event_id(id))
        .map(str::to_owned)
}

/// Open a transport-agnostic [`ChangeFeedStream`] for `scope`, subscribing before reading head or
/// replaying after `after` so no committed event can slip into a gap.
pub async fn open_change_feed(
    changelog: SharedChangeLog,
    scope: String,
    after: Option<&str>,
) -> Result<ChangeFeedStream, ChangeLogError> {
    let queue = Arc::new(Mutex::new(FeedQueue {
        events: VecDeque::new(),
        overflowed: false,
        closed: false,
        waker: None,
    }));
    let queue_tx = Arc::clone(&queue);
    // Subscribe BEFORE reading head / replaying so no committed event can slip into a gap.
    let guard = changelog.subscribe(
        &scope,
        Arc::new(move |event| {
            let mut q = queue_tx.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return false;
            }
            if q.events.len() >= CHANGE_FEED_CHANNEL_CAPACITY {
                q.overflowed = true;
            } else {
                q.events.push_back(event);
            }
            let waker = q.waker.take();
            drop(q);
            if let Some(waker) = waker {
                waker.wake();
            }
            true
        }),
    );

    let mut initial = VecDeque::new();
    let (resync, rev) = if let Some(after_rev) = after {
        match changelog.since(&scope, after_rev).await? {
            ReplayResult::Events(events) => {
                let mut rev = after_rev.to_owned();
                for event in events {
                    if let Some(ref ev_rev) = event.rev {
                        rev = ev_rev.clone();
                    }
                    let id = feed_event_id(event.rev.as_deref());
                    initial.push_back((id, ChangeFeedEvent::Change { event }));
                }
                (false, rev)
            }
            ReplayResult::Resync { rev } => (true, rev),
        }
    } else {
        (false, changelog.head(&scope).await?)
    };

    let control_id = feed_event_id(Some(rev.as_str()));
    let control = if resync {
        ChangeFeedEvent::Resync {
            scope: scope.clone(),
            rev: rev.clone(),
        }
    } else {
        ChangeFeedEvent::Ready {
            scope: scope.clone(),
            rev: rev.clone(),
        }
    };
    initial.push_back((control_id, control));

    Ok(ChangeFeedStream {
        scope,
        changelog,
        phase: FeedPhase::Initial(initial),
        queue,
        last_emitted: Revision::parse(&rev),
        _guard: guard,
    })
}

impl ChangeFeedStream {
    fn live_event(&mut self, change: ChangeEvent) -> Option<(Option<String>, ChangeFeedEvent)> {
        if let Some(rev) = change.rev.as_deref()
            && let Some(parsed) = Revision::parse(rev)
        {
            if let Some(prev) = &self.last_emitted {
                if prev.epoch == parsed.epoch && parsed.seq <= prev.seq {
                    return None;
                }
                let gap = change
                    .from
                    .as_deref()
                    .and_then(Revision::parse)
                    .is_some_and(|from| from.epoch == prev.epoch && from.seq > prev.seq);
                if prev.epoch != parsed.epoch || gap {
                    let rev = rev.to_owned();
                    let id = feed_event_id(Some(rev.as_str()));
                    self.last_emitted = Some(parsed);
                    return Some((
                        id,
                        ChangeFeedEvent::Resync {
                            scope: self.scope.clone(),
                            rev,
                        },
                    ));
                }
            }
            self.last_emitted = Some(parsed);
        }
        let id = feed_event_id(change.rev.as_deref());
        Some((id, ChangeFeedEvent::Change { event: change }))
    }
}

impl Drop for ChangeFeedStream {
    fn drop(&mut self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        q.events.clear();
        q.waker = None;
    }
}

impl Stream for ChangeFeedStream {
    type Item = Result<(Option<String>, ChangeFeedEvent), ChangeLogError>;

    #[deny(clippy::wildcard_enum_match_arm)]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.phase {
                FeedPhase::Closed => return Poll::Ready(None),
                FeedPhase::Initial(initial) => {
                    if let Some(item) = initial.pop_front() {
                        return Poll::Ready(Some(Ok(item)));
                    }
                    this.phase = FeedPhase::Live;
                }
                FeedPhase::Resyncing(resync_fut) => match resync_fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(rev)) => {
                        this.phase = FeedPhase::Live;
                        if let Some(parsed) = Revision::parse(&rev) {
                            this.last_emitted = Some(parsed);
                        }
                        let id = feed_event_id(Some(rev.as_str()));
                        return Poll::Ready(Some(Ok((
                            id,
                            ChangeFeedEvent::Resync {
                                scope: this.scope.clone(),
                                rev,
                            },
                        ))));
                    }
                    Poll::Ready(Err(err)) => {
                        this.phase = FeedPhase::Closed;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                FeedPhase::Live => {
                    enum NextAction {
                        Overflow,
                        Event(ChangeEvent),
                        Pending,
                    }
                    let action = {
                        let mut q = this.queue.lock().unwrap_or_else(|e| e.into_inner());
                        if q.overflowed {
                            q.overflowed = false;
                            // Drain stale queued events before reading head so events emitted AFTER
                            // head() stay queued while events BEFORE head() deduplicate via last_emitted.
                            q.events.clear();
                            NextAction::Overflow
                        } else if let Some(ev) = q.events.pop_front() {
                            NextAction::Event(ev)
                        } else {
                            q.waker = Some(cx.waker().clone());
                            NextAction::Pending
                        }
                    };
                    match action {
                        NextAction::Overflow => {
                            let changelog = this.changelog.clone();
                            let scope = this.scope.clone();
                            this.phase = FeedPhase::Resyncing(Box::pin(async move {
                                changelog.head(&scope).await
                            }));
                        }
                        NextAction::Event(change) => {
                            if let Some(item) = this.live_event(change) {
                                return Poll::Ready(Some(Ok(item)));
                            }
                        }
                        NextAction::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }
}

/// Result of replaying missed changes since a client's last known `<epoch>:<seq>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayResult {
    /// Contiguous events strictly after `after_rev`.
    Events(Vec<ChangeEvent>),
    /// Gap detected, epoch mismatch (restart/eviction), or retention exceeded -> client must resync.
    Resync { rev: String },
}

/// Error returned by a fallible [`ChangeLog`] backend (e.g. Postgres / Redis failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeLogError(String);

impl ChangeLogError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChangeLogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChangeLogError {}

impl From<String> for ChangeLogError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for ChangeLogError {
    fn from(message: &str) -> Self {
        Self(message.to_owned())
    }
}

/// Boxed future helper for runtime-agnostic async [`ChangeLog`] implementations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Listener invoked for each live [`ChangeEvent`] in a scope. Returning `false` unregisters it.
/// [`InMemoryChangeLog`] also unregisters listeners that unwind and continues delivery.
pub type ChangeListener = Arc<dyn Fn(ChangeEvent) -> bool + Send + Sync>;

/// RAII handle that unregisters a live change listener on drop.
pub struct SubscriptionGuard {
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl SubscriptionGuard {
    pub fn new(cleanup: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cleanup: Some(Box::new(cleanup)),
        }
    }

    pub fn noop() -> Self {
        Self { cleanup: None }
    }
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

/// Pluggable per-scope causal revision & replay backend.
///
/// Implementors can write normal `async fn` methods (RPITIT `+ Send`); `rspc` erases the trait
/// internally via [`SharedChangeLog`] so `Freshness::with_changelog(log)` accepts any concrete
/// `T: ChangeLog` or `Arc<T>` directly with no manual `Box::pin` or casts.
///
/// Use [`InMemoryChangeLog`] for single-node apps, or implement this trait over Postgres / SQLite /
/// Redis in userland for multi-node durable replay.
pub trait ChangeLog: Send + Sync + 'static {
    /// Current head revision `<epoch>:<seq>` for `scope` (creates a fresh epoch if absent).
    fn head(&self, scope: &str) -> impl Future<Output = Result<String, ChangeLogError>> + Send;

    /// Record a committed change in `scope`, advancing its revision and notifying live subscribers.
    fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> impl Future<Output = Result<Option<ChangeEvent>, ChangeLogError>> + Send;

    /// Replay events strictly after `after_rev`, or return [`ReplayResult::Resync`] on any gap or
    /// epoch mismatch.
    fn since(
        &self,
        scope: &str,
        after_rev: &str,
    ) -> impl Future<Output = Result<ReplayResult, ChangeLogError>> + Send;

    /// Register a live subscriber for `scope` BEFORE calling [`Self::since`] so no events can slip
    /// between replay and live delivery.
    fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard;

    /// Whether handlers may persist changes transactionally via [`Deps::pending_change`] and
    /// [`Deps::mark_committed`].
    ///
    /// Defaults to `false` (e.g. [`InMemoryChangeLog`]). When `false`, [`Deps::pending_change`]
    /// returns `None` so shared application commit helpers work seamlessly in tests backed by
    /// [`InMemoryChangeLog`].
    fn transactional(&self) -> bool {
        false
    }

    /// Optional synchronous advisory wakeup invoked after a handler registers a committed change
    /// via [`Deps::mark_committed`].
    ///
    /// Correctness MUST NOT depend on this callback (e.g. Postgres backends use `pg_notify` inside
    /// the SQL transaction plus periodic reconciliation). Backends that override this should wake
    /// their ordered replay worker rather than fanning out raw events directly out of commit order.
    fn on_committed(&self, _event: &ChangeEvent) {}
}

impl<T: ChangeLog> ChangeLog for Arc<T> {
    async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
        (**self).head(scope).await
    }

    async fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> {
        (**self).record(scope, tags, evict).await
    }

    async fn since(&self, scope: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> {
        (**self).since(scope, after_rev).await
    }

    fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        (**self).subscribe(scope, listener)
    }

    fn transactional(&self) -> bool {
        (**self).transactional()
    }

    fn on_committed(&self, event: &ChangeEvent) {
        (**self).on_committed(event);
    }
}

trait DynChangeLog: Send + Sync {
    fn dyn_head<'a>(&'a self, scope: &'a str) -> BoxFuture<'a, Result<String, ChangeLogError>>;

    fn dyn_record<'a>(
        &'a self,
        scope: &'a str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> BoxFuture<'a, Result<Option<ChangeEvent>, ChangeLogError>>;

    fn dyn_since<'a>(
        &'a self,
        scope: &'a str,
        after_rev: &'a str,
    ) -> BoxFuture<'a, Result<ReplayResult, ChangeLogError>>;

    fn dyn_subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard;

    fn dyn_transactional(&self) -> bool;

    fn dyn_on_committed(&self, event: &ChangeEvent);
}

impl<T: ChangeLog> DynChangeLog for T {
    fn dyn_head<'a>(&'a self, scope: &'a str) -> BoxFuture<'a, Result<String, ChangeLogError>> {
        Box::pin(self.head(scope))
    }

    fn dyn_record<'a>(
        &'a self,
        scope: &'a str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> BoxFuture<'a, Result<Option<ChangeEvent>, ChangeLogError>> {
        Box::pin(self.record(scope, tags, evict))
    }

    fn dyn_since<'a>(
        &'a self,
        scope: &'a str,
        after_rev: &'a str,
    ) -> BoxFuture<'a, Result<ReplayResult, ChangeLogError>> {
        Box::pin(self.since(scope, after_rev))
    }

    fn dyn_subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        self.subscribe(scope, listener)
    }

    fn dyn_transactional(&self) -> bool {
        self.transactional()
    }

    fn dyn_on_committed(&self, event: &ChangeEvent) {
        self.on_committed(event);
    }
}

/// Cheaply cloneable, type-erased [`ChangeLog`] handle.
///
/// Implements [`ChangeLog`] itself so it can be shared freely across `Freshness`, `ChangeFeed`,
/// and application services without trait-object casts.
#[derive(Clone)]
pub struct SharedChangeLog(Arc<dyn DynChangeLog>);

impl SharedChangeLog {
    pub fn new(changelog: impl ChangeLog) -> Self {
        Self(Arc::new(changelog))
    }
}

impl fmt::Debug for SharedChangeLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedChangeLog")
            .field("transactional", &self.0.dyn_transactional())
            .finish()
    }
}

impl ChangeLog for SharedChangeLog {
    async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
        self.0.dyn_head(scope).await
    }

    async fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> {
        self.0.dyn_record(scope, tags, evict).await
    }

    async fn since(&self, scope: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> {
        self.0.dyn_since(scope, after_rev).await
    }

    fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        self.0.dyn_subscribe(scope, listener)
    }

    fn transactional(&self) -> bool {
        self.0.dyn_transactional()
    }

    fn on_committed(&self, event: &ChangeEvent) {
        self.0.dyn_on_committed(event);
    }
}

struct ScopeRing {
    epoch: String,
    seq: u64,
    last_used: Instant,
    events: VecDeque<ChangeEvent>,
}

impl ScopeRing {
    fn new(now: Instant) -> Self {
        Self {
            epoch: fresh_epoch(),
            seq: 0,
            last_used: now,
            events: VecDeque::new(),
        }
    }

    fn head_rev(&self) -> String {
        Revision::format(&self.epoch, self.seq)
    }
}

struct SubscriberEntry {
    id: u64,
    listener: ChangeListener,
}

#[derive(Default)]
struct ScopeDelivery {
    draining: bool,
    pending: VecDeque<ChangeEvent>,
}

struct InMemoryState {
    scopes: HashMap<String, ScopeRing>,
    subscribers: HashMap<String, Vec<SubscriberEntry>>,
    deliveries: HashMap<String, ScopeDelivery>,
    next_sub_id: u64,
    ops_since_prune: u64,
}

impl InMemoryState {
    fn retain_subscribers(&mut self, scope: &str, keep: impl FnMut(&SubscriberEntry) -> bool) {
        if let Some(list) = self.subscribers.get_mut(scope) {
            list.retain(keep);
            if list.is_empty() {
                self.subscribers.remove(scope);
            }
        }
    }
}

/// Panic-safe guard ensuring `ScopeDelivery::draining` is cleared even if a listener panics.
struct DrainGuard<'a> {
    state: &'a Mutex<InMemoryState>,
    scope: &'a str,
    active: bool,
}

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(delivery) = state.deliveries.get_mut(self.scope) {
            delivery.draining = false;
            if delivery.pending.is_empty() {
                state.deliveries.remove(self.scope);
            }
        }
    }
}

/// Bounded in-memory [`ChangeLog`] with soft LRU scope eviction, TTL expiration, and fresh epochs
/// on boot or eviction (preventing stale-client revision reuse).
///
/// `max_scopes` is a soft cap on idle scopes: scopes with active live subscribers stay pinned
/// until their subscribers disconnect.
pub struct InMemoryChangeLog {
    max_scopes: usize,
    max_events_per_scope: usize,
    scope_ttl: Duration,
    state: Arc<Mutex<InMemoryState>>,
}

impl Default for InMemoryChangeLog {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for InMemoryChangeLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryChangeLog")
            .field("max_scopes", &self.max_scopes)
            .field("max_events_per_scope", &self.max_events_per_scope)
            .field("scope_ttl", &self.scope_ttl)
            .finish()
    }
}

impl InMemoryChangeLog {
    pub fn new() -> Self {
        Self {
            max_scopes: DEFAULT_MAX_SCOPES,
            max_events_per_scope: DEFAULT_MAX_EVENTS_PER_SCOPE,
            scope_ttl: DEFAULT_SCOPE_TTL,
            state: Arc::new(Mutex::new(InMemoryState {
                scopes: HashMap::new(),
                subscribers: HashMap::new(),
                deliveries: HashMap::new(),
                next_sub_id: 1,
                ops_since_prune: 0,
            })),
        }
    }

    pub fn max_scopes(mut self, max_scopes: usize) -> Self {
        self.max_scopes = max_scopes.max(1);
        self
    }

    pub fn max_events_per_scope(mut self, max_events: usize) -> Self {
        self.max_events_per_scope = max_events.max(1);
        self
    }

    pub fn scope_ttl(mut self, ttl: Duration) -> Self {
        self.scope_ttl = ttl;
        self
    }

    /// Out-of-band publish for cron jobs, webhooks, or background workers outside RPC handlers.
    pub fn publish<T: Tag>(
        &self,
        scope: &str,
        tags: impl IntoIterator<Item = T>,
    ) -> Option<ChangeEvent> {
        let encoded = normalize_and_collapse_tags(
            tags.into_iter().map(|t| t.canonical_key()).collect(),
            DEFAULT_MAX_TAGS,
        );
        self.record_sync(scope, encoded, Vec::new())
    }

    /// Out-of-band cache eviction publish (e.g. external resource deletion webhook).
    pub fn publish_evict<T: Tag>(
        &self,
        scope: &str,
        evict: impl IntoIterator<Item = T>,
    ) -> Option<ChangeEvent> {
        let encoded = normalize_and_collapse_tags(
            evict.into_iter().map(|t| t.canonical_key()).collect(),
            DEFAULT_MAX_TAGS,
        );
        self.record_sync(scope, Vec::new(), encoded)
    }

    /// Number of currently tracked active scopes (useful for diagnostics & tests).
    pub fn active_scope_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scopes
            .len()
    }

    fn touch_scope<'a>(
        &self,
        state: &'a mut InMemoryState,
        now: Instant,
        scope: &str,
    ) -> &'a mut ScopeRing {
        self.prune_expired_and_lru(state, now, scope);
        let ring = state
            .scopes
            .entry(scope.to_owned())
            .or_insert_with(|| ScopeRing::new(now));
        ring.last_used = now;
        ring
    }

    fn prune_expired_and_lru(&self, state: &mut InMemoryState, now: Instant, incoming_scope: &str) {
        let ttl = self.scope_ttl;
        // Always check the accessed scope itself for TTL expiration so idle scopes immediately
        // rotate to a fresh epoch on next access without paying an O(N) table sweep every call.
        let incoming_has_subs = state
            .subscribers
            .get(incoming_scope)
            .is_some_and(|subs| !subs.is_empty());
        if !incoming_has_subs
            && state
                .scopes
                .get(incoming_scope)
                .is_some_and(|ring| now.saturating_duration_since(ring.last_used) > ttl)
        {
            state.scopes.remove(incoming_scope);
        }

        state.ops_since_prune = state.ops_since_prune.wrapping_add(1);
        let at_capacity =
            state.scopes.len() >= self.max_scopes && !state.scopes.contains_key(incoming_scope);
        if !at_capacity && !state.ops_since_prune.is_multiple_of(64) {
            return;
        }

        state.scopes.retain(|scope, ring| {
            scope == incoming_scope
                || now.saturating_duration_since(ring.last_used) <= ttl
                || state
                    .subscribers
                    .get(scope)
                    .is_some_and(|subs| !subs.is_empty())
        });
        while state.scopes.len() >= self.max_scopes && !state.scopes.contains_key(incoming_scope) {
            let victim = state
                .scopes
                .iter()
                .filter(|(s, _)| {
                    s.as_str() != incoming_scope
                        && state.subscribers.get(*s).is_none_or(|subs| subs.is_empty())
                })
                .min_by_key(|(_, ring)| ring.last_used)
                .map(|(s, _)| s.clone());
            let Some(victim) = victim else {
                break;
            };
            state.scopes.remove(&victim);
        }
    }

    pub fn head_sync(&self, scope: &str) -> String {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.touch_scope(&mut state, now, scope).head_rev()
    }

    pub fn record_sync(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Option<ChangeEvent> {
        let max_tags = tags.len().max(evict.len()).max(DEFAULT_MAX_TAGS);
        let (tags, evict) =
            collapse_change_to_budget(tags, evict, max_tags, DEFAULT_CHANGE_BYTE_BUDGET);
        if tags.is_empty() && evict.is_empty() {
            return None;
        }
        let now = Instant::now();
        let (event, should_drain) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let ring = self.touch_scope(&mut state, now, scope);
            if ring.seq >= MAX_REVISION_SEQ {
                ring.epoch = fresh_epoch();
                ring.seq = 0;
                ring.events.clear();
            }
            let from = ring.head_rev();
            ring.seq += 1;
            let event = ChangeEvent {
                scope: Some(scope.to_owned()),
                from: Some(from),
                rev: Some(ring.head_rev()),
                tags,
                evict,
            };
            if ring.events.len() >= self.max_events_per_scope {
                ring.events.pop_front();
            }
            ring.events.push_back(event.clone());

            let has_subs = state
                .subscribers
                .get(scope)
                .is_some_and(|list| !list.is_empty());
            let should_drain = if has_subs {
                let delivery = state.deliveries.entry(scope.to_owned()).or_default();
                if delivery.pending.len() >= MAX_PENDING_DELIVERY_EVENTS {
                    // Bound memory under slow listeners; live SSE streams detect the resulting
                    // non-contiguous `from` vs `last_emitted` and automatically emit `resync`.
                    delivery.pending.pop_front();
                }
                delivery.pending.push_back(event.clone());
                !std::mem::replace(&mut delivery.draining, true)
            } else {
                false
            };
            (event, should_drain)
        };

        if should_drain {
            let mut guard = DrainGuard {
                state: &self.state,
                scope,
                active: true,
            };
            loop {
                let (next_event, listeners) = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let next_event = state
                        .deliveries
                        .get_mut(scope)
                        .and_then(|d| d.pending.pop_front());
                    let Some(next_event) = next_event else {
                        state.deliveries.remove(scope);
                        guard.active = false;
                        break;
                    };
                    let listeners: Vec<(u64, ChangeListener)> = state
                        .subscribers
                        .get(scope)
                        .map(|list| {
                            list.iter()
                                .map(|e| (e.id, Arc::clone(&e.listener)))
                                .collect()
                        })
                        .unwrap_or_default();
                    (next_event, listeners)
                };

                if !listeners.is_empty() {
                    let mut dead = Vec::new();
                    // A callback cannot undo a commit. Keep the snapshot alive through removal
                    // so captured resources are dropped outside the state lock.
                    for (id, listener) in &listeners {
                        if !catch_unwind(AssertUnwindSafe(|| listener(next_event.clone())))
                            .unwrap_or(false)
                        {
                            dead.push(*id);
                        }
                    }
                    if !dead.is_empty() {
                        self.state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .retain_subscribers(scope, |e| !dead.contains(&e.id));
                    }
                }
            }
        }

        Some(event)
    }

    pub fn since_sync(&self, scope: &str, after_rev: &str) -> ReplayResult {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ring = self.touch_scope(&mut state, now, scope);
        let resync = || ReplayResult::Resync {
            rev: ring.head_rev(),
        };

        let Some(parsed) = Revision::parse(after_rev) else {
            return resync();
        };
        if parsed.epoch != ring.epoch || parsed.seq > ring.seq {
            return resync();
        }
        if parsed.seq == ring.seq {
            return ReplayResult::Events(Vec::new());
        }
        let min_from = ring
            .events
            .front()
            .and_then(|e| e.from.as_deref())
            .and_then(Revision::parse)
            .map(|r| r.seq);
        let Some(min) = min_from else {
            return resync();
        };
        if parsed.seq < min {
            return resync();
        }
        debug_assert_eq!(ring.events.len() as u64, ring.seq - min);
        let start = usize::try_from(parsed.seq - min).unwrap_or(usize::MAX);
        if start > ring.events.len() {
            return resync();
        }
        let missed: Vec<ChangeEvent> = ring.events.range(start..).cloned().collect();
        ReplayResult::Events(missed)
    }
}

impl ChangeLog for InMemoryChangeLog {
    async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
        Ok(self.head_sync(scope))
    }

    async fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> {
        Ok(self.record_sync(scope, tags, evict))
    }

    async fn since(&self, scope: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> {
        Ok(self.since_sync(scope, after_rev))
    }

    fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        let scope_owned = scope.to_owned();
        let id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = state.next_sub_id;
            state.next_sub_id = state.next_sub_id.wrapping_add(1);
            state
                .subscribers
                .entry(scope_owned.clone())
                .or_default()
                .push(SubscriberEntry { id, listener });
            id
        };
        let state = Arc::clone(&self.state);
        SubscriptionGuard::new(move || {
            let removed = {
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                let entry = state.subscribers.get_mut(&scope_owned).and_then(|list| {
                    let pos = list.iter().position(|e| e.id == id)?;
                    Some(list.remove(pos))
                });
                if state
                    .subscribers
                    .get(&scope_owned)
                    .is_some_and(Vec::is_empty)
                {
                    state.subscribers.remove(&scope_owned);
                }
                entry
            };
            drop(removed);
        })
    }
}

/// Wire-ready, already-collapsed mutation change set produced by [`Deps::pending_change`].
///
/// Persist this inside your own database transaction, then call [`Deps::mark_committed`] with
/// [`Self::into_event`] after the transaction commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedChange {
    pub scope: String,
    pub tags: Vec<String>,
    pub evict: Vec<String>,
}

impl PreparedChange {
    /// Construct a [`ChangeEvent`] from `(epoch, seq)` returned by the database (`from = seq - 1`).
    ///
    /// If `epoch` or `seq` is invalid (`seq == 0`, `seq > MAX_REVISION_SEQ`, or invalid epoch
    /// characters), `from` and `rev` are omitted so `rspc` degrades cleanly to conservative
    /// invalidation rather than failing a committed write.
    pub fn into_event(self, epoch: impl Into<String>, seq: u64) -> ChangeEvent {
        let epoch = epoch.into();
        let valid_epoch = !epoch.is_empty()
            && epoch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let (from, rev) = if valid_epoch && (1..=MAX_REVISION_SEQ).contains(&seq) {
            (
                Some(Revision::format(&epoch, seq - 1)),
                Some(Revision::format(&epoch, seq)),
            )
        } else {
            (None, None)
        };
        ChangeEvent {
            scope: Some(self.scope),
            from,
            rev,
            tags: self.tags,
            evict: self.evict,
        }
    }
}

#[derive(Debug)]
struct DepsContext {
    scope: OnceLock<String>,
    max_tags: usize,
    changelog: Option<SharedChangeLog>,
}

#[derive(Debug, Default)]
struct DepsInner {
    rev: Option<String>,
    reads: Vec<String>,
    writes: Vec<String>,
    evicts: Vec<String>,
    max_age: Option<Duration>,
    unversioned: bool,
    skip_single_flight: bool,
    prepared_writes_len: usize,
    prepared_evicts_len: usize,
    committed_change: Option<ChangeEvent>,
}

/// Snapshot drained from a request-scoped [`Deps`] collector once a procedure finishes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CollectedDeps {
    /// Query watermark captured before the first typed layer or resolver.
    pub rev: Option<String>,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
    pub evicts: Vec<String>,
    pub max_age: Option<Duration>,
    pub unversioned: bool,
    /// The mutation asked for no inline single-flight reads ([`Deps::skip_single_flight`]).
    pub skip_single_flight: bool,
    /// Already-committed transactional change registered via [`Deps::mark_committed`], if any.
    pub committed_change: Option<ChangeEvent>,
}

/// Request-scoped dependency recorder shared across handlers, middleware, and repositories.
///
/// Public methods only accept enum-derived [`Tag`] values — raw strings are forbidden.
#[derive(Clone, Default, Debug)]
pub struct Deps {
    ctx: Option<Arc<DepsContext>>,
    inner: Arc<Mutex<DepsInner>>,
}

impl Deps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a request-scoped collector. Context middleware binds the partition.
    pub fn with_context(max_tags: usize, changelog: Option<SharedChangeLog>) -> Self {
        Self {
            ctx: Some(Arc::new(DepsContext {
                scope: OnceLock::new(),
                max_tags: max_tags.max(1),
                changelog,
            })),
            inner: Arc::new(Mutex::new(DepsInner::default())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DepsInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The freshness partition scope extracted for this call (e.g. `Some("org:acme")`), if any.
    pub fn scope(&self) -> Option<&str> {
        self.ctx.as_ref()?.scope.get().map(String::as_str)
    }

    /// Record a read dependency tag (queries).
    pub fn read(&self, tag: impl Tag) {
        self.read_all([tag]);
    }

    /// Record multiple read dependency tags (queries).
    pub fn read_all<T: Tag>(&self, tags: impl IntoIterator<Item = T>) {
        self.lock()
            .reads
            .extend(tags.into_iter().map(|t| t.canonical_key()));
    }

    /// Record a write invalidation tag (mutations). Released only on `Ok` (or if committed
    /// transactionally via [`Self::mark_committed`]).
    pub fn write(&self, tag: impl Tag) {
        self.write_all([tag]);
    }

    /// Record multiple write invalidation tags (mutations).
    pub fn write_all<T: Tag>(&self, tags: impl IntoIterator<Item = T>) {
        self.lock()
            .writes
            .extend(tags.into_iter().map(|t| t.canonical_key()));
    }

    /// Record a cache eviction tag (mutations, e.g. deleting a resource).
    pub fn evict(&self, tag: impl Tag) {
        self.evict_all([tag]);
    }

    /// Record multiple cache eviction tags (mutations).
    pub fn evict_all<T: Tag>(&self, tags: impl IntoIterator<Item = T>) {
        self.lock()
            .evicts
            .extend(tags.into_iter().map(|t| t.canonical_key()));
    }

    /// Declare a maximum age for time-dependent queries (e.g. `WHERE due_at < NOW()`).
    pub fn max_age(&self, duration: Duration) {
        let mut inner = self.lock();
        inner.max_age = Some(inner.max_age.map_or(duration, |prev| prev.min(duration)));
    }

    /// Mark this query read as unversioned (e.g. read from a lagging read replica) so rspc omits
    /// `rev` instead of certifying stale data.
    pub fn unversioned(&self) {
        self.lock().unversioned = true;
    }

    /// Run no inline single-flight reads for this mutation, on any transport.
    ///
    /// Inline reads run with the credentials of the request that carried the mutation. A handler
    /// that finds out at run time that it replaced them, for example by returning a new bearer
    /// token, calls this so that no read answers for the previous identity.
    pub fn skip_single_flight(&self) {
        self.lock().skip_single_flight = true;
    }

    /// Non-destructively snapshot all un-committed static + dynamic `write` / `evict` tags into a
    /// wire-ready [`PreparedChange`] (collapsed to fit the change byte budget) so the handler can
    /// persist it inside its own database transaction.
    ///
    /// Returns `None` if this call is unscoped, has no transactional [`ChangeLog`] configured, or
    /// currently has no pending writes/evicts. Safe to call again on transaction retries (e.g.
    /// PostgreSQL `40001`).
    pub fn pending_change(&self) -> Option<PreparedChange> {
        let ctx = self.ctx.as_deref()?;
        let scope = self.scope()?;
        if !ctx.changelog.as_ref().is_some_and(ChangeLog::transactional) {
            return None;
        }
        let mut inner = self.lock();
        if inner.writes.is_empty() && inner.evicts.is_empty() {
            return None;
        }
        let (tags, evict) = collapse_change_to_budget(
            inner.writes.clone(),
            inner.evicts.clone(),
            ctx.max_tags,
            DEFAULT_CHANGE_BYTE_BUDGET,
        );
        if tags.is_empty() && evict.is_empty() {
            return None;
        }
        inner.prepared_writes_len = inner.writes.len();
        inner.prepared_evicts_len = inner.evicts.len();
        Some(PreparedChange {
            scope: scope.to_owned(),
            tags,
            evict,
        })
    }

    /// Register a [`ChangeEvent`] already persisted inside the handler's database transaction.
    ///
    /// Infallible and self-healing:
    /// - Skips post-handler `ChangeLog::record()` for the already-persisted tags and invokes the
    ///   advisory [`ChangeLog::on_committed`] wakeup.
    /// - Any *additional* tags recorded after `pending_change()` remain in `Deps` and will still
    ///   be published post-handler so nothing is silently lost.
    /// - If the call is unscoped, the scope mismatches, or the revision is invalid, sends
    ///   a wildcard invalidation without a revision. The event cannot set the call's scope.
    pub fn mark_committed(&self, event: ChangeEvent) {
        let expected_scope = self.scope();
        let max_tags = self.ctx.as_deref().map_or(DEFAULT_MAX_TAGS, |c| c.max_tags);
        let normalized = normalize_committed_event(event, expected_scope, max_tags);

        let notify_event = {
            let mut inner = self.lock();
            let drain_w = inner.prepared_writes_len.min(inner.writes.len());
            let drain_e = inner.prepared_evicts_len.min(inner.evicts.len());
            inner.writes.drain(..drain_w);
            inner.evicts.drain(..drain_e);
            inner.prepared_writes_len = 0;
            inner.prepared_evicts_len = 0;

            let change = match inner.committed_change.take() {
                Some(prev) => prev.merge(normalized, max_tags),
                None => normalized,
            };
            inner.committed_change = Some(change.clone());
            change
        };

        if let Some(changelog) = self.ctx.as_deref().and_then(|c| c.changelog.as_ref()) {
            changelog.on_committed(&notify_event);
        }
    }

    /// Read any committed transactional [`ChangeEvent`] already registered on this [`Deps`]
    /// without draining pending tags (used to propagate committed changes on error/limit frames).
    pub fn committed_change(&self) -> Option<ChangeEvent> {
        self.lock().committed_change.clone()
    }

    /// Drain all collected dependencies and normalize/collapse them to bounded wire form.
    pub fn finalize(&self, max_tags: usize) -> CollectedDeps {
        let mut inner = self.lock();
        let reads = normalize_and_collapse_tags(std::mem::take(&mut inner.reads), max_tags);
        let (writes, evicts) = collapse_change_to_budget(
            std::mem::take(&mut inner.writes),
            std::mem::take(&mut inner.evicts),
            max_tags,
            DEFAULT_CHANGE_BYTE_BUDGET,
        );
        inner.prepared_writes_len = 0;
        inner.prepared_evicts_len = 0;
        CollectedDeps {
            rev: inner.rev.take(),
            reads,
            writes,
            evicts,
            max_age: inner.max_age.take(),
            unversioned: inner.unversioned,
            skip_single_flight: inner.skip_single_flight,
            committed_change: inner.committed_change.take(),
        }
    }
}

fn normalize_committed_event(
    event: ChangeEvent,
    expected_scope: Option<&str>,
    max_tags: usize,
) -> ChangeEvent {
    // A committed event cannot grant a partition to an unscoped call.
    let scope_ok = expected_scope.is_some()
        && (event.scope.is_none() || event.scope.as_deref() == expected_scope);
    let rev_ok = match (event.from.as_deref(), event.rev.as_deref()) {
        (None, None) => true,
        (Some(from_raw), Some(rev_raw)) => {
            match (Revision::parse(from_raw), Revision::parse(rev_raw)) {
                (Some(f), Some(r)) => f.epoch == r.epoch && r.seq == f.seq.saturating_add(1),
                _ => false,
            }
        }
        (None, Some(rev_raw)) => Revision::parse(rev_raw).is_some(),
        (Some(_), None) => false,
    };

    let scope = expected_scope.map(str::to_owned);
    let (tags, evict) = collapse_change_to_budget(
        event.tags,
        event.evict,
        max_tags,
        DEFAULT_CHANGE_BYTE_BUDGET,
    );

    if !scope_ok || !rev_ok || (tags.is_empty() && evict.is_empty()) {
        // Self-heal: strip any uncertified revision and widen to scope wildcard so clients
        // conservatively reconcile rather than failing a committed write or trusting a bad rev.
        return ChangeEvent::wildcard(scope, evict, max_tags);
    }

    ChangeEvent {
        scope,
        from: event.from,
        rev: event.rev,
        tags,
        evict,
    }
}

/// Cursor stepping function for server-side infinite single-flight pagination (`FRESH-07`).
///
/// Given `(current_input_json, page_output_data_json)`:
/// - `Ok(Some(next_input_json))` advances to the next page.
/// - `Ok(None)` signals normal end of pagination.
/// - `Err(reason)` aborts the entire inline infinite slot rather than truncating partial pages.
pub type CursorStepper = Arc<dyn Fn(&str, &str) -> Result<Option<String>, String> + Send + Sync>;

/// Runtime freshness configuration attached to a [`crate::Procedure`] / [`crate::Procedures`].
#[derive(Clone)]
pub struct FreshnessRuntime {
    pub changelog: Option<SharedChangeLog>,
    pub max_tags: usize,
}

impl Default for FreshnessRuntime {
    fn default() -> Self {
        Self {
            changelog: None,
            max_tags: DEFAULT_MAX_TAGS,
        }
    }
}

impl fmt::Debug for FreshnessRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FreshnessRuntime")
            .field("has_changelog", &self.changelog.is_some())
            .field("max_tags", &self.max_tags)
            .finish()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn rev(raw: &str) -> Revision {
        Revision::parse(raw).unwrap()
    }

    #[test]
    fn escaped_prefix_matching_prevents_separator_spoofing() {
        let mut a = TagPath::new();
        a.push_segment("Todo");
        a.push_segment("a/b");
        let ka = a.into_wire();
        assert_eq!(ka, "Todo/a%2Fb");

        let mut b = TagPath::new();
        b.push_segment("Todo");
        b.push_segment("a");
        let kb = b.into_wire();
        assert_eq!(kb, "Todo/a");

        assert!(!tag_matches(&ka, &kb));
        assert!(tag_matches(&ka, "Todo"));
        assert!(tag_matches("Todo/Project/A/Rows/false", "Todo/Project/A"));
        assert!(!tag_matches("Todo/Project/A2/Rows/false", "Todo/Project/A"));
    }

    fn assert_segment(value: impl TagSegment, expected: &str) {
        let mut path = TagPath::new();
        value.write_segment(&mut path);
        assert_eq!(path.segments(), [expected]);
    }

    #[test]
    fn pointer_segments_encode_like_the_value_they_point_to() {
        assert_segment(Box::new(7u32), "7");
        assert_segment(Rc::new(true), "true");
        assert_segment(Arc::new(String::from("a/b")), "a%2Fb");
        assert_segment(Box::<str>::from("x"), "x");
        assert_segment(Rc::<str>::from("y"), "y");
        assert_segment(Arc::<str>::from("50%"), "50%25");
        let shared = Arc::new(NonZeroU64::MAX);
        assert_segment(&shared, &u64::MAX.to_string());
        assert_segment(shared, &u64::MAX.to_string());
    }

    #[cfg(feature = "uuid")]
    #[test]
    fn uuid_segments_are_lowercase_hyphenated_whatever_the_input_form() {
        use uuid::Uuid;
        const CANONICAL: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";
        for input in [
            CANONICAL,
            "67E55044-10B1-426F-9247-BB680E5FE0C8",
            "67e5504410b1426f9247bb680e5fe0c8",
            "{67e55044-10b1-426f-9247-bb680e5fe0c8}",
            "urn:uuid:67e55044-10b1-426f-9247-bb680e5fe0c8",
        ] {
            let id = Uuid::parse_str(input).unwrap();
            assert_segment(id, CANONICAL);
            assert_segment(Box::new(id), CANONICAL);
        }
        assert_segment(Uuid::nil(), "00000000-0000-0000-0000-000000000000");
        assert_segment(
            Uuid::from_u128(u128::MAX),
            "ffffffff-ffff-ffff-ffff-ffffffffffff",
        );
    }

    #[test]
    fn tag_collapse_is_deterministic_and_widens_deepest_siblings() {
        let mut raw: Vec<String> = (1..=40).map(|i| format!("UserTag/Id/{i}")).collect();
        raw.extend([
            "TodoTag/Project/A".into(),
            "TodoTag/Project/A/Rows/false".into(),
        ]);
        let collapsed = normalize_and_collapse_tags(raw, 8);
        assert_eq!(collapsed, vec!["TodoTag/Project/A", "UserTag/Id"]);
        assert!(tags_hit(&collapsed, &["UserTag/Id/27".into()]));
        assert!(tags_hit(
            &collapsed,
            &["TodoTag/Project/A/Rows/false".into()]
        ));
        assert!(!tags_hit(&collapsed, &["TodoTag/Project/B".into()]));

        // Ties between equal-count equal-depth parents collapse deterministically.
        let tied = vec!["B/1".into(), "B/2".into(), "A/1".into(), "A/2".into()];
        let first = normalize_and_collapse_tags(tied.clone(), 3);
        for _ in 0..16 {
            assert_eq!(normalize_and_collapse_tags(tied.clone(), 3), first);
        }
        assert_eq!(first, vec!["A", "B/1", "B/2"]);
    }

    #[test]
    fn change_budget_counts_escaped_json_and_array_delimiters() {
        for ch in [
            '"', '\\', '\n', '\r', '\t', '\u{08}', '\u{0c}', '\0', '\u{1f}',
        ] {
            let tag = format!("T/V/{}", ch.to_string().repeat(3_000));
            let change = collapse_change_to_budget(
                vec![tag.clone()],
                vec!["E/1".into()],
                DEFAULT_MAX_TAGS,
                DEFAULT_CHANGE_BYTE_BUDGET,
            );
            assert_eq!(change.0, ["T/V"]);
            assert_eq!(change.1, ["E/1"]);
            assert!(tag_matches(&change.0[0], &tag));
            assert!(serde_json::to_vec(&change).unwrap().len() <= DEFAULT_CHANGE_BYTE_BUDGET);
        }

        let writes = vec!["A/é".to_owned(), "B/1".to_owned()];
        let evicts = vec!["E/\"\\\u{1f}\n".to_owned()];
        let exact = serde_json::to_vec(&(&writes, &evicts)).unwrap().len();
        assert_eq!(
            collapse_change_to_budget(writes.clone(), evicts.clone(), 32, exact),
            (writes.clone(), evicts.clone())
        );
        let smaller = collapse_change_to_budget(writes.clone(), evicts, 32, exact - 1);
        assert_eq!(smaller.0, writes);
        assert_eq!(smaller.1, ["E"]);
        assert!(serde_json::to_vec(&smaller).unwrap().len() < exact);

        // Out-of-band log writes obey the same 4,096-byte JSON tag-pair budget.
        let log = InMemoryChangeLog::new();
        let recorded = log
            .record_sync(
                "org:budget",
                vec![],
                vec![format!("Secret/{}", "\0".repeat(1_000))],
            )
            .unwrap();
        assert_eq!(recorded.evict, ["Secret"]);
        assert!(
            serde_json::to_vec(&(recorded.tags, recorded.evict))
                .unwrap()
                .len()
                <= DEFAULT_CHANGE_BYTE_BUDGET
        );
    }

    #[test]
    fn wildcard_fallback_budgets_the_added_write_alongside_evictions() {
        let evict = vec![format!("E/{}", "x".repeat(DEFAULT_CHANGE_BYTE_BUDGET - 11))];
        let event = ChangeEvent {
            evict,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_vec(&(&event.tags, &event.evict))
                .unwrap()
                .len(),
            DEFAULT_CHANGE_BYTE_BUDGET
        );
        // An unscoped commit needs a wildcard, which no longer fits beside the full eviction.
        let deps = Deps::new();
        deps.mark_committed(event);
        let change = deps.committed_change().unwrap();
        assert_eq!(change.tags, ["*"]);
        assert_eq!(change.evict, ["E"]);
    }

    #[test]
    fn revision_parse_enforces_js_safe_integer_and_epoch_grammar() {
        assert_eq!(
            Revision::parse("abc_1-Z:0"),
            Some(Revision {
                epoch: "abc_1-Z".into(),
                seq: 0
            })
        );
        assert_eq!(
            Revision::parse(&format!("e1:{MAX_REVISION_SEQ}")),
            Some(Revision {
                epoch: "e1".into(),
                seq: MAX_REVISION_SEQ
            })
        );
        assert_eq!(
            Revision::parse(&format!("e1:{}", MAX_REVISION_SEQ + 1)),
            None
        );
        assert_eq!(Revision::parse("bad epoch:1"), None);
        assert_eq!(Revision::parse("e1:+1"), None);
        assert_eq!(Revision::parse("e1:-1"), None);
        assert_eq!(Revision::parse(":1"), None);
        assert_eq!(Revision::parse("e1:"), None);
    }

    #[test]
    fn in_memory_changelog_handles_replay_gap_and_eviction_epoch_rotation() {
        let log = InMemoryChangeLog::new()
            .max_scopes(2)
            .max_events_per_scope(2);
        let h0 = log.head_sync("org:1");
        let e1 = log
            .record_sync("org:1", vec!["Todo/1".into()], vec![])
            .unwrap();
        let e2 = log
            .record_sync("org:1", vec!["Todo/2".into()], vec![])
            .unwrap();
        assert_eq!(
            log.since_sync("org:1", &h0),
            ReplayResult::Events(vec![e1.clone(), e2.clone()])
        );
        // Push 3rd event -> evicts e1 from 2-slot ring -> h0 must now resync!
        let e3 = log
            .record_sync("org:1", vec!["Todo/3".into()], vec![])
            .unwrap();
        assert!(matches!(
            log.since_sync("org:1", &h0),
            ReplayResult::Resync { .. }
        ));
        assert_eq!(
            log.since_sync("org:1", e1.rev.as_deref().unwrap()),
            ReplayResult::Events(vec![e2, e3.clone()])
        );
        // Force LRU eviction of org:1 -> fresh epoch -> old rev MUST resync!
        let _ = (log.head_sync("org:2"), log.head_sync("org:3"));
        match log.since_sync("org:1", e3.rev.as_deref().unwrap()) {
            ReplayResult::Resync { rev: next } => {
                assert_ne!(rev(&next).epoch, rev(e3.rev.as_deref().unwrap()).epoch);
            }
            ReplayResult::Events(_) => panic!("expected resync after scope eviction"),
        }
    }

    #[test]
    fn etag_is_deterministic_and_sensitive() {
        let a = compute_etag(br#"{"total":3}"#);
        assert_eq!(a.len(), 24);
        assert_eq!(a, compute_etag(br#"{"total":3}"#));
        assert_ne!(a, compute_etag(br#"{"total":4}"#));
    }

    #[test]
    fn in_memory_changelog_concurrent_writers_deliver_strictly_monotonic_to_listeners() {
        let log = Arc::new(InMemoryChangeLog::new().max_events_per_scope(1024));
        let received = Arc::new(Mutex::new(Vec::<u64>::new()));
        let cb = Arc::clone(&received);
        let _guard = log.subscribe(
            "org:stress",
            Arc::new(move |ev| {
                cb.lock().unwrap().push(rev(ev.rev.as_deref().unwrap()).seq);
                true
            }),
        );

        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8usize)
            .map(|t| {
                let (log, barrier) = (Arc::clone(&log), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    for i in 0..100usize {
                        log.record_sync("org:stress", vec![format!("Todo/{t}/{i}")], Vec::new());
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*received.lock().unwrap(), (1..=800u64).collect::<Vec<_>>());
    }

    #[test]
    fn in_memory_changelog_rotates_epoch_immediately_after_scope_ttl_expires() {
        let log = InMemoryChangeLog::new().scope_ttl(Duration::from_millis(15));
        let ep1 = rev(&log.head_sync("org:ttl")).epoch;
        std::thread::sleep(Duration::from_millis(30));
        assert_ne!(ep1, rev(&log.head_sync("org:ttl")).epoch);
    }

    #[test]
    fn panicking_listener_is_removed_without_interrupting_a_live_feed() {
        use futures_util::{FutureExt, StreamExt};

        let log = Arc::new(InMemoryChangeLog::new());
        let attempts = Arc::new(AtomicU64::new(0));
        let calls = attempts.clone();
        let _bad = log.subscribe(
            "org:fault",
            Arc::new(move |_| {
                calls.fetch_add(1, Ordering::Relaxed);
                panic!("injected panic");
            }),
        );
        let mut feed = futures_executor::block_on(open_change_feed(
            SharedChangeLog::new(log.clone()),
            "org:fault".into(),
            None,
        ))
        .unwrap();
        assert!(matches!(
            feed.next().now_or_never(),
            Some(Some(Ok((_, ChangeFeedEvent::Ready { .. }))))
        ));
        for i in 1..=2 {
            assert!(feed.next().now_or_never().is_none());
            let event = log
                .record_sync("org:fault", vec![format!("T/{i}")], vec![])
                .unwrap();
            assert_eq!(
                feed.next().now_or_never(),
                Some(Some(Ok((
                    event.rev.clone(),
                    ChangeFeedEvent::Change { event }
                ))))
            );
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn panicking_listener_does_not_strand_a_concurrent_write() {
        let log = InMemoryChangeLog::new();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let callback = barrier.clone();
        let _bad = log.subscribe(
            "org:fault",
            Arc::new(move |ev| {
                if ev.tags == ["T/1"] {
                    callback.wait();
                    callback.wait();
                    panic!("injected panic after T/2 was queued");
                }
                true
            }),
        );
        let healthy = Arc::new(Mutex::new(Vec::new()));
        let cb = Arc::clone(&healthy);
        let _good = log.subscribe(
            "org:fault",
            Arc::new(move |ev| {
                cb.lock().unwrap().push(ev);
                true
            }),
        );
        std::thread::scope(|threads| {
            let first = threads.spawn(|| log.record_sync("org:fault", vec!["T/1".into()], vec![]));
            barrier.wait();
            let second = log.record_sync("org:fault", vec!["T/2".into()], vec![]);
            barrier.wait();
            let first = first.join().unwrap().unwrap();
            assert_eq!(*healthy.lock().unwrap(), [first, second.unwrap()]);
        });
    }

    #[test]
    fn in_memory_changelog_seeded_fault_injection_preserves_monotonicity_and_replay_soundness() {
        #[derive(Clone, Debug)]
        enum Op {
            Write { scope: usize, evict: bool },
            Replay { scope: usize, pick: usize },
            RotateSub { scope: usize },
            Head { scope: usize },
        }

        // [contiguous_replay, ring_overflow_resync, lru_epoch_rotation_resync,
        //  eviction_replayed_intact, live_subscriber_pinned_epoch]
        type Catalog = [usize; 5];

        struct ActiveSub {
            scope: &'static str,
            pinned_epoch: String,
            guard: SubscriptionGuard,
            seen: Arc<Mutex<Vec<(String, u64)>>>,
        }

        fn run_ops(ops: &[Op], cat: &mut Catalog) -> Result<(), String> {
            let log = InMemoryChangeLog::new()
                .max_scopes(2)
                .max_events_per_scope(4);
            let scopes = ["s0", "s1", "s2", "s3"];
            let mut oracle: HashMap<(&str, String), Vec<(u64, bool)>> = HashMap::new();
            let mut saved: HashMap<&str, Vec<String>> = HashMap::new();
            let mut active_sub: Option<ActiveSub> = None;

            for (step, op) in ops.iter().enumerate() {
                match *op {
                    Op::Write { scope: si, evict } => {
                        let scope = scopes[si];
                        let before = log.head_sync(scope);
                        let (tags, evicts) = if evict {
                            (vec![], vec![format!("Secret/{step}")])
                        } else {
                            (vec![format!("Item/{step}")], vec![])
                        };
                        let ev = log
                            .record_sync(scope, tags, evicts)
                            .ok_or("non-empty record_sync returned None")?;
                        let after = ev.rev.clone().unwrap();
                        let (b, a) = (rev(&before), rev(&after));
                        if a.epoch == b.epoch
                            && (a.seq != b.seq + 1 || ev.from.as_deref() != Some(before.as_str()))
                        {
                            return Err(format!(
                                "non-contiguous write: {before} -> {after} ({:?})",
                                ev.from
                            ));
                        }
                        oracle
                            .entry((scope, a.epoch))
                            .or_default()
                            .push((a.seq, evict));
                        saved.entry(scope).or_default().push(after);
                    }
                    Op::Replay { scope: si, pick } => {
                        let scope = scopes[si];
                        let Some(revs) = saved.get(scope).filter(|r| !r.is_empty()) else {
                            continue;
                        };
                        let target = &revs[pick % revs.len()];
                        let (t_rev, cur_head) = (rev(target), rev(&log.head_sync(scope)));
                        match log.since_sync(scope, target) {
                            ReplayResult::Events(events) => {
                                if cur_head.epoch != t_rev.epoch {
                                    return Err(format!(
                                        "replayed across rotated epoch: {target} vs {cur_head}"
                                    ));
                                }
                                let expected: Vec<_> = oracle
                                    .get(&(scope, t_rev.epoch.clone()))
                                    .into_iter()
                                    .flatten()
                                    .copied()
                                    .filter(|(s, _)| *s > t_rev.seq)
                                    .collect();
                                if events.len() != expected.len() {
                                    return Err(format!(
                                        "replay count mismatch: got {} want {}",
                                        events.len(),
                                        expected.len()
                                    ));
                                }
                                if !events.is_empty() {
                                    cat[0] += 1;
                                }
                                let mut prev = t_rev.seq;
                                for (ev, (exp_seq, exp_evict)) in events.into_iter().zip(expected) {
                                    let r = rev(ev.rev.as_deref().unwrap());
                                    let f = rev(ev.from.as_deref().unwrap());
                                    if r.epoch != t_rev.epoch
                                        || f.seq != prev
                                        || r.seq != prev + 1
                                        || r.seq != exp_seq
                                    {
                                        return Err(format!(
                                            "broken replay chain: {:?}->{:?}",
                                            ev.from, ev.rev
                                        ));
                                    }
                                    if exp_evict {
                                        if ev.evict.is_empty() {
                                            return Err(format!("eviction lost at seq {}", r.seq));
                                        }
                                        cat[3] += 1;
                                    }
                                    prev = r.seq;
                                }
                            }
                            ReplayResult::Resync { rev: r_str } => {
                                let r = Revision::parse(&r_str)
                                    .ok_or_else(|| format!("invalid resync rev: {r_str}"))?;
                                cat[if r.epoch != t_rev.epoch { 2 } else { 1 }] += 1;
                            }
                        }
                    }
                    Op::RotateSub { scope: si } => {
                        let scope = scopes[si];
                        if let Some(sub) = active_sub.take() {
                            let head = rev(&log.head_sync(sub.scope));
                            if head.epoch != sub.pinned_epoch {
                                return Err(format!(
                                    "subscribed scope {} evicted: {} vs {}",
                                    sub.scope, sub.pinned_epoch, head.epoch
                                ));
                            }
                            cat[4] += 1;
                            drop(sub.guard);
                            let list = sub.seen.lock().unwrap();
                            if list
                                .windows(2)
                                .any(|p| p[0].0 == p[1].0 && p[1].1 <= p[0].1)
                            {
                                return Err(format!("non-monotonic subscriber seq: {:?}", *list));
                            }
                        }
                        let seen = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
                        let cb = Arc::clone(&seen);
                        let pinned_epoch = rev(&log.head_sync(scope)).epoch;
                        let guard = log.subscribe(
                            scope,
                            Arc::new(move |ev| {
                                let r = rev(ev.rev.as_deref().unwrap());
                                cb.lock().unwrap().push((r.epoch, r.seq));
                                true
                            }),
                        );
                        active_sub = Some(ActiveSub {
                            scope,
                            pinned_epoch,
                            guard,
                            seen,
                        });
                    }
                    Op::Head { scope: si } => {
                        let scope = scopes[si];
                        saved.entry(scope).or_default().push(log.head_sync(scope));
                    }
                }
            }
            Ok(())
        }

        fn shrink_ops(failing: &[Op]) -> (Vec<Op>, String) {
            let mut cur = failing.to_vec();
            let mut err = run_ops(&cur, &mut [0; 5]).unwrap_err();
            let mut changed = true;
            while changed && cur.len() > 1 {
                changed = false;
                let mut chunk = cur.len() / 2;
                while chunk >= 1 && !changed {
                    for start in (0..=cur.len() - chunk).step_by(chunk) {
                        let cand = [&cur[..start], &cur[start + chunk..]].concat();
                        if let Err(e) = run_ops(&cand, &mut [0; 5]) {
                            (cur, err, changed) = (cand, e, true);
                            break;
                        }
                    }
                    chunk /= 2;
                }
            }
            (cur, err)
        }

        const PROFILES: [(usize, u64, [u64; 3]); 3] =
            [(2, 3, [5, 8, 9]), (4, 4, [3, 5, 7]), (4, 3, [4, 7, 9])];
        let mut cat: Catalog = [0; 5];
        for run in 0..40u64 {
            let mut seed = 0x5EED_F00D_CAFE_1234u64 ^ run.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            };
            let (n_scopes, ev_mod, [w, rep, sub]) = PROFILES[(run % 3) as usize];
            let ops: Vec<Op> = (0..48)
                .map(|_| {
                    let scope = (next() as usize) % n_scopes;
                    let r = next() % 10;
                    if r < w {
                        Op::Write {
                            scope,
                            evict: next() % ev_mod == 0,
                        }
                    } else if r < rep {
                        Op::Replay {
                            scope,
                            pick: next() as usize,
                        }
                    } else if r < sub {
                        Op::RotateSub { scope }
                    } else {
                        Op::Head { scope }
                    }
                })
                .collect();
            if let Err(err) = run_ops(&ops, &mut cat) {
                let (minimal, shrunk_err) = shrink_ops(&ops);
                panic!(
                    "Rust changelog simulation run {run} failed: {err}\nShrunk ({} ops): {minimal:?}\nShrunk error: {shrunk_err}",
                    minimal.len()
                );
            }
        }
        let labels = [
            "contiguous_replay",
            "ring_overflow_resync",
            "lru_epoch_rotation_resync",
            "eviction_replayed_intact",
            "live_subscriber_pinned_epoch",
        ];
        for (label, count) in labels.into_iter().zip(cat) {
            assert!(count > 0, "SOMETIMES missed: {label}");
        }
    }

    #[test]
    fn in_memory_changelog_since_slices_contiguously_across_wrap_boundaries() {
        let log = InMemoryChangeLog::new().max_events_per_scope(4);
        let head0 = log.head_sync("s");
        assert_eq!(
            log.since_sync("s", &head0),
            ReplayResult::Events(Vec::new())
        );

        let mut revs = vec![head0.clone()];
        for i in 1..=7 {
            let ev = log
                .record_sync("s", vec![format!("T/{i}")], Vec::new())
                .expect("non-empty tag records event");
            revs.push(ev.rev.unwrap());
        }
        // Retained window holds seq 4, 5, 6, 7 (from = seq 3 ..= 6).
        assert!(matches!(
            log.since_sync("s", &revs[0]),
            ReplayResult::Resync { ref rev } if rev == &revs[7]
        ));
        assert!(matches!(
            log.since_sync("s", &revs[2]),
            ReplayResult::Resync { ref rev } if rev == &revs[7]
        ));

        let ReplayResult::Events(all_retained) = log.since_sync("s", &revs[3]) else {
            panic!("expected contiguous replay from oldest retained boundary");
        };
        assert_eq!(all_retained.len(), 4);
        assert_eq!(all_retained[0].rev.as_deref(), Some(revs[4].as_str()));
        assert_eq!(all_retained[3].rev.as_deref(), Some(revs[7].as_str()));

        let ReplayResult::Events(last_one) = log.since_sync("s", &revs[6]) else {
            panic!("expected single-event tail slice");
        };
        assert_eq!(last_one.len(), 1);
        assert_eq!(last_one[0].rev.as_deref(), Some(revs[7].as_str()));
        assert_eq!(last_one[0].tags, vec!["T/7"]);

        assert_eq!(
            log.since_sync("s", &revs[7]),
            ReplayResult::Events(Vec::new())
        );
        assert!(matches!(
            log.since_sync("s", "0000000000000000:6"),
            ReplayResult::Resync { ref rev } if rev == &revs[7]
        ));
        assert!(matches!(
            log.since_sync("s", "not-a-rev"),
            ReplayResult::Resync { ref rev } if rev == &revs[7]
        ));
    }
}
