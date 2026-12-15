//! rspc protocol v3. Drivers supply input, time, cancellation and I/O.
//! An encoder consumes one procedure at a time. Only the envelope crosses
//! the wire. Drivers keep private diagnostics and a local copy of confirmed hints.
#![forbid(unsafe_code)]

use rspc_procedure::{
    ConcurrencyLimit, ConcurrencyLimiter, ConcurrencyPermit, DynOutput, Invalidation,
    Invalidations, ProcedureError, ProcedureKind, ProcedurePolicy, ProcedureStream,
};
use serde::Serialize;
use std::{
    future::{poll_fn, Future},
    io::Write,
    panic::{catch_unwind, AssertUnwindSafe},
    pin::pin,
    sync::Arc,
    task::Poll,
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
    /// Private diagnostic. Never include this in a response.
    pub log_error: Option<String>,
}

impl Frame {
    fn new(outcome: Outcome, json: impl Into<String>) -> Self {
        Self {
            outcome,
            json: json.into(),
            invalidations: Vec::new(),
            log_error: None,
        }
    }

    pub fn internal(reason: impl Into<String>) -> Self {
        Self {
            log_error: Some(reason.into()),
            ..Self::new(Outcome::Internal, INTERNAL_FAILURE_JSON)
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
            ProcedureError::Resolver(err) => (err, "error", "domain", Outcome::Domain),
            ProcedureError::Middleware(err) => {
                let status = match err.status() {
                    s @ 400..=499 => s,
                    s @ 500.. => {
                        return Self::internal(format!(
                            "middleware returned internal error status {s}"
                        ))
                    }
                    _ => 422,
                };
                (
                    err,
                    "middleware_error",
                    "middleware",
                    Outcome::Middleware(status),
                )
            }
            other => return Self::internal(format_procedure_error(&other)),
        };
        let envelope = ErrorEnvelope {
            kind,
            error: error.value(),
        };
        match serialize_string_checked(&envelope, limit) {
            Ok(json) => Self::new(outcome, json),
            Err(reason) => Self::internal(format!("failed to serialize {label} error: {reason}")),
        }
    }

    fn success(out: DynOutput<'_>, invalidations: Vec<Invalidation>, limit: Option<usize>) -> Self {
        let Some(data) = out.as_serialize() else {
            return Self::internal("procedure yielded non-serializable output");
        };
        let envelope = OkEnvelope {
            kind: "ok",
            data,
            invalidations: &invalidations,
        };
        match serialize_string_checked(&envelope, limit) {
            Ok(json) => Self {
                invalidations,
                ..Self::new(Outcome::Ok, json)
            },
            Err(reason) => {
                Self::internal(format!("failed to serialize procedure output: {reason}"))
            }
        }
    }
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
    Unary(Option<Invalidations>),
    Confirm(Frame),
    Streaming,
    Finished,
}

impl Encoder {
    pub fn unary(limit: Option<usize>, hints: Option<Invalidations>) -> Self {
        Self {
            state: State::Unary(hints),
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
            (State::Confirm(frame), None) => frame,
            (State::Confirm(_), Some(_)) => {
                Frame::internal("query or mutation yielded more than one item")
            }
            (State::Unary(_), None) => Frame::internal("query or mutation yielded zero items"),
            (State::Streaming, None) => Frame::new(Outcome::Done, r#"{"type":"done"}"#),
            (State::Streaming, Some(Err(e @ ProcedureError::Deserialize(_)))) => {
                Frame::internal(format_procedure_error(&e))
            }
            (_, Some(Err(err))) => Frame::error(err, self.limit),
            (State::Unary(hints), Some(Ok(out))) => {
                let frame =
                    Frame::success(out, hints.map(|h| h.take()).unwrap_or_default(), self.limit);
                if frame.outcome == Outcome::Ok {
                    self.state = State::Confirm(frame);
                    return None;
                }
                frame
            }
            (State::Streaming, Some(Ok(out))) => {
                let frame = Frame::success(out, Vec::new(), self.limit);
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
    pub fn new(mut stream: ProcedureStream, kind: ProcedureKind, limit: Option<usize>) -> Self {
        let encoder = match kind {
            ProcedureKind::Subscription => Encoder::subscription(limit),
            ProcedureKind::Mutation => Encoder::unary(limit, stream.take_invalidations()),
            ProcedureKind::Query => Encoder::unary(limit, None),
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
        let stream = self.stream.as_mut()?;
        // Drivers that need a separate start acknowledgement can take this
        // failure before constructing a Call. It precedes stream semantics.
        if let Some(err) = stream.take_immediate_error() {
            let frame = Frame::error(err, self.encoder.limit);
            self.close();
            return Some(frame);
        }
        loop {
            let item = stream.next().await;
            if let Some(frame) = self.encoder.on_next(item) {
                if self.encoder.is_finished() {
                    self.close();
                }
                return Some(frame);
            }
        }
    }

    /// The driver constructs the timer. A single deadline covers both unary polls.
    pub async fn unary(self, deadline: Option<impl Future<Output = ()>>) -> Frame {
        let mut call = self;
        let mut result = pin!(call.next_frame());
        let Some(timer) = deadline else {
            return result
                .await
                .unwrap_or_else(|| Frame::internal("missing unary result"));
        };
        let mut timer = pin!(timer);
        poll_fn(|cx| {
            if let Poll::Ready(frame) = result.as_mut().poll(cx) {
                return Poll::Ready(
                    frame.unwrap_or_else(|| Frame::internal("missing unary result")),
                );
            }
            timer.as_mut().poll(cx).map(|()| Frame::timeout())
        })
        .await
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
    #[serde(skip_serializing_if = "<[rspc_procedure::Invalidation]>::is_empty")]
    invalidations: &'a [rspc_procedure::Invalidation],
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

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit.min(128)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let Some(next_len) = self.buf.len().checked_add(data.len()) else {
            self.exceeded = true;
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
        };
        if next_len > self.limit {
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

fn serialize_vec_checked<T: Serialize>(
    value: &T,
    max_bytes: Option<usize>,
) -> Result<Vec<u8>, String> {
    if let Some(limit) = max_bytes {
        let mut writer = BoundedWriter::new(limit);
        return match catch_unwind(AssertUnwindSafe(|| {
            serde_json::to_writer(&mut writer, value)
        })) {
            Ok(Ok(())) => Ok(writer.buf),
            Ok(Err(_)) if writer.exceeded => Err(format!(
                "serialized payload exceeded limit of {limit} bytes"
            )),
            Ok(Err(err)) => Err(err.to_string()),
            Err(payload) => Err(format!(
                "Serialize impl panicked: {}",
                format_panic(payload.as_ref())
            )),
        };
    }

    match catch_unwind(AssertUnwindSafe(|| serde_json::to_vec(value))) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(err.to_string()),
        Err(payload) => Err(format!(
            "Serialize impl panicked: {}",
            format_panic(payload.as_ref())
        )),
    }
}

fn serialize_string_checked<T: Serialize>(
    value: &T,
    max_bytes: Option<usize>,
) -> Result<String, String> {
    let bytes = serialize_vec_checked(value, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| format!("serialized JSON was not UTF-8: {err}"))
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
