//! [Tauri](https://tauri.app) integration for [rspc](https://rspc.dev).
//!
//! Protocol v3 requires a matching `@rspc/tauri` client. The plugin checks
//! operation kind and version before starting the resolver.
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

mod flow;

use flow::{Credits, DEFAULT_WINDOW};
use rspc_procedure::{
    CallObserver, CallOutcome, ConcurrencyLimiter, ContextErrorReason, DynInput,
    MAX_CONTEXT_ENTRIES, Procedure, ProcedureKind, Procedures, SingleFlightSummary,
    telemetry::{CallObservers, CallRecorder, single_flight_span},
};
use rspc_protocol::{
    Call, DEFAULT_RESPONSE_LIMIT, Frame, Outcome,
    refresh::{
        DEFAULT_MAX_CONCURRENT_READS, DEFAULT_REFRESH_TIMEOUT, Epilogue, Offers, OffersError, Read,
        ReadReply, RefreshBudget, RefreshLimits, is_versioned,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tauri::{
    Manager, Window,
    async_runtime::{JoinHandle, spawn},
    generate_handler,
    ipc::Channel,
    plugin::{Builder, TauriPlugin},
};
use tracing::Instrument;
#[cfg(test)]
use {rspc_protocol::refresh::MAX_REFRESH_BYTES, std::time::Duration};

type CallId = (String, u32);

struct Subscription {
    handle: Option<JoinHandle<()>>,
    /// Frames the webview is still prepared to take. Only subscriptions have one.
    flow: Option<Arc<Credits>>,
    // Identifies this task's own entry, so a task whose id was reused by a
    // newer call cannot remove the newer subscription when it finishes.
    token: Arc<()>,
}

struct RpcHandler<TCtxFn, TCtx> {
    subscriptions: Mutex<HashMap<CallId, Subscription>>,
    supervised_limit: Arc<ConcurrencyLimiter>,
    refresh_limit: Arc<ConcurrencyLimiter>,
    ctx_fn: TCtxFn,
    procedures: Procedures<TCtx>,
    observers: CallObservers,
    next_trace_id: AtomicU64,
}

impl<F, C> RpcHandler<F, C> {
    fn new(procedures: Procedures<C>, ctx_fn: F, max_mutations: usize) -> Self {
        Self {
            subscriptions: Mutex::default(),
            supervised_limit: Arc::new(ConcurrencyLimiter::new(max_mutations)),
            refresh_limit: Arc::new(ConcurrencyLimiter::new(DEFAULT_MAX_CONCURRENT_READS)),
            ctx_fn,
            procedures,
            observers: CallObservers::default(),
            next_trace_id: AtomicU64::new(1),
        }
    }

    fn trace_id(&self) -> Option<u64> {
        (!self.observers.is_empty()).then(|| self.next_trace_id.fetch_add(1, Ordering::Relaxed))
    }

    fn subscriptions(&self) -> MutexGuard<'_, HashMap<CallId, Subscription>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl<F, C: Send + 'static> RpcHandler<F, C> {
    /// Run the reads a committed mutation owes its caller through the shared epilogue. The root
    /// context of each read is built anew, so nothing the mutation's middleware changed leaks in.
    async fn refresh<R: tauri::Runtime>(
        &self,
        window: &Window<R>,
        mutation: &Procedure<C>,
        context: &[(String, String)],
        offers: &Offers,
        frame: &mut Frame,
        parent_trace_id: Option<u64>,
    ) -> SingleFlightSummary
    where
        F: Fn(Window<R>) -> C,
    {
        let (limits, timeout) = offers.clamp(RefreshLimits::default(), DEFAULT_REFRESH_TIMEOUT);
        let exhausted = Arc::new(AtomicBool::new(false));
        let read = |read: Read<'_, C>| {
            let mut recorder =
                self.observers
                    .start(read.key, ProcedureKind::Query, self.trace_id());
            let span = recorder.span.clone();
            recorder.inline_read(parent_trace_id, &exhausted);
            let optional_limit = read.uses_refresh_limit(Some(DEFAULT_RESPONSE_LIMIT));
            let call: Result<_, Box<Frame>> = span.in_scope(|| {
                let pairs = context
                    .iter()
                    .filter(|(key, _)| read.procedure.context().iter().any(|e| e.spec.key == key))
                    .map(|(key, value)| (key.as_str(), value.as_str()));
                let prepared = read
                    .procedure
                    .prepare(pairs, None)
                    .map_err(|err| Frame::from_prepare_error(err, |_, _| 400))?;
                let ctx = catch_unwind(AssertUnwindSafe(|| (self.ctx_fn)(window.clone())))
                    .map_err(|_| Frame::internal("context construction panicked"))?;
                Ok(read.into_call(prepared, ctx, Some(DEFAULT_RESPONSE_LIMIT)))
            });
            async move {
                let frame = match call {
                    Ok((call, timeout)) => call.unary(timeout.map(tokio::time::sleep)).await,
                    Err(frame) => *frame,
                };
                if optional_limit && frame.limit_exceeded {
                    recorder.finish(None, CallOutcome::RefreshSkipped);
                } else {
                    observe(&mut recorder, &frame);
                }
                ReadReply::from(frame)
            }
            .instrument(span)
        };
        let limit = mutation
            .policy()
            .response_limit
            .unwrap_or(Some(DEFAULT_RESPONSE_LIMIT));
        let span = single_flight_span(offers.candidates.len());
        let reads = Epilogue {
            procedures: &self.procedures,
            context: mutation.context(),
            versioned: is_versioned(mutation),
            change: frame.change.as_ref(),
            candidates: &offers.candidates,
            skip: frame.skip_single_flight,
            limits,
        }
        .run(
            RefreshBudget::new(frame.json.len(), limit, limits.response_limit),
            || self.refresh_limit.try_acquire(),
            read,
            async {
                tokio::time::sleep(timeout).await;
                "deadline"
            },
            |index, reason, detail| {
                if index.is_none() && matches!(reason, "deadline" | "response-limit") {
                    exhausted.store(true, Ordering::Relaxed);
                }
                if reason == "read-panicked" {
                    tracing::warn!(
                        target: "rspc::single_flight",
                        index,
                        reason,
                        "single-flight read panicked"
                    );
                } else {
                    tracing::debug!(
                        target: "rspc::single_flight",
                        index,
                        reason,
                        detail,
                        "single-flight read"
                    );
                }
            },
        )
        .instrument(span.clone())
        .await;
        let summary = reads.summary(offers.candidates.len());
        summary.record(&span);
        frame.attach_refreshed(reads);
        summary
    }
}

fn observe(recorder: &mut CallRecorder, frame: &Frame) {
    recorder.finish(None, frame.outcome.into());
    if let Some(event) = recorder.event() {
        if frame.outcome == Outcome::Ok {
            event.items_emitted = 1;
        }
        event.unchanged = frame.unchanged;
        event.internal_error.clone_from(&frame.log_error);
    }
}

trait HandleRpc<R: tauri::Runtime>: Send + Sync {
    fn disconnect(&self, label: &str);
    fn handle_rpc(
        self: Arc<Self>,
        window: Window<R>,
        channel: Channel<WireFrame>,
        req: Request,
    ) -> CommandResult;
}

impl<R, F, C> HandleRpc<R> for RpcHandler<F, C>
where
    R: tauri::Runtime,
    F: Fn(Window<R>) -> C + Send + Sync + 'static,
    C: Send + 'static,
{
    fn disconnect(&self, label: &str) {
        // Channel ids are local to the webview. A closed window may never
        // send an abort, and an idle subscription may never try to send.
        self.subscriptions().retain(|(owner, _), entry| {
            if owner != label {
                return true;
            }
            if let Some(task) = &entry.handle {
                task.abort()
            }
            false
        });
    }

    fn handle_rpc(
        self: Arc<Self>,
        window: Window<R>,
        channel: Channel<WireFrame>,
        req: Request,
    ) -> CommandResult {
        match req {
            Request::Start {
                path,
                input,
                kind: requested,
                last_event_id,
                context,
                window: flow_size,
                refresh,
                max_reads,
                timeout_ms,
            } => {
                let id = (window.label().to_owned(), channel.id());
                let Some(procedure) = self.procedures.get(path.as_str()) else {
                    return CommandResult::reject("NotFound", "procedure not found");
                };
                let kind = procedure.kind();
                let trace_id = self.trace_id();
                let mut recorder = self.observers.start(&path, kind, trace_id);
                recorder.span.record("otel.kind", "server");
                let _entered = recorder.span.clone().entered();
                let mut reject = |frame: Frame| {
                    observe(&mut recorder, &frame);
                    CommandResult::failed(frame)
                };
                if requested != kind.as_str() {
                    return reject(Frame::bad_input("wrong procedure kind"));
                }
                let single_flight = procedure.policy().single_flight == Some(true);
                let offers = match Offers::parse_parts(
                    refresh.as_deref(),
                    max_reads.as_deref(),
                    timeout_ms.as_deref(),
                    kind == ProcedureKind::Mutation,
                    single_flight,
                ) {
                    Ok(offers) => offers
                        .map(|(offers, _)| offers)
                        .filter(|o| single_flight && o.max_reads > 0 && o.timeout_ms != Some(0)),
                    Err(OffersError::TooLarge) => {
                        return reject(Frame::bad_input("refresh offers are too large"));
                    }
                    Err(OffersError::Invalid(message)) => {
                        return reject(Frame::bad_input(message));
                    }
                };
                let last_event_id = match last_event_id.as_ref() {
                    None => None,
                    Some(serde_json::Value::String(_)) if !procedure.is_resumable() => {
                        return reject(Frame::bad_input(
                            "Last-Event-ID is only supported on resumable subscriptions",
                        ));
                    }
                    Some(serde_json::Value::String(id))
                        if rspc_procedure::is_valid_event_id(id) =>
                    {
                        Some(id.as_str())
                    }
                    Some(_) => {
                        return reject(Frame::bad_input("invalid Last-Event-ID"));
                    }
                };
                let mut pairs: Vec<(&str, &str)> = Vec::new();
                if let Some(ctx_val) = context.as_ref() {
                    let Some(map) = ctx_val.as_object() else {
                        return reject(Frame::bad_context(
                            400,
                            None,
                            ContextErrorReason::Invalid,
                            "context must be a JSON object",
                        ));
                    };
                    if map.len() > MAX_CONTEXT_ENTRIES {
                        return reject(Frame::bad_context(
                            400,
                            None,
                            ContextErrorReason::TooLarge,
                            "too many context entries",
                        ));
                    }
                    pairs.reserve(map.len());
                    for (k, v) in map {
                        match v.as_str() {
                            Some(s) => pairs.push((k.as_str(), s)),
                            None => {
                                let known = procedure
                                    .context()
                                    .iter()
                                    .find(|e| e.spec.key == k.as_str())
                                    .map(|e| e.spec.key);
                                return reject(match known {
                                    Some(key) => Frame::bad_context(
                                        400,
                                        Some(key),
                                        ContextErrorReason::Invalid,
                                        &format!("invalid context '{key}': expected string"),
                                    ),
                                    None => Frame::bad_context(
                                        400,
                                        None,
                                        ContextErrorReason::Unknown,
                                        "unknown context key",
                                    ),
                                });
                            }
                        }
                    }
                }
                // Inline reads authorize against the same raw values.
                let raw_context: Vec<(String, String)> = offers
                    .iter()
                    .flat_map(|_| &pairs)
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect();
                let prepared = match procedure.prepare(pairs, last_event_id) {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        return reject(Frame::from_prepare_error(err, |_, _| 400));
                    }
                };

                let policy = procedure.policy();
                let supervised =
                    kind == ProcedureKind::Mutation && policy.supervise_mutations == Some(true);
                let Ok(permit) = rspc_protocol::admit(
                    kind,
                    policy,
                    supervised.then_some(&self.supervised_limit),
                ) else {
                    return reject(Frame::unavailable());
                };
                let limit = policy
                    .response_limit
                    .unwrap_or(Some(rspc_protocol::DEFAULT_RESPONSE_LIMIT));
                let timeout = policy.timeout.flatten();
                let Ok(ctx) = catch_unwind(AssertUnwindSafe(|| (self.ctx_fn)(window.clone())))
                else {
                    return reject(Frame::internal("context construction panicked"));
                };
                let json =
                    input.map_or_else(|| "null".to_owned(), |raw| Box::<str>::from(raw).into());
                let mut stream = prepared.exec(ctx, DynInput::new_json(json));
                if let Some(err) = stream.take_immediate_error() {
                    return reject(Frame::error(err, limit));
                }
                let mut call = Call::new(stream, kind, limit).resumable(procedure.is_resumable());

                // Register before the task can send. A replaced task cannot
                // remove its successor or deliver a stale supervised result.
                let mut subscriptions = self.subscriptions();
                let token = Arc::new(());
                let registration = Registration {
                    owner: self.clone(),
                    id: id.clone(),
                    token: token.clone(),
                };
                let flow = (kind == ProcedureKind::Subscription)
                    .then(|| Arc::new(Credits::new(flow_size.unwrap_or(DEFAULT_WINDOW))));
                let task_flow = flow.clone();
                let mutation = offers.is_some().then(|| procedure.clone());
                let handle = spawn(
                    async move {
                        if let Some(flow) = task_flow {
                            while let Some(frame) = call.next_frame().await {
                                if frame.outcome == Outcome::Ok {
                                    // A stream must be polled once to tell an item from completion, so
                                    // at most one `ok` item waits here for credit while terminal frames
                                    // always pass.
                                    flow.acquire().await;
                                    if !registration.send(&channel, frame) {
                                        break;
                                    }
                                    if let Some(event) = recorder.event() {
                                        event.items_emitted = event.items_emitted.saturating_add(1);
                                    }
                                } else {
                                    observe(&mut recorder, &frame);
                                    registration.finish(&channel, frame);
                                    return;
                                }
                            }
                        } else {
                            let mut frame = call.unary(timeout.map(tokio::time::sleep)).await;
                            // The write is over. Optional reads must not hold up the next one.
                            drop(permit);
                            if let (Some(offers), Some(mutation)) = (offers, mutation)
                                && frame.outcome == Outcome::Ok
                            {
                                let summary = registration
                                    .owner
                                    .refresh(
                                        &window,
                                        &mutation,
                                        &raw_context,
                                        &offers,
                                        &mut frame,
                                        trace_id,
                                    )
                                    .await;
                                if let Some(event) = recorder.event() {
                                    event.single_flight = Some(summary);
                                }
                            }
                            observe(&mut recorder, &frame);
                            registration.finish(&channel, frame);
                            return;
                        }
                        // Release the registration before closing the channel.
                        drop(registration);
                    }
                    .in_current_span(),
                );
                let old = subscriptions.insert(
                    id,
                    Subscription {
                        handle: (!supervised).then_some(handle),
                        flow,
                        token,
                    },
                );
                drop(subscriptions);
                if let Some(handle) = old.and_then(|s| s.handle) {
                    handle.abort()
                }
                CommandResult::Started
            }
            Request::Ack {
                channel: id,
                frames,
            } => {
                // The stream may have ended while the acknowledgement was on its way.
                let id = (window.label().to_owned(), id);
                if let Some(flow) = self.subscriptions().get(&id).and_then(|s| s.flow.clone()) {
                    flow.grant(frames);
                }
                CommandResult::Acked
            }
            Request::Abort(id) => {
                let old = self
                    .subscriptions()
                    .remove(&(window.label().to_owned(), id));
                if let Some(handle) = old.and_then(|s| s.handle) {
                    handle.abort();
                }
                CommandResult::Aborted
            }
        }
    }
}

struct Registration<F, C> {
    owner: Arc<RpcHandler<F, C>>,
    id: CallId,
    token: Arc<()>,
}

impl<F, C> Registration<F, C> {
    fn active(&self, entries: &HashMap<CallId, Subscription>) -> bool {
        entries
            .get(&self.id)
            .is_some_and(|s| Arc::ptr_eq(&s.token, &self.token))
    }

    fn send(&self, channel: &Channel<WireFrame>, frame: Frame) -> bool {
        let active = self.active(&self.owner.subscriptions());
        active && channel.send(frame.into()).is_ok()
    }

    /// Remove this entry before sending the terminal frame so callers observing the
    /// terminal frame do not race with cleanup.
    fn finish(self, channel: &Channel<WireFrame>, frame: Frame) -> bool {
        let active = {
            let mut entries = self.owner.subscriptions();
            if self.active(&entries) {
                entries.remove(&self.id);
                true
            } else {
                false
            }
        };
        active && channel.send(frame.into()).is_ok()
    }
}
impl<F, C> Drop for Registration<F, C> {
    fn drop(&mut self) {
        let mut entries = self.owner.subscriptions();
        if self.active(&entries) {
            entries.remove(&self.id);
        }
    }
}

// Tauri commands can only be generic over the runtime.
struct State<R>(Arc<dyn HandleRpc<R>>);

#[tauri::command]
fn handle_rpc<R: tauri::Runtime>(
    state: tauri::State<'_, State<R>>,
    window: Window<R>,
    channel: Channel<WireFrame>,
    req: Request,
) -> CommandResult {
    state.0.clone().handle_rpc(window, channel, req)
}

/// Mount the IPC transport with default options.
pub fn init<R, TCtxFn, TCtx>(
    procedures: impl Into<Procedures<TCtx>>,
    ctx_fn: TCtxFn,
) -> TauriPlugin<R>
where
    R: tauri::Runtime,
    TCtxFn: Fn(Window<R>) -> TCtx + Send + Sync + 'static,
    TCtx: Send + Sync + 'static,
{
    Options::default().init(procedures, ctx_fn)
}

/// IPC instrumentation options.
#[derive(Clone, Default)]
pub struct Options {
    observers: CallObservers,
}

impl Options {
    /// Add an observer for matched calls, including rejections and cancellations.
    pub fn observer(mut self, observer: Arc<dyn CallObserver>) -> Self {
        self.observers.push(observer);
        self
    }

    /// Build the plugin with these options.
    pub fn init<R, TCtxFn, TCtx>(
        self,
        procedures: impl Into<Procedures<TCtx>>,
        ctx_fn: TCtxFn,
    ) -> TauriPlugin<R>
    where
        R: tauri::Runtime,
        TCtxFn: Fn(Window<R>) -> TCtx + Send + Sync + 'static,
        TCtx: Send + Sync + 'static,
    {
        let procedures = procedures.into();

        Builder::new("rspc")
            .invoke_handler(generate_handler![handle_rpc])
            .on_event(|app, event| {
                if let tauri::RunEvent::WindowEvent {
                    label,
                    event: tauri::WindowEvent::Destroyed,
                    ..
                } = event
                    && let Some(state) = app.try_state::<State<R>>()
                {
                    state.0.disconnect(label);
                }
            })
            .setup(move |app_handle, _| {
                let mut handler = RpcHandler::new(
                    procedures,
                    ctx_fn,
                    rspc_protocol::DEFAULT_MAX_CONCURRENT_MUTATIONS,
                );
                handler.observers = self.observers;
                if !app_handle.manage(State(Arc::new(handler))) {
                    return Err("rspc plugin already mounted".into());
                }

                Ok(())
            })
            .build()
    }
}

/// Keeps an explicit `null` distinguishable from an absent field.
fn deserialize_present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
enum Request {
    /// A request to execute a procedure.
    #[serde(rename = "requestV3")]
    Start {
        path: String,
        kind: String,
        input: Option<Box<RawValue>>,
        #[serde(
            default,
            rename = "lastEventId",
            deserialize_with = "deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        last_event_id: Option<serde_json::Value>,
        #[serde(
            default,
            deserialize_with = "deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        context: Option<serde_json::Value>,
        /// Frames of a subscription the client takes before it acknowledges any (IPC-04).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<usize>,
        /// Refresh offers of a mutation, in the same shape as over HTTP (SFM-01).
        #[serde(
            default,
            deserialize_with = "deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        refresh: Option<Box<RawValue>>,
        #[serde(
            default,
            rename = "maxReads",
            deserialize_with = "deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        max_reads: Option<Box<RawValue>>,
        #[serde(
            default,
            rename = "timeoutMs",
            deserialize_with = "deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        timeout_ms: Option<Box<RawValue>>,
    },
    /// The client consumed `frames` more frames of a subscription (IPC-04).
    Ack { channel: u32, frames: usize },
    /// Abort a running task
    /// You must provide the ID of the Tauri channel provided when the task was started.
    Abort(u32),
}

/// Sending a RawValue preserves numeric precision and never invokes user serializers.
#[derive(Serialize)]
struct WireFrame {
    #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
    event_id: Option<String>,
    envelope: Box<RawValue>,
}
impl From<Frame> for WireFrame {
    fn from(frame: Frame) -> Self {
        // Match Axum's local diagnostics. Only the envelope goes to the webview.
        if let Some(message) = &frame.log_error {
            tracing::error!(target: "rspc::tauri", "{message}");
        }
        Self {
            event_id: frame.event_id,
            envelope: RawValue::from_string(frame.json).unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum CommandResult {
    Started,
    Failed { frame: WireFrame },
    Acked,
    Aborted,
}
impl CommandResult {
    fn failed(frame: Frame) -> Self {
        Self::Failed {
            frame: frame.into(),
        }
    }
    fn reject(code: &str, message: &str) -> Self {
        let envelope = serde_json::value::to_raw_value(
            &serde_json::json!({"type":"failure","code":code,"message":message}),
        )
        .unwrap_or_default();
        Self::Failed {
            frame: WireFrame {
                event_id: None,
                envelope,
            },
        }
    }
}

#[cfg(test)]
mod tests;
