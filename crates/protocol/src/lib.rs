//! rspc protocol v3. Drivers supply input, time, cancellation and I/O.
//! An encoder consumes one procedure at a time. Only the envelope crosses
//! the wire. Drivers keep private diagnostics and a local copy of confirmed hints.
#![forbid(unsafe_code)]

use rspc_procedure::{
    freshness::{
        compute_etag, ChangeEvent, CollectedDeps, FreshnessRuntime, QueryFreshness, Revision,
        DEFAULT_MAX_TAGS,
    },
    ConcurrencyLimit, ConcurrencyLimiter, ConcurrencyPermit, DynOutput, Invalidation,
    Invalidations, ProcedureError, ProcedureKind, ProcedurePolicy, ProcedureStream,
    StreamFreshness,
};
use serde::Serialize;
use serde_json::value::RawValue;
use std::{
    future::{poll_fn, Future},
    io::Write,
    panic::{catch_unwind, AssertUnwindSafe},
    pin::pin,
    sync::Arc,
    task::{ready, Context, Poll},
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
    /// Local copies for optional post-write work. Empty on every failure.
    pub invalidations: Vec<Invalidation>,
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
}

impl Frame {
    fn new(outcome: Outcome, json: impl Into<String>) -> Self {
        Self {
            outcome,
            json: json.into(),
            invalidations: Vec::new(),
            fresh: None,
            change: None,
            unchanged: false,
            data_json: None,
            pending_change: None,
            log_error: None,
            limit_exceeded: false,
        }
    }

    /// Splice a recorded [`ChangeEvent`] into a confirmed `Ok` mutation frame, enforcing the
    /// configured serialized response byte limit (`PROTOCOL.md` LIM-02).
    pub fn attach_change(&mut self, change: ChangeEvent, limit: Option<usize>) {
        if self.outcome != Outcome::Ok || change.is_empty() {
            return;
        }
        let encoded = match serde_json::to_string(&change) {
            Ok(encoded) => encoded,
            Err(err) => {
                *self = Self::internal(format!("failed to serialize change event: {err}"));
                return;
            }
        };
        if let Some(max) = limit {
            let new_len = self
                .json
                .len()
                .saturating_add(r#","change":"#.len())
                .saturating_add(encoded.len());
            if new_len > max {
                let mut frame = Self::internal(format!(
                    "failed to serialize procedure output: serialized payload exceeded limit of {max} bytes"
                ));
                frame.limit_exceeded = true;
                *self = frame;
                return;
            }
        }
        if self.json.ends_with('}') {
            self.json.pop();
            self.json.push_str(r#","change":"#);
            self.json.push_str(&encoded);
            self.json.push('}');
        }
        self.change = Some(change);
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
            ProcedureError::Resolver(err) | ProcedureError::Middleware(err)
                if err.status() >= 500 =>
            {
                return Self::internal(format!("internal error status {}: {err:?}", err.status()))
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
        invalidations: Vec<Invalidation>,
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
                invalidations: &invalidations,
                fresh: None,
                change: None,
            };
            let mut frame = Self::encode(Outcome::Ok, "procedure output", &envelope, limit);
            if frame.outcome == Outcome::Ok {
                frame.invalidations = invalidations;
            }
            return frame;
        };

        let data_json = match Self::encode_data(out, limit) {
            Ok(s) => s,
            Err(frame) => return *frame,
        };
        let max_tags = fctx
            .stream
            .runtime
            .as_ref()
            .map_or(DEFAULT_MAX_TAGS, |r| r.max_tags);
        let collected = fctx.stream.deps.finalize(max_tags);
        let scope = fctx.stream.scope;

        match fctx.kind {
            ProcedureKind::Query => {
                let etag = compute_etag(data_json.as_bytes());
                let unversioned = fctx.stream.unversioned || collected.unversioned;
                let max_age = fctx
                    .stream
                    .max_age
                    .into_iter()
                    .chain(collected.max_age)
                    .min();
                let fresh = QueryFreshness {
                    scope,
                    rev: (!unversioned).then_some(fctx.stream.rev).flatten(),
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
                    invalidations: &invalidations,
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
                let has_writes = !collected.writes.is_empty() || !collected.evicts.is_empty();
                let has_changelog = fctx
                    .stream
                    .runtime
                    .as_ref()
                    .and_then(|r| r.changelog.as_ref())
                    .is_some();

                let (inline_change, pending_change) = if has_writes {
                    if let (true, Some(runtime), Some(scope_str)) =
                        (has_changelog, fctx.stream.runtime.clone(), scope.clone())
                    {
                        (
                            None,
                            Some(Box::new(PendingChange {
                                runtime,
                                scope: scope_str,
                                deps: collected,
                            })),
                        )
                    } else {
                        (
                            Some(ChangeEvent {
                                scope,
                                from: None,
                                rev: None,
                                tags: collected.writes,
                                evict: collected.evicts,
                            }),
                            None,
                        )
                    }
                } else {
                    (None, None)
                };

                let Ok(raw_data) = RawValue::from_string(data_json) else {
                    return Self::internal("serialized mutation output was not valid JSON");
                };
                let envelope = OkEnvelope {
                    kind: "ok",
                    data: raw_data,
                    invalidations: &invalidations,
                    fresh: None,
                    change: inline_change.as_ref(),
                };
                let mut frame = Self::encode(Outcome::Ok, "procedure output", &envelope, limit);
                if frame.outcome == Outcome::Ok {
                    frame.invalidations = invalidations;
                    frame.change = inline_change;
                    frame.pending_change = pending_change;
                }
                frame
            }
            ProcedureKind::Subscription => {
                let Ok(raw_data) = RawValue::from_string(data_json) else {
                    return Self::internal("serialized subscription item was not valid JSON");
                };
                let envelope = OkEnvelope {
                    kind: "ok",
                    data: raw_data,
                    invalidations: &[],
                    fresh: None,
                    change: None,
                };
                Self::encode(Outcome::Ok, "procedure output", &envelope, limit)
            }
        }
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
    Unary(Option<Invalidations>, Option<Box<UnaryFreshness>>),
    Confirm(Box<Frame>),
    Streaming,
    Finished,
}

impl Encoder {
    pub fn unary(limit: Option<usize>, hints: Option<Invalidations>) -> Self {
        Self {
            state: State::Unary(hints, None),
            limit,
        }
    }

    pub fn unary_with_freshness(
        limit: Option<usize>,
        hints: Option<Invalidations>,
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
            state: State::Unary(hints, fctx),
            limit,
        }
    }

    pub fn subscription(limit: Option<usize>) -> Self {
        Self {
            state: State::Streaming,
            limit,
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
            (State::Confirm(_), Some(_)) => {
                Frame::internal("query or mutation yielded more than one item")
            }
            (State::Unary(_, _), None) => Frame::internal("query or mutation yielded zero items"),
            (State::Streaming, None) => Frame::new(Outcome::Done, r#"{"type":"done"}"#),
            (State::Streaming, Some(Err(e @ ProcedureError::Deserialize(_)))) => {
                Frame::internal(format_procedure_error(&e))
            }
            (_, Some(Err(err))) => Frame::error(err, self.limit),
            (State::Unary(hints, freshness), Some(Ok(out))) => {
                let frame = Frame::success(
                    out,
                    hints.map(|h| h.take()).unwrap_or_default(),
                    freshness.map(|f| *f),
                    self.limit,
                );
                if frame.outcome == Outcome::Ok {
                    self.state = State::Confirm(Box::new(frame));
                    return None;
                }
                frame
            }
            (State::Streaming, Some(Ok(out))) => {
                let frame = Frame::success(out, Vec::new(), None, self.limit);
                if frame.outcome == Outcome::Ok {
                    self.state = State::Streaming;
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
        let encoder = match kind {
            ProcedureKind::Subscription => Encoder::subscription(limit),
            ProcedureKind::Mutation => Encoder::unary_with_freshness(
                limit,
                stream.take_invalidations(),
                kind,
                freshness,
                None,
            ),
            ProcedureKind::Query => {
                Encoder::unary_with_freshness(limit, None, kind, freshness, expected_etag)
            }
        };
        Self {
            stream: Some(stream),
            encoder,
            report_drop_panic: None,
        }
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
        // Drivers that need a separate start acknowledgement can take this
        // failure before constructing a Call. It precedes stream semantics.
        if let Some(err) = stream.take_immediate_error() {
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
            return Frame::timeout();
        };
        let mut frame = frame.unwrap_or_else(|| Frame::internal("missing unary result"));
        if let Some(pending) = frame.pending_change.take() {
            if let Some(changelog) = pending.runtime.changelog {
                // Pre-check projected LIM-02 response size BEFORE advancing the changelog so a
                // response-limit failure never advances scope revisions or notifies subscribers.
                if let Some(max) = self.encoder.limit {
                    let est_from = changelog
                        .head_sync_hint(&pending.scope)
                        .unwrap_or_else(|| "0000000000000000:0".to_owned());
                    let est_rev = Revision::parse(&est_from)
                        .map(|r| Revision::format(&r.epoch, r.seq.saturating_add(1)))
                        .unwrap_or_else(|| est_from.clone());
                    let est_event = ChangeEvent {
                        scope: Some(pending.scope.clone()),
                        from: Some(est_from),
                        rev: Some(est_rev),
                        tags: pending.deps.writes.clone(),
                        evict: pending.deps.evicts.clone(),
                    };
                    if let Ok(est_json) = serde_json::to_string(&est_event) {
                        let projected = frame
                            .json
                            .len()
                            .saturating_add(r#","change":"#.len())
                            .saturating_add(est_json.len());
                        if projected > max {
                            let mut err_frame = Frame::internal(format!(
                                "failed to serialize procedure output: serialized payload exceeded limit of {max} bytes"
                            ));
                            err_frame.limit_exceeded = true;
                            return err_frame;
                        }
                    }
                }
                let record =
                    changelog.record(&pending.scope, pending.deps.writes, pending.deps.evicts);
                match race_deadline(record, deadline.as_mut()).await {
                    Some(Ok(Some(event))) => frame.attach_change(event, self.encoder.limit),
                    Some(Ok(None)) => {}
                    Some(Err(err)) => {
                        return Frame::internal(format!(
                            "freshness changelog record failed: {err}"
                        ));
                    }
                    None => return Frame::timeout(),
                }
            }
        }
        frame
    }

    fn close(&mut self) {
        if let Some(stream) = self.stream.take() {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(stream))) {
                if let Some(report) = self.report_drop_panic {
                    let _ =
                        catch_unwind(AssertUnwindSafe(|| report(format_panic(payload.as_ref()))));
                }
            }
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
    #[serde(skip_serializing_if = "<[Invalidation]>::is_empty")]
    invalidations: &'a [Invalidation],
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
