//! rspc protocol v3. Drivers supply input, time, cancellation and I/O.
//! An encoder consumes one procedure at a time. Only the envelope crosses
//! the wire. Drivers keep private diagnostics and confirmed freshness metadata.
#![forbid(unsafe_code)]

pub mod refresh;

use rspc_procedure::{
    ConcurrencyLimit, ConcurrencyLimiter, ConcurrencyPermit, ContextErrorReason, DynOutput,
    PrepareError, ProcedureError, ProcedureKind, ProcedurePolicy, ProcedureStream, StreamFreshness,
    freshness::{
        ChangeEvent, ChangeLog, CollectedDeps, DEFAULT_CHANGE_BYTE_BUDGET, DEFAULT_MAX_TAGS, Deps,
        FreshnessRuntime, QueryFreshness, Revision, WILDCARD_TAG, collapse_change_to_budget,
        compute_etag,
    },
};
use serde::Serialize;
use serde_json::value::RawValue;
use std::{
    future::{Future, poll_fn},
    io::Write,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

pub const VERSION: u8 = 3;
pub const DEFAULT_RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_MUTATIONS: usize = 256;

/// The caller holds this permit until the write finishes, including supervised execution.
pub fn admit(
    kind: ProcedureKind,
    policy: &ProcedurePolicy,
    fallback: Option<&Arc<ConcurrencyLimiter>>,
) -> Result<Option<ConcurrencyPermit>, Busy> {
    if kind != ProcedureKind::Mutation {
        return Ok(None);
    }
    let limiter = match &policy.max_concurrent_mutations {
        ConcurrencyLimit::Limited(limiter) => Some(limiter),
        ConcurrencyLimit::Inherit => fallback,
        ConcurrencyLimit::Unlimited => None,
    };
    limiter.map(|l| l.try_acquire().ok_or(Busy)).transpose()
}

#[derive(Debug)]
pub struct Busy;

/// A transport may project these outcomes onto its own status codes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Ok,
    Domain,
    Middleware(u16),
    BadInput,
    BadContext(u16),
    Internal,
    Timeout,
    Unavailable,
    Done,
}

#[derive(Debug)]
pub struct Frame {
    pub outcome: Outcome,
    /// A complete tagged JSON envelope, without transport framing.
    pub json: String,
    /// Optional validated event ID for a tracked `Ok` subscription item (`PROTOCOL.md` RESUME-04).
    /// Always `None` on untracked items, unary calls, and all terminal frames.
    pub event_id: Option<String>,
    /// Freshness metadata emitted for a confirmed query success.
    pub fresh: Option<QueryFreshness>,
    /// Change metadata emitted for a confirmed mutation success.
    pub change: Option<ChangeEvent>,
    /// True when a conditional query matched the client's ETag (`unchanged: true`).
    pub unchanged: bool,
    /// Raw serialized `data` JSON for freshness-enabled queries (used for cursor-chained infinite SFM).
    pub data_json: Option<String>,
    /// Pending async mutation deps to record into a [`rspc_procedure::ChangeLog`] if present.
    pub pending_change: Option<Box<PendingChange>>,
    /// The mutation asked for no inline reads ([`Deps::skip_single_flight`]).
    pub skip_single_flight: bool,
    /// Private diagnostic. Never include this in a response.
    pub log_error: Option<String>,
    /// The bounded encoder stopped at its byte limit. A driver may have supplied
    /// a tighter optional budget than the actual procedure limit.
    pub limit_exceeded: bool,
}

/// Mutation freshness dependencies awaiting async recording into a [`rspc_procedure::freshness::ChangeLog`].
#[derive(Debug, Clone)]
pub struct PendingChange {
    pub runtime: FreshnessRuntime,
    pub scope: String,
    pub deps: CollectedDeps,
    /// Present when a handler already committed a transactional change and later recorded
    /// additional delta tags; if recording the delta fails, the response self-heals to a scope
    /// wildcard without failing the already-committed mutation.
    pub base_change: Option<ChangeEvent>,
}

impl Frame {
    fn new(outcome: Outcome, json: impl Into<String>) -> Self {
        Self {
            outcome,
            json: json.into(),
            event_id: None,
            fresh: None,
            change: None,
            unchanged: false,
            data_json: None,
            pending_change: None,
            skip_single_flight: false,
            log_error: None,
            limit_exceeded: false,
        }
    }

    /// Splice a bounded [`ChangeEvent`] into a terminal mutation frame (including failure/error
    /// frames when a transaction already committed).
    ///
    /// `change` metadata is independently bounded by [`DEFAULT_CHANGE_BYTE_BUDGET`] via tag
    /// collapsing and is exempt from `LIM-02` (which bounds procedure `data`), so attaching a
    /// committed change never fails a completed write.
    pub fn attach_change(&mut self, change: ChangeEvent, _limit: Option<usize>) {
        if change.is_empty() {
            return;
        }
        let Ok(encoded) = serde_json::to_string(&change) else {
            return;
        };
        self.splice_change_json(&encoded);
        self.change = Some(change);
    }

    /// Add inline reads to a confirmed mutation (`PROTOCOL.md` SFM-04).
    pub fn attach_refreshed(&mut self, reads: refresh::RefreshBudget) {
        if self.outcome == Outcome::Ok {
            let mut json = std::mem::take(&mut self.json).into_bytes();
            reads.splice(&mut json);
            self.json = String::from_utf8(json).unwrap_or_default();
        }
    }

    fn splice_change_json(&mut self, encoded: &str) {
        if !self.json.ends_with('}') {
            return;
        }
        // Replace an existing trailing `"change":{...}` if present (e.g. merging late delta tags).
        if let Some(prev) = self.change.as_ref()
            && let Ok(prev_encoded) = serde_json::to_string(prev)
        {
            let suffix = format!(r#","change":{prev_encoded}}}"#);
            if let Some(stripped) = self.json.strip_suffix(&suffix) {
                self.json = format!(r#"{stripped},"change":{encoded}}}"#);
                return;
            }
        }
        self.json.pop();
        self.json.push_str(r#","change":"#);
        self.json.push_str(encoded);
        self.json.push('}');
    }

    pub fn internal(reason: impl Into<String>) -> Self {
        Self {
            log_error: Some(reason.into()),
            ..Self::new(Outcome::Internal, INTERNAL_FAILURE_JSON)
        }
    }

    fn encode_json(
        label: &str,
        value: &impl Serialize,
        limit: Option<usize>,
    ) -> Result<String, Box<Frame>> {
        let limit = limit.unwrap_or(usize::MAX);
        let mut writer = BoundedWriter {
            buf: Vec::with_capacity(limit.min(128)),
            limit,
            exceeded: false,
        };
        let reason = match catch_unwind(AssertUnwindSafe(|| {
            serde_json::to_writer(&mut writer, value)
        })) {
            Ok(Ok(())) => match String::from_utf8(writer.buf) {
                Ok(json) => return Ok(json),
                Err(err) => format!("serialized JSON was not UTF-8: {err}"),
            },
            Ok(Err(_)) if writer.exceeded => {
                format!("serialized payload exceeded limit of {limit} bytes")
            }
            Ok(Err(err)) => err.to_string(),
            Err(panic) => format!("Serialize impl panicked: {}", format_panic(panic.as_ref())),
        };
        let mut frame = Self::internal(format!("failed to serialize {label}: {reason}"));
        frame.limit_exceeded = writer.exceeded;
        Err(Box::new(frame))
    }

    fn encode(outcome: Outcome, label: &str, value: &impl Serialize, limit: Option<usize>) -> Self {
        match Self::encode_json(label, value, limit) {
            Ok(json) => Self::new(outcome, json),
            Err(frame) => *frame,
        }
    }

    pub fn timeout() -> Self {
        Self::new(Outcome::Timeout, TIMEOUT_FAILURE_JSON)
    }

    pub fn unavailable() -> Self {
        Self::new(Outcome::Unavailable, UNAVAILABLE_FAILURE_JSON)
    }

    pub fn bad_input(message: &str) -> Self {
        Self::new(
            Outcome::BadInput,
            serde_json::to_string(&FailureEnvelope {
                kind: "failure",
                code: "BadInput",
                message,
            })
            .unwrap_or_else(|_| {
                r#"{"type":"failure","code":"BadInput","message":"invalid input"}"#.into()
            }),
        )
    }

    pub fn bad_context(
        status: u16,
        key: Option<&'static str>,
        reason: ContextErrorReason,
        message: &str,
    ) -> Self {
        let status = if (400..=499).contains(&status) {
            status
        } else {
            400
        };
        Self::new(
            Outcome::BadContext(status),
            serde_json::to_string(&BadContextEnvelope {
                kind: "failure",
                code: "BadContext",
                reason,
                key,
                message,
            })
            .unwrap_or_else(|_| {
                r#"{"type":"failure","code":"BadContext","reason":"invalid","message":"invalid context"}"#
                    .into()
            }),
        )
    }

    /// Map a [`PrepareError`] to a wire [`Frame`] with transport-selected status code for
    /// `BadContext` rejections (e.g. `401` for HTTP auth schemes, `400` otherwise).
    pub fn from_prepare_error(
        err: PrepareError,
        status_for: impl FnOnce(Option<&'static str>, ContextErrorReason) -> u16,
    ) -> Self {
        match err {
            PrepareError::BadContext {
                key,
                reason,
                message,
            } => Self::bad_context(status_for(key, reason), key, reason, &message),
            PrepareError::BadResume(msg) => Self::bad_input(msg),
            PrepareError::ParserPanicked { key, payload } => Self::internal(format!(
                "call context parser for '{key}' panicked: {}",
                format_panic(payload.as_ref())
            )),
            PrepareError::Internal(msg) => Self::internal(msg),
        }
    }

    pub fn error(err: ProcedureError, limit: Option<usize>) -> Self {
        catch_unwind(AssertUnwindSafe(|| Self::encode_error(err, limit))).unwrap_or_else(|panic| {
            Self::internal(format!(
                "encoding procedure error panicked: {}",
                format_panic(panic.as_ref())
            ))
        })
    }

    fn encode_error(err: ProcedureError, limit: Option<usize>) -> Self {
        let (error, kind, label, outcome) = match err {
            ProcedureError::Deserialize(err) => return Self::bad_input(&err.to_string()),
            ProcedureError::Preparation(err) => return Self::from_prepare_error(err, |_, _| 400),
            ProcedureError::Resolver(err) | ProcedureError::Middleware(err)
                if err.status() >= 500 =>
            {
                return Self::internal(format!("internal error status {}: {err:?}", err.status()));
            }
            ProcedureError::Resolver(err) => (err, "error", "domain error", Outcome::Domain),
            ProcedureError::Middleware(err) => {
                let status = match err.status() {
                    s @ 400..=499 => s,
                    _ => 422,
                };
                (
                    err,
                    "middleware_error",
                    "middleware error",
                    Outcome::Middleware(status),
                )
            }
            other => return Self::internal(format_procedure_error(&other)),
        };
        let envelope = ErrorEnvelope {
            kind,
            error: error.value(),
        };
        Self::encode(outcome, label, &envelope, limit)
    }

    fn encode_data(out: DynOutput<'_>, limit: Option<usize>) -> Result<String, Box<Frame>> {
        let Some(data) = out.as_serialize() else {
            return Err(Box::new(Self::internal(
                "procedure yielded non-serializable output",
            )));
        };
        Self::encode_json("procedure output", &data, limit)
    }

    fn success(
        out: DynOutput<'_>,
        freshness_ctx: Option<UnaryFreshness>,
        limit: Option<usize>,
    ) -> Self {
        let Some(fctx) = freshness_ctx else {
            let Some(data) = out.as_serialize() else {
                return Self::internal("procedure yielded non-serializable output");
            };
            let envelope = OkEnvelope {
                kind: "ok",
                data,
                fresh: None,
                change: None,
            };
            return Self::encode(Outcome::Ok, "procedure output", &envelope, limit);
        };

        let max_tags = fctx
            .stream
            .runtime
            .as_ref()
            .map_or(DEFAULT_MAX_TAGS, |r| r.max_tags);
        let collected = fctx.stream.deps.finalize(max_tags);
        let scope = fctx.stream.deps.scope().map(str::to_owned);

        let data_json = match Self::encode_data(out, limit) {
            Ok(s) => s,
            Err(mut frame) => {
                if fctx.kind == ProcedureKind::Mutation {
                    attach_mutation_freshness(&mut frame, collected, fctx.stream.runtime, scope);
                }
                return *frame;
            }
        };

        match fctx.kind {
            ProcedureKind::Query => {
                let etag = compute_etag(data_json.as_bytes());
                let max_age = fctx
                    .stream
                    .max_age
                    .into_iter()
                    .chain(collected.max_age)
                    .min();
                let fresh = QueryFreshness {
                    scope,
                    rev: (!collected.unversioned).then_some(collected.rev).flatten(),
                    tags: collected.reads,
                    etag: etag.clone(),
                    max_age_ms: max_age.map(|d| d.as_millis().min(u64::MAX as u128) as u64),
                };
                if fctx.expected_etag.as_deref() == Some(etag.as_str()) {
                    let envelope = UnchangedEnvelope {
                        kind: "ok",
                        unchanged: true,
                        fresh: &fresh,
                    };
                    let mut frame = Self::encode(Outcome::Ok, "procedure output", &envelope, limit);
                    if frame.outcome == Outcome::Ok {
                        frame.fresh = Some(fresh);
                        frame.unchanged = true;
                        frame.data_json = Some(data_json);
                    }
                    return frame;
                }
                let Ok(raw_data) = RawValue::from_string(data_json.clone()) else {
                    return Self::internal("serialized query output was not valid JSON");
                };
                let envelope = OkEnvelope {
                    kind: "ok",
                    data: raw_data,
                    fresh: Some(&fresh),
                    change: None,
                };
                let mut frame = Self::encode(Outcome::Ok, "procedure output", &envelope, limit);
                if frame.outcome == Outcome::Ok {
                    frame.fresh = Some(fresh);
                    frame.data_json = Some(data_json);
                }
                frame
            }
            ProcedureKind::Mutation => {
                let Ok(raw_data) = RawValue::from_string(data_json) else {
                    let mut frame = Self::internal("serialized mutation output was not valid JSON");
                    attach_mutation_freshness(&mut frame, collected, fctx.stream.runtime, scope);
                    return frame;
                };
                let envelope = OkEnvelope {
                    kind: "ok",
                    data: raw_data,
                    fresh: None,
                    change: None,
                };
                let mut frame = Self::encode(Outcome::Ok, "procedure output", &envelope, limit);
                frame.skip_single_flight = collected.skip_single_flight;
                attach_mutation_freshness(&mut frame, collected, fctx.stream.runtime, scope);
                frame
            }
            ProcedureKind::Subscription => {
                let Ok(raw_data) = RawValue::from_string(data_json) else {
                    return Self::internal("serialized subscription item was not valid JSON");
                };
                let envelope = OkEnvelope {
                    kind: "ok",
                    data: raw_data,
                    fresh: None,
                    change: None,
                };
                Self::encode(Outcome::Ok, "procedure output", &envelope, limit)
            }
        }
    }
}

fn attach_mutation_freshness(
    frame: &mut Frame,
    mut collected: CollectedDeps,
    runtime: Option<FreshnessRuntime>,
    scope: Option<String>,
) {
    let committed = collected.committed_change.take();
    let has_delta = !collected.writes.is_empty() || !collected.evicts.is_empty();
    let has_changelog = runtime
        .as_ref()
        .and_then(|r| r.changelog.as_ref())
        .is_some();
    let max_tags = runtime.as_ref().map_or(DEFAULT_MAX_TAGS, |r| r.max_tags);

    match (committed, has_delta) {
        (Some(ev), false) => {
            frame.attach_change(ev, None);
        }
        (Some(ev), true) => {
            if let (true, Some(rt), Some(scope_str)) = (has_changelog, runtime, scope) {
                frame.attach_change(ev.clone(), None);
                frame.pending_change = Some(Box::new(PendingChange {
                    runtime: rt,
                    scope: scope_str,
                    deps: collected,
                    base_change: Some(ev),
                }));
            } else {
                let merged = merge_delta_without_changelog(ev, collected, max_tags);
                frame.attach_change(merged, None);
            }
        }
        (None, true) => match (has_changelog, runtime, scope) {
            (true, Some(rt), Some(scope_str)) => {
                frame.pending_change = Some(Box::new(PendingChange {
                    runtime: rt,
                    scope: scope_str,
                    deps: collected,
                    base_change: None,
                }));
            }
            (_, _, scope) => {
                frame.attach_change(
                    ChangeEvent {
                        scope,
                        from: None,
                        rev: None,
                        tags: collected.writes,
                        evict: collected.evicts,
                    },
                    None,
                );
            }
        },
        (None, false) => {}
    }
}

fn merge_delta_without_changelog(
    base: ChangeEvent,
    delta: CollectedDeps,
    max_tags: usize,
) -> ChangeEvent {
    let mut tags = base.tags;
    tags.extend(delta.writes);
    let mut evict = base.evict;
    evict.extend(delta.evicts);
    let (tags, evict) =
        collapse_change_to_budget(tags, evict, max_tags, DEFAULT_CHANGE_BYTE_BUDGET);
    ChangeEvent {
        scope: base.scope,
        from: base.from,
        rev: base.rev,
        tags,
        evict,
    }
}

fn merge_recorded_delta(base: ChangeEvent, delta: ChangeEvent, max_tags: usize) -> ChangeEvent {
    let mut tags = base.tags;
    tags.extend(delta.tags);
    let mut evict = base.evict;
    evict.extend(delta.evict);
    let (tags, evict) =
        collapse_change_to_budget(tags, evict, max_tags, DEFAULT_CHANGE_BYTE_BUDGET);

    let merged_revs = match (
        base.rev.as_deref().and_then(Revision::parse),
        delta.from.as_deref().and_then(Revision::parse),
        delta.rev.as_deref().and_then(Revision::parse),
    ) {
        (Some(r1), Some(f2), Some(r2))
            if base.scope == delta.scope
                && r1.epoch == f2.epoch
                && f2.epoch == r2.epoch
                && r2.seq > f2.seq =>
        {
            if f2.seq == r1.seq {
                Some((base.from, delta.rev))
            } else if f2.seq > r1.seq {
                Some((delta.from, delta.rev))
            } else {
                None
            }
        }
        _ => None,
    };

    if let Some((from, rev)) = merged_revs {
        ChangeEvent {
            scope: base.scope,
            from,
            rev,
            tags,
            evict,
        }
    } else {
        ChangeEvent {
            scope: base.scope.or(delta.scope),
            from: None,
            rev: None,
            tags: vec![WILDCARD_TAG.to_owned()],
            evict,
        }
    }
}

fn fallback_wildcard_change(
    base: ChangeEvent,
    extra_evicts: Vec<String>,
    max_tags: usize,
) -> ChangeEvent {
    let mut evict = base.evict;
    evict.extend(extra_evicts);
    let (_, evict) = collapse_change_to_budget(
        vec![WILDCARD_TAG.to_owned()],
        evict,
        max_tags,
        DEFAULT_CHANGE_BYTE_BUDGET,
    );
    ChangeEvent {
        scope: base.scope,
        from: None,
        rev: None,
        tags: vec![WILDCARD_TAG.to_owned()],
        evict,
    }
}

#[derive(Debug)]
struct UnaryFreshness {
    kind: ProcedureKind,
    stream: StreamFreshness,
    expected_etag: Option<String>,
}

/// One successful unary value is tentative until the producer ends.
/// Once a terminal frame has been returned, all further steps are ignored.
#[derive(Debug)]
pub struct Encoder {
    state: State,
    limit: Option<usize>,
}

#[derive(Debug)]
enum State {
    Unary(Option<Box<UnaryFreshness>>),
    Confirm(Box<Frame>),
    Streaming { resumable: bool },
    Finished,
}

impl Encoder {
    pub fn unary(limit: Option<usize>) -> Self {
        Self {
            state: State::Unary(None),
            limit,
        }
    }

    pub fn unary_with_freshness(
        limit: Option<usize>,
        kind: ProcedureKind,
        freshness: Option<StreamFreshness>,
        expected_etag: Option<String>,
    ) -> Self {
        let fctx = freshness.map(|stream| {
            Box::new(UnaryFreshness {
                kind,
                stream,
                expected_etag,
            })
        });
        Self {
            state: State::Unary(fctx),
            limit,
        }
    }

    pub fn subscription(limit: Option<usize>) -> Self {
        Self {
            state: State::Streaming { resumable: false },
            limit,
        }
    }

    /// Let tracked subscription items carry event IDs (`PROTOCOL.md` RESUME-04). Unary encoders
    /// are unaffected.
    pub fn resumable(mut self, resumable: bool) -> Self {
        self.set_resumable(resumable);
        self
    }

    fn set_resumable(&mut self, resumable: bool) {
        if let State::Streaming { resumable: slot } = &mut self.state {
            *slot = resumable;
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Finished)
    }

    pub fn shutdown(&mut self) -> Option<Frame> {
        if self.is_finished() {
            return None;
        }
        self.state = State::Finished;
        Some(Frame::unavailable())
    }

    /// None means poll again unless [Self::is_finished] is true.
    pub fn on_next(
        &mut self,
        item: Option<Result<DynOutput<'_>, ProcedureError>>,
    ) -> Option<Frame> {
        let state = std::mem::replace(&mut self.state, State::Finished);
        Some(match (state, item) {
            (State::Finished, _) => return None,
            (State::Confirm(frame), None) => *frame,
            (State::Confirm(prev), Some(_)) => {
                let mut frame = Frame::internal("query or mutation yielded more than one item");
                if let Some(ev) = prev.change {
                    frame.attach_change(ev, None);
                }
                frame
            }
            (State::Unary(freshness), None) => {
                let mut frame = Frame::internal("query or mutation yielded zero items");
                if let Some(ev) = freshness.and_then(|f| f.stream.deps.committed_change()) {
                    frame.attach_change(ev, None);
                }
                frame
            }
            (State::Streaming { .. }, None) => Frame::new(Outcome::Done, r#"{"type":"done"}"#),
            (State::Streaming { .. }, Some(Err(e @ ProcedureError::Deserialize(_)))) => {
                Frame::internal(format_procedure_error(&e))
            }
            (State::Unary(freshness), Some(Err(err))) => {
                let mut frame = Frame::error(err, self.limit);
                if let Some(ev) = freshness.and_then(|f| f.stream.deps.committed_change()) {
                    frame.attach_change(ev, None);
                }
                frame
            }
            (_, Some(Err(err))) => Frame::error(err, self.limit),
            (State::Unary(freshness), Some(Ok(out))) => {
                if out.event_id().is_some() {
                    let mut frame = Frame::internal("unary procedure emitted an event id");
                    if let Some(ev) = freshness.and_then(|f| f.stream.deps.committed_change()) {
                        frame.attach_change(ev, None);
                    }
                    return Some(frame);
                }
                let frame = Frame::success(out, freshness.map(|f| *f), self.limit);
                if frame.outcome == Outcome::Ok {
                    self.state = State::Confirm(Box::new(frame));
                    return None;
                }
                frame
            }
            (State::Streaming { resumable }, Some(Ok(out))) => {
                let event_id = match out.event_id() {
                    Some(_) if !resumable => {
                        return Some(Frame::internal(
                            "non-resumable subscription emitted an event id",
                        ));
                    }
                    Some(id) if !rspc_procedure::is_valid_event_id(id) => {
                        return Some(Frame::internal("subscription emitted invalid event id"));
                    }
                    id => id.map(str::to_owned),
                };
                let mut frame = Frame::success(out, None, self.limit);
                if frame.outcome == Outcome::Ok {
                    frame.event_id = event_id;
                    self.state = State::Streaming { resumable };
                }
                frame
            }
        })
    }
}

/// Own a stream across awaits, including cancellation before the first poll.
pub struct Call {
    stream: Option<ProcedureStream>,
    encoder: Encoder,
    mutation_deps: Option<Deps>,
    report_drop_panic: Option<fn(&str)>,
}

impl Call {
    pub fn new(stream: ProcedureStream, kind: ProcedureKind, limit: Option<usize>) -> Self {
        Self::new_with_etag(stream, kind, limit, None)
    }

    pub fn new_with_etag(
        mut stream: ProcedureStream,
        kind: ProcedureKind,
        limit: Option<usize>,
        expected_etag: Option<String>,
    ) -> Self {
        let freshness = stream.take_freshness();
        let mutation_deps = (kind == ProcedureKind::Mutation)
            .then(|| freshness.as_ref().map(|f| f.deps.clone()))
            .flatten();
        let encoder = match kind {
            ProcedureKind::Subscription => Encoder::subscription(limit),
            ProcedureKind::Mutation => Encoder::unary_with_freshness(limit, kind, freshness, None),
            ProcedureKind::Query => {
                Encoder::unary_with_freshness(limit, kind, freshness, expected_etag)
            }
        };
        Self {
            stream: Some(stream),
            encoder,
            mutation_deps,
            report_drop_panic: None,
        }
    }

    /// Let tracked items of a subscription call carry event IDs (`PROTOCOL.md` RESUME-04).
    pub fn resumable(mut self, resumable: bool) -> Self {
        self.encoder.set_resumable(resumable);
        self
    }

    /// Receive private diagnostics even when cancellation drops the future.
    pub fn on_drop_panic(mut self, report: fn(&str)) -> Self {
        self.report_drop_panic = Some(report);
        self
    }

    pub async fn next_frame(&mut self) -> Option<Frame> {
        poll_fn(|cx| self.poll_next_frame(cx)).await
    }

    /// Poll the next encoded frame. The call retains all progress between polls.
    pub fn poll_next_frame(&mut self, cx: &mut Context<'_>) -> Poll<Option<Frame>> {
        let Some(stream) = self.stream.as_mut() else {
            return Poll::Ready(None);
        };
        // A deferred decoder can reject during subscription setup. Only errors
        // from the item stream itself are subject to SSE-06.
        if let Err(err) = ready!(stream.poll_setup(cx)) {
            let frame = Frame::error(err, self.encoder.limit);
            self.close();
            return Poll::Ready(Some(frame));
        }
        loop {
            let item = ready!(stream.poll_next(cx));
            if let Some(frame) = self.encoder.on_next(item) {
                if self.encoder.is_finished() {
                    self.close();
                }
                return Poll::Ready(Some(frame));
            }
        }
    }

    /// The driver constructs the timer. A single deadline covers both unary polls and any
    /// freshness changelog recording.
    pub async fn unary(mut self, deadline: Option<impl Future<Output = ()>>) -> Frame {
        async fn race_deadline<T, D: Future<Output = ()>>(
            fut: impl Future<Output = T>,
            mut deadline: std::pin::Pin<&mut Option<D>>,
        ) -> Option<T> {
            let mut fut = pin!(fut);
            poll_fn(|cx| {
                if let Poll::Ready(val) = fut.as_mut().poll(cx) {
                    return Poll::Ready(Some(val));
                }
                match deadline.as_mut().as_pin_mut() {
                    Some(timer) => timer.poll(cx).map(|()| None),
                    None => Poll::Pending,
                }
            })
            .await
        }

        let mut deadline = pin!(deadline);
        let Some(frame) = race_deadline(self.next_frame(), deadline.as_mut()).await else {
            let mut timeout = Frame::timeout();
            if let Some(ev) = self.mutation_deps.as_ref().and_then(Deps::committed_change) {
                timeout.attach_change(ev, None);
            }
            return timeout;
        };
        let mut frame = frame.unwrap_or_else(|| Frame::internal("missing unary result"));
        if let Some(pending) = frame.pending_change.take()
            && let Some(changelog) = pending.runtime.changelog
        {
            let max_tags = pending.runtime.max_tags;
            let delta_evicts = pending.deps.evicts.clone();
            // An unrecorded delta is never certified by an earlier base revision: self-heal to
            // an uncertified scope wildcard that still carries every committed and pending evict.
            let has_base = pending.base_change.is_some();
            let base = pending.base_change.unwrap_or_else(|| ChangeEvent {
                scope: Some(pending.scope.clone()),
                from: None,
                rev: None,
                tags: Vec::new(),
                evict: Vec::new(),
            });
            let record = changelog.record(&pending.scope, pending.deps.writes, pending.deps.evicts);
            match race_deadline(record, deadline.as_mut()).await {
                Some(Ok(Some(event))) => {
                    let final_event = if has_base {
                        merge_recorded_delta(base, event, max_tags)
                    } else {
                        event
                    };
                    frame.attach_change(final_event, None);
                }
                Some(Ok(None)) => {
                    frame.attach_change(
                        fallback_wildcard_change(base, delta_evicts, max_tags),
                        None,
                    );
                }
                Some(Err(_)) | None if has_base => {
                    // A transactional commit already succeeded; self-heal by widening to a
                    // scope wildcard instead of failing the committed mutation with 500.
                    frame.attach_change(
                        fallback_wildcard_change(base, delta_evicts, max_tags),
                        None,
                    );
                }
                Some(Err(err)) => {
                    return Frame::internal(format!("freshness changelog record failed: {err}"));
                }
                None => return Frame::timeout(),
            }
        }
        frame
    }

    fn close(&mut self) {
        if let Some(stream) = self.stream.take()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(stream)))
            && let Some(report) = self.report_drop_panic
        {
            let _ = catch_unwind(AssertUnwindSafe(|| report(format_panic(payload.as_ref()))));
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.close();
    }
}
const INTERNAL_FAILURE_JSON: &str =
    r#"{"type":"failure","code":"Internal","message":"internal server error"}"#;
const TIMEOUT_FAILURE_JSON: &str =
    r#"{"type":"failure","code":"Timeout","message":"procedure timed out"}"#;
const UNAVAILABLE_FAILURE_JSON: &str =
    r#"{"type":"failure","code":"Unavailable","message":"service unavailable"}"#;
#[derive(Serialize)]
struct OkEnvelope<'a, T: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    data: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    fresh: Option<&'a QueryFreshness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    change: Option<&'a ChangeEvent>,
}

#[derive(Serialize)]
struct UnchangedEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    unchanged: bool,
    fresh: &'a QueryFreshness,
}

#[derive(Serialize)]
struct ErrorEnvelope<E: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    error: E,
}

#[derive(Serialize)]
struct FailureEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    code: &'static str,
    message: &'a str,
}

#[derive(Serialize)]
struct BadContextEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    code: &'static str,
    reason: ContextErrorReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'static str>,
    message: &'a str,
}

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() > self.limit - self.buf.len() {
            self.exceeded = true;
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Extract a human-readable message from a caught panic payload for server-side logging only
/// (`ENV-06`: MUST NOT be sent in any response).
pub fn format_panic(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

/// Format a [`ProcedureError`] for server-side logging (`ENV-06`: MUST NOT be sent in responses).
pub fn format_procedure_error(err: &ProcedureError) -> String {
    match err {
        ProcedureError::Unwind(payload) => {
            format!("panic: {}", format_panic(payload.as_ref()))
        }
        other => format!("{other:?}"),
    }
}
