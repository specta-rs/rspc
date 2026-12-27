//! The epilogue of a write: the reads that travel back with a mutation's reply.
//!
//! Every transport ends a mutation the same way. The write commits, its receipt says what changed,
//! and the reads that receipt makes stale run through ordinary query admission before the reply is
//! sent (`PROTOCOL.md` SFM-01 to SFM-05). This module owns the choice, order, budget and freshness
//! checks of those reads. A driver supplies three things: how to run one query for the caller, when
//! to stop, and where diagnostics go.

use std::{borrow::Cow, future::Future, panic::AssertUnwindSafe, pin::pin};

use futures_util::{
    FutureExt, StreamExt,
    future::{Either, select},
    stream::FuturesUnordered,
};
use rspc_procedure::{
    ContextEntry, Procedure, ProcedureKind, Procedures,
    freshness::{
        ChangeEvent, DEFAULT_MAX_TAGS, QueryFreshness, Revision, compute_etag,
        normalize_and_collapse_tags, tags_hit,
    },
};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::{Frame, Outcome};

/// Maximum number of offers inspected in one mutation (SFM-01).
pub const MAX_REFRESH_CANDIDATES: usize = 32;

/// Default number of extra reply bytes that inline reads may use.
pub const DEFAULT_REFRESH_OUTPUT_LIMIT: usize = 256 * 1024;

/// Default number of cursor-chained pages refreshed inline for one infinite query.
pub const DEFAULT_MAX_INFINITE_PAGES: usize = 5;

/// One query input a client offers to have refreshed.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub index: usize,
    pub path: Vec<String>,
    pub input: String,
    value: serde_json::Value,
    /// Optional cached ETag for ordinary single-page SFM (`unchanged: true` shortcut).
    pub etag: Option<String>,
    /// Optional forwarded read tags (for dynamic/repo-tracked queries).
    pub tags: Vec<String>,
    /// Optional loaded page count for server-side cursor-chained infinite SFM.
    pub pages: Option<usize>,
    /// Optional per-page ETags for infinite SFM (`etags[i]` corresponds to page `i`).
    pub etags: Vec<Option<String>>,
}

impl Candidate {
    /// Parse the `refresh` array of a mutation. Invalid offers are skipped and keep their index.
    /// `None` if the text is not a JSON array.
    pub fn parse_all(refresh: &str) -> Option<Vec<Self>> {
        let items: Vec<&RawValue> = serde_json::from_str(refresh).ok()?;
        Some(
            items
                .into_iter()
                .take(MAX_REFRESH_CANDIDATES)
                .enumerate()
                .filter_map(|(index, item)| Self::parse(index, item.get()))
                .collect(),
        )
    }

    fn parse(index: usize, text: &str) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Descriptor<'a> {
            path: Vec<String>,
            #[serde(borrow)]
            input: &'a RawValue,
            #[serde(default)]
            etag: Option<String>,
            #[serde(default)]
            tags: Vec<String>,
            #[serde(default)]
            pages: Option<usize>,
            #[serde(default)]
            etags: Vec<Option<String>>,
        }
        if !text.starts_with('{') {
            return None;
        }
        let Descriptor {
            path,
            input,
            etag,
            tags,
            pages,
            etags,
        } = serde_json::from_str(text).ok()?;
        if path.is_empty() || path.iter().any(String::is_empty) {
            return None;
        }
        if pages == Some(0) {
            return None;
        }
        let input = input.get().to_owned();
        let value = serde_json::from_str(&input).ok()?;
        if !unambiguous(&input, &value) {
            return None;
        }
        Some(Self {
            index,
            path,
            input,
            value,
            etag: etag.filter(|s| !s.is_empty()),
            tags: tags.into_iter().filter(|s| !s.is_empty()).collect(),
            pages,
            etags,
        })
    }
}

// The JSON is already valid. A Value can silently collapse duplicate names
// or round a number. Check the original tokens before trusting it for matching.
fn unambiguous(raw: &str, value: &serde_json::Value) -> bool {
    use serde_json::Value;

    fn members(value: &Value) -> usize {
        match value {
            Value::Object(map) => map.len() + map.values().map(members).sum::<usize>(),
            Value::Array(items) => items.iter().map(members).sum(),
            _ => 0,
        }
    }

    let mut count = 0;
    let mut bytes = raw.bytes().enumerate().peekable();
    while let Some((start, byte)) = bytes.next() {
        match byte {
            b'"' => {
                while let Some((_, c)) = bytes.next() {
                    match c {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b':' => count += 1,
            b'-' | b'0'..=b'9' => {
                while bytes
                    .next_if(|(_, c)| matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
                    .is_some()
                {}
                let end = bytes.peek().map_or(raw.len(), |(i, _)| *i);
                let token = &raw[start..end];
                let Ok(n) = token.parse::<serde_json::Number>() else {
                    return false;
                };
                if n.to_string() != token
                    || n.as_f64()
                        .is_some_and(|v| v.abs() >= 9_007_199_254_740_992.0)
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    count == members(value)
}

/// Exhaustive policy decision for an SFM candidate against freshness events.
///
/// `Evict` is structurally evaluated before `Refresh`, making tag-over-evict bypasses impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateAction {
    Evict,
    Refresh,
    Ignore,
}

/// Classify a single SFM candidate against freshness [`ChangeEvent`]
/// tags and evictions.
pub fn classify_candidate<TCtx>(
    c: &Candidate,
    change: Option<&ChangeEvent>,
    procedures: &Procedures<TCtx>,
) -> CandidateAction {
    let Some(change) = change else {
        return CandidateAction::Ignore;
    };
    let target = procedures.get(c.path.join(".").as_str());
    // Eviction ALWAYS dominates freshness write tags.
    if !change.evict.is_empty() {
        if tags_hit(&c.tags, &change.evict) {
            return CandidateAction::Evict;
        }
        if let Some(target) = target
            && (target.canonical_path().is_empty() || target.canonical_path() == c.path.as_slice())
            && tags_hit(target.freshness().static_reads.as_ref(), &change.evict)
        {
            return CandidateAction::Evict;
        }
    }
    if change.tags.is_empty() {
        return CandidateAction::Ignore;
    }
    let Some(target) = target else {
        return CandidateAction::Ignore;
    };
    // Verify canonical segmented path equality so literal dots cannot collide.
    if !target.canonical_path().is_empty() && target.canonical_path() != c.path.as_slice() {
        return CandidateAction::Ignore;
    }
    let static_reads = target.freshness().static_reads.as_ref();
    let tag_match = tags_hit(static_reads, &change.tags) || tags_hit(&c.tags, &change.tags);
    if tag_match {
        CandidateAction::Refresh
    } else {
        CandidateAction::Ignore
    }
}

/// Match SFM candidates against freshness [`ChangeEvent`] tags
/// (against target static reads and candidate forwarded tags).
///
/// Evicted tags (`change.evict`) never trigger inline SFM refresh. Clients remove evicted entries.
#[deny(clippy::wildcard_enum_match_arm)]
pub fn matching_candidates<'a, TCtx>(
    candidates: &'a [Candidate],
    change: Option<&'a ChangeEvent>,
    procedures: &'a Procedures<TCtx>,
) -> impl Iterator<Item = &'a Candidate> {
    candidates.iter().enumerate().filter_map(move |(i, c)| {
        let duplicate = candidates[..i]
            .iter()
            .any(|prev| prev.path == c.path && prev.value == c.value && prev.pages == c.pages);
        if duplicate {
            return None;
        }
        match classify_candidate(c, change, procedures) {
            CandidateAction::Refresh => Some(c),
            CandidateAction::Evict | CandidateAction::Ignore => None,
        }
    })
}

/// Limits on the reads of one mutation. The driver owns time and shared capacity.
#[derive(Clone, Copy, Debug)]
pub struct RefreshLimits {
    pub max_reads: usize,
    /// Reads in flight at once.
    pub concurrency: usize,
    pub max_infinite_pages: usize,
    /// Extra reply bytes, on top of the mutation's own reply.
    pub response_limit: usize,
}

impl Default for RefreshLimits {
    fn default() -> Self {
        Self {
            max_reads: MAX_REFRESH_CANDIDATES,
            concurrency: 2,
            max_infinite_pages: DEFAULT_MAX_INFINITE_PAGES,
            response_limit: DEFAULT_REFRESH_OUTPUT_LIMIT,
        }
    }
}

/// One query for the driver to run exactly like a call from the same client: a fresh root context,
/// the caller's call context, every middleware and all limits.
pub struct Read<'a, TCtx> {
    pub key: &'a str,
    pub procedure: &'a Procedure<TCtx>,
    pub input: Cow<'a, str>,
    /// Answer `unchanged` if the result still has this ETag.
    pub etag: Option<String>,
    /// Bytes left for all remaining reads. A larger reply is useless.
    pub budget: usize,
}

/// What the driver got from a [`Read`].
#[derive(Debug, Default)]
pub struct ReadReply {
    /// The complete envelope.
    pub json: String,
    pub ok: bool,
    /// The reply did not fit in [`Read::budget`].
    pub limit_exceeded: bool,
    pub fresh: Option<QueryFreshness>,
    pub unchanged: bool,
    pub data_json: Option<String>,
}

impl From<Frame> for ReadReply {
    fn from(frame: Frame) -> Self {
        Self {
            ok: frame.outcome == Outcome::Ok,
            json: frame.json,
            limit_exceeded: frame.limit_exceeded,
            fresh: frame.fresh,
            unchanged: frame.unchanged,
            data_json: frame.data_json,
        }
    }
}

/// Byte accounting for the `refreshed` array. Entries are whole or absent.
#[derive(Debug)]
pub struct RefreshBudget {
    remaining: usize,
    entries: Vec<String>,
}

impl RefreshBudget {
    /// `base_len` is the size of the mutation's reply and `limit` its LIM-02 limit.
    pub fn new(base_len: usize, limit: Option<usize>, refresh_limit: usize) -> Self {
        Self {
            remaining: limit
                .unwrap_or(usize::MAX)
                .saturating_sub(base_len)
                .min(refresh_limit),
            entries: Vec::new(),
        }
    }

    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Keep `entry` if it fits, including its share of the framing.
    pub fn push(&mut self, entry: String) -> bool {
        let framing = if self.entries.is_empty() {
            r#","refreshed":[]"#.len()
        } else {
            1
        };
        let extra = framing + entry.len();
        if extra > self.remaining {
            return false;
        }
        self.remaining -= extra;
        self.entries.push(entry);
        true
    }

    /// Add the entries to a confirmed `ok` envelope. Returns whether anything was added.
    pub fn splice(self, base: &mut Vec<u8>) -> bool {
        if self.entries.is_empty() || base.pop_if(|last| *last == b'}').is_none() {
            return false;
        }
        base.extend_from_slice(br#","refreshed":["#);
        base.extend_from_slice(self.entries.join(",").as_bytes());
        base.extend_from_slice(b"]}");
        true
    }
}

/// One element of `refreshed`, answering the offer at `index`.
fn encode_slot(index: usize, body: &str, fresh: Option<&str>) -> String {
    match fresh {
        Some(fresh) => format!(r#"{{"index":{index},{body},"fresh":{fresh}}}"#),
        None => format!(r#"{{"index":{index},{body}}}"#),
    }
}

struct Job<'a, TCtx> {
    index: usize,
    read: Read<'a, TCtx>,
    /// Page count and per-page ETags of an infinite offer.
    pages: Option<(usize, &'a [Option<String>])>,
}

/// The reads a committed write owes its caller.
pub struct Epilogue<'a, TCtx> {
    pub procedures: &'a Procedures<TCtx>,
    /// Call context the request of the write carried.
    pub context: &'a [ContextEntry],
    /// Whether the write's receipts are certified by a change log.
    pub versioned: bool,
    /// The receipt of the write, as sent to the client.
    pub change: Option<&'a ChangeEvent>,
    /// Offers of the client, matched against the receipt.
    pub candidates: &'a [Candidate],
    /// The handler asked for no inline reads ([`Frame::skip_single_flight`]).
    pub skip: bool,
    pub limits: RefreshLimits,
}

/// Whether `procedure` certifies its receipts with a change log ([`Epilogue::versioned`]).
pub fn is_versioned<TCtx>(procedure: &Procedure<TCtx>) -> bool {
    let runtime = procedure.freshness().runtime.as_ref();
    runtime.is_some_and(|rt| rt.changelog.is_some())
}

impl<'a, TCtx> Epilogue<'a, TCtx> {
    /// Run the reads until all are done, the budget is used up or `stop` resolves to a reason.
    ///
    /// Never fails: a read that is denied, stale, too large or late leaves its query to ordinary
    /// invalidation. `acquire` returns `None` when shared capacity is exhausted. `diagnostic` gets
    /// the offer index, if there is one, a fixed reason, and optional local detail (such as a
    /// cursor-stepper error).
    pub async fn run<P, Fut>(
        self,
        mut budget: RefreshBudget,
        acquire: impl Fn() -> Option<P>,
        read: impl Fn(Read<'a, TCtx>) -> Fut,
        stop: impl Future<Output = &'static str>,
        diagnostic: impl Fn(Option<usize>, &'static str, Option<&str>),
    ) -> RefreshBudget
    where
        Fut: Future<Output = ReadReply>,
    {
        if self.candidates.is_empty() {
            return budget;
        }
        if self.skip {
            diagnostic(None, "skip-single-flight", None);
            return budget;
        }
        if self.change.is_none() {
            diagnostic(None, "no-hints", None);
            return budget;
        }
        // A changelog-backed scope whose receipt has no certified revision has no watermark to hold
        // inline reads to. Skip them; the client reconciles through normal reads.
        let watermark = Watermark::of(self.change);
        if self.versioned && watermark.scope.is_some() && watermark.rev.is_none() {
            diagnostic(None, "degraded-receipt", None);
            return budget;
        }
        let evict = self.change.map_or(&[][..], |c| c.evict.as_slice());
        let mut jobs = self.jobs(&diagnostic).into_iter().peekable();
        if jobs.peek().is_none() {
            diagnostic(None, "no-match", None);
            return budget;
        }

        let max_pages = self.limits.max_infinite_pages;
        let (read, watermark) = (&read, &watermark);
        let mut stop = pin!(stop);
        let mut reads = FuturesUnordered::new();
        let reason = loop {
            if budget.remaining() == 0 {
                break "response-limit";
            }
            while reads.len() < self.limits.concurrency
                && let Some(mut job) = jobs.next()
            {
                let index = Some(job.index);
                let Some(permit) = acquire() else {
                    diagnostic(index, "capacity", None);
                    continue;
                };
                job.read.budget = budget.remaining();
                reads.push(
                    AssertUnwindSafe(async move {
                        let _permit = permit;
                        let entry = match job.pages {
                            Some((pages, etags)) => {
                                refresh_pages(
                                    &job,
                                    pages.min(max_pages),
                                    etags,
                                    read,
                                    watermark,
                                    evict,
                                )
                                .await
                            }
                            None => refresh_one(job.index, job.read, read, watermark, evict)
                                .await
                                .map_err(|reason| (reason, None)),
                        };
                        (index, entry)
                    })
                    .catch_unwind(),
                );
            }
            // `stop` is polled first, so an expired deadline starts no read.
            match select(stop.as_mut(), reads.next()).await {
                Either::Left((reason, _)) => break reason,
                Either::Right((None, _)) => return budget,
                Either::Right((Some(Ok((index, entry))), _)) => {
                    let (reason, detail) = match entry {
                        Err((reason, detail)) => (reason, detail),
                        Ok(entry) => {
                            if budget.push(entry) {
                                ("included", None)
                            } else {
                                ("response-limit", None)
                            }
                        }
                    };
                    diagnostic(index, reason, detail.as_deref());
                }
                Either::Right((Some(Err(_)), _)) => diagnostic(None, "read-panicked", None),
            }
        };
        // Report before the pending reads are dropped, so a driver can tell this from a disconnect.
        diagnostic(None, reason, None);
        drop(reads);
        budget
    }

    fn jobs(
        &self,
        diagnostic: &impl Fn(Option<usize>, &'static str, Option<&str>),
    ) -> Vec<Job<'a, TCtx>> {
        let mut remaining = self.limits.max_reads;
        let mut jobs = Vec::new();
        let procedures = self.procedures;
        for candidate in matching_candidates(self.candidates, self.change, procedures) {
            let index = Some(candidate.index);
            let Some((key, target)) = procedures.get_key_value(candidate.path.join(".").as_str())
            else {
                diagnostic(index, "unknown-query", None);
                continue;
            };
            if let Err(reason) = self.eligible(target) {
                diagnostic(index, reason, None);
                continue;
            }
            // An offer for more pages than allowed is refused rather than truncated.
            let reads = match candidate.pages {
                None => 1,
                Some(_)
                    if self.limits.max_infinite_pages == 0
                        || target.freshness().cursor_stepper.is_none() =>
                {
                    diagnostic(index, "infinite-disabled", None);
                    continue;
                }
                Some(pages) if pages > self.limits.max_infinite_pages => {
                    diagnostic(index, "infinite-page-limit", None);
                    continue;
                }
                Some(pages) => pages,
            };
            if reads > remaining {
                diagnostic(index, "read-limit", None);
                continue;
            }
            remaining -= reads;
            jobs.push(Job {
                index: candidate.index,
                read: Read {
                    key,
                    procedure: target,
                    input: Cow::Borrowed(&candidate.input),
                    etag: candidate.etag.clone(),
                    budget: 0,
                },
                pages: candidate.pages.map(|n| (n, candidate.etags.as_slice())),
            });
        }
        jobs
    }

    /// The query opts in too, and the write's request must carry every value the query declares.
    fn eligible(&self, target: &Procedure<TCtx>) -> Result<(), &'static str> {
        if target.kind() != ProcedureKind::Query || target.policy().single_flight != Some(true) {
            return Err("query-disabled");
        }
        if !target
            .context()
            .iter()
            .all(|q| self.context.iter().any(|m| m.spec.key == q.spec.key))
        {
            return Err("context-mismatch");
        }
        Ok(())
    }
}

/// The scope and revision an inline read must reach. A read from another scope or epoch, an
/// unversioned read after a versioned write, or a read behind the write is left out.
struct Watermark<'a> {
    scope: Option<&'a str>,
    rev: Option<Revision>,
}

impl<'a> Watermark<'a> {
    fn of(change: Option<&'a ChangeEvent>) -> Self {
        let scope = change.and_then(|c| c.scope.as_deref());
        Self {
            scope,
            rev: change
                .filter(|_| scope.is_some())
                .and_then(|c| c.rev.as_deref())
                .and_then(Revision::parse),
        }
    }

    fn met_by(&self, fresh: Option<&QueryFreshness>) -> bool {
        if self.scope.is_some() && fresh.and_then(|f| f.scope.as_deref()) != self.scope {
            return false;
        }
        let Some(rev) = &self.rev else { return true };
        fresh
            .and_then(|f| f.rev.as_deref())
            .and_then(Revision::parse)
            .is_some_and(|read| read.epoch == rev.epoch && read.seq >= rev.seq)
    }
}

async fn refresh_one<'a, TCtx, Fut: Future<Output = ReadReply>>(
    index: usize,
    read: Read<'a, TCtx>,
    run: &impl Fn(Read<'a, TCtx>) -> Fut,
    watermark: &Watermark<'_>,
    evict: &[String],
) -> Result<String, &'static str> {
    #[derive(Deserialize)]
    struct Success<'a> {
        #[serde(default, borrow, deserialize_with = "present")]
        data: Option<&'a RawValue>,
        #[serde(default, borrow)]
        fresh: Option<&'a RawValue>,
    }
    // Tell `"data": null` from an absent field.
    fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
        <&RawValue>::deserialize(d).map(Some)
    }

    let reply = run(read).await;
    if reply.limit_exceeded {
        return Err("response-limit");
    }
    if !reply.ok {
        return Err("read-failed");
    }
    if !watermark.met_by(reply.fresh.as_ref()) {
        return Err("stale-refresh");
    }
    // Tags the resolver recorded just now can hit an eviction the offer did not know about.
    if reply
        .fresh
        .as_ref()
        .is_some_and(|f| tags_hit(&f.tags, evict))
    {
        return Err("evicted");
    }
    let envelope: Success = serde_json::from_str(&reply.json).map_err(|_| "read-failed")?;
    let fresh = envelope.fresh.map(RawValue::get);
    match envelope.data {
        _ if reply.unchanged => Ok(encode_slot(index, r#""unchanged":true"#, fresh)),
        Some(data) => Ok(encode_slot(
            index,
            &format!(r#""data":{}"#, data.get()),
            fresh,
        )),
        None => Err("read-failed"),
    }
}

/// Follow the cursor of an infinite query through the pages the client has loaded (FRESH-07).
/// The slot is atomic: any page that fails drops all of them.
async fn refresh_pages<'a, TCtx, Fut: Future<Output = ReadReply>>(
    job: &Job<'a, TCtx>,
    pages: usize,
    etags: &[Option<String>],
    run: &impl Fn(Read<'a, TCtx>) -> Fut,
    watermark: &Watermark<'_>,
    evict: &[String],
) -> Result<String, (&'static str, Option<String>)> {
    let target = job.read.procedure;
    let stepper = target
        .freshness()
        .cursor_stepper
        .as_ref()
        .ok_or(("infinite-disabled", None))?;
    let mut input = job.read.input.to_string();
    let mut entries = Vec::with_capacity(pages);
    let mut tags = Vec::new();
    let mut etag_seed = String::new();
    // Freshness of the slot: the oldest certified revision of any page.
    let mut combined: Option<QueryFreshness> = None;
    let mut oldest: Option<Revision> = None;
    let mut unversioned = false;
    for page in 0..pages {
        let reply = run(Read {
            key: job.read.key,
            procedure: target,
            input: Cow::Owned(input.clone()),
            etag: etags.get(page).cloned().flatten(),
            budget: job.read.budget,
        })
        .await;
        if reply.limit_exceeded {
            return Err(("response-limit", None));
        }
        let data = reply
            .data_json
            .filter(|_| reply.ok)
            .ok_or(("read-failed", None))?;
        let etag = match reply.fresh {
            Some(fresh) => {
                // Tags a page recorded just now can hit an eviction the offer did not know about.
                if tags_hit(&fresh.tags, evict) {
                    return Err(("evicted", None));
                }
                match fresh.rev.as_deref().and_then(Revision::parse) {
                    Some(rev) => {
                        if oldest.as_ref().is_some_and(|prev| prev.epoch != rev.epoch) {
                            return Err(("inconsistent-epoch", None));
                        }
                        if oldest.as_ref().is_none_or(|prev| rev.seq < prev.seq) {
                            oldest = Some(rev);
                        }
                    }
                    None => unversioned = true,
                }
                tags.extend(fresh.tags.iter().cloned());
                let etag = fresh.etag.clone();
                match &mut combined {
                    Some(prev) if prev.scope != fresh.scope => {
                        return Err(("inconsistent-scope", None));
                    }
                    Some(prev) => {
                        prev.max_age_ms = prev.max_age_ms.into_iter().chain(fresh.max_age_ms).min();
                    }
                    None => combined = Some(fresh),
                }
                etag
            }
            None => {
                unversioned = true;
                compute_etag(data.as_bytes())
            }
        };
        etag_seed.push_str(&etag);
        etag_seed.push(':');
        let etag = serde_json::json!(etag);
        entries.push(if reply.unchanged {
            format!(r#"{{"unchanged":true,"etag":{etag}}}"#)
        } else {
            format!(r#"{{"data":{data},"etag":{etag}}}"#)
        });
        if page + 1 < pages {
            match stepper(&input, &data) {
                Ok(Some(next)) => input = next,
                Ok(None) => break,
                Err(err) => return Err(("cursor-error", Some(err))),
            }
        }
    }
    if let Some(fresh) = &mut combined {
        fresh.rev = oldest.filter(|_| !unversioned).map(|rev| rev.to_string());
        let max_tags = target
            .freshness()
            .runtime
            .as_ref()
            .map_or(DEFAULT_MAX_TAGS, |rt| rt.max_tags);
        fresh.tags = normalize_and_collapse_tags(tags, max_tags);
        if tags_hit(&fresh.tags, evict) {
            return Err(("evicted", None));
        }
        fresh.etag = compute_etag(etag_seed.as_bytes());
    }
    if !watermark.met_by(combined.as_ref()) {
        return Err(("stale-refresh", None));
    }
    let fresh = combined
        .map(|fresh| serde_json::to_string(&fresh))
        .transpose()
        .map_err(|_| ("read-failed", None))?;
    Ok(encode_slot(
        job.index,
        &format!(r#""pages":[{}]"#, entries.join(",")),
        fresh.as_deref(),
    ))
}
