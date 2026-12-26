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
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use rspc_procedure::{
    ConcurrencyLimiter, ContextErrorReason, DynInput, MAX_CONTEXT_ENTRIES, ProcedureKind,
    Procedures,
};
use rspc_protocol::{Call, Frame};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tauri::{
    Manager, Window,
    async_runtime::{JoinHandle, spawn},
    generate_handler,
    ipc::Channel,
    plugin::{Builder, TauriPlugin},
};

type CallId = (String, u32);

struct Subscription {
    handle: Option<JoinHandle<()>>,
    // Identifies this task's own entry, so a task whose id was reused by a
    // newer call cannot remove the newer subscription when it finishes.
    token: Arc<()>,
}

struct RpcHandler<TCtxFn, TCtx> {
    subscriptions: Mutex<HashMap<CallId, Subscription>>,
    supervised_limit: Arc<ConcurrencyLimiter>,
    ctx_fn: TCtxFn,
    procedures: Procedures<TCtx>,
}

impl<F, C> RpcHandler<F, C> {
    fn new(procedures: Procedures<C>, ctx_fn: F, max_mutations: usize) -> Self {
        Self {
            subscriptions: Mutex::default(),
            supervised_limit: Arc::new(ConcurrencyLimiter::new(max_mutations)),
            ctx_fn,
            procedures,
        }
    }

    fn subscriptions(&self) -> MutexGuard<'_, HashMap<CallId, Subscription>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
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
            } => {
                let id = (window.label().to_owned(), channel.id());
                let Some(procedure) = self.procedures.get(path.as_str()) else {
                    return CommandResult::reject("NotFound", "procedure not found");
                };
                let kind = procedure.kind();
                let expected = match kind {
                    ProcedureKind::Query => "query",
                    ProcedureKind::Mutation => "mutation",
                    ProcedureKind::Subscription => "subscription",
                };
                if requested != expected {
                    return CommandResult::failed(Frame::bad_input("wrong procedure kind"));
                }
                let last_event_id = match last_event_id.as_ref() {
                    None => None,
                    Some(serde_json::Value::String(_)) if !procedure.is_resumable() => {
                        return CommandResult::failed(Frame::bad_input(
                            "Last-Event-ID is only supported on resumable subscriptions",
                        ));
                    }
                    Some(serde_json::Value::String(id))
                        if rspc_procedure::is_valid_event_id(id) =>
                    {
                        Some(id.as_str())
                    }
                    Some(_) => {
                        return CommandResult::failed(Frame::bad_input("invalid Last-Event-ID"));
                    }
                };
                let mut pairs: Vec<(&str, &str)> = Vec::new();
                if let Some(ctx_val) = context.as_ref() {
                    let Some(map) = ctx_val.as_object() else {
                        return CommandResult::failed(Frame::bad_context(
                            400,
                            None,
                            ContextErrorReason::Invalid,
                            "context must be a JSON object",
                        ));
                    };
                    if map.len() > MAX_CONTEXT_ENTRIES {
                        return CommandResult::failed(Frame::bad_context(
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
                                return CommandResult::failed(match known {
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
                let prepared = match procedure.prepare(pairs, last_event_id) {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        return CommandResult::failed(Frame::from_prepare_error(err, |_, _| 400));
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
                    return CommandResult::failed(Frame::unavailable());
                };
                let limit = policy
                    .response_limit
                    .unwrap_or(Some(rspc_protocol::DEFAULT_RESPONSE_LIMIT));
                let timeout = policy.timeout.flatten();
                let Ok(ctx) = catch_unwind(AssertUnwindSafe(|| (self.ctx_fn)(window))) else {
                    return CommandResult::failed(Frame::internal("context construction panicked"));
                };
                let json =
                    input.map_or_else(|| "null".to_owned(), |raw| Box::<str>::from(raw).into());
                let mut stream = prepared.exec(ctx, DynInput::new_json(json));
                if let Some(err) = stream.take_immediate_error() {
                    return CommandResult::failed(Frame::error(err, limit));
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
                let handle = spawn(async move {
                    let _permit = permit;
                    if kind == ProcedureKind::Subscription {
                        while let Some(frame) = call.next_frame().await {
                            if !registration.send(&channel, frame) {
                                break;
                            }
                        }
                    } else {
                        let frame = call.unary(timeout.map(tokio::time::sleep)).await;
                        registration.send(&channel, frame);
                    }
                    // Release the registration before closing the channel.
                    drop(registration);
                });
                let old = subscriptions.insert(
                    id,
                    Subscription {
                        handle: (!supervised).then_some(handle),
                        token,
                    },
                );
                drop(subscriptions);
                if let Some(handle) = old.and_then(|s| s.handle) {
                    handle.abort()
                }
                CommandResult::Started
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

pub fn init<R, TCtxFn, TCtx>(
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
            let handler = RpcHandler::new(
                procedures,
                ctx_fn,
                rspc_protocol::DEFAULT_MAX_CONCURRENT_MUTATIONS,
            );
            if !app_handle.manage(State(Arc::new(handler))) {
                return Err("rspc plugin already mounted".into());
            }

            Ok(())
        })
        .build()
}

/// Keeps an explicit `null` distinguishable from an absent field.
fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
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
            deserialize_with = "deserialize_present_value",
            skip_serializing_if = "Option::is_none"
        )]
        last_event_id: Option<serde_json::Value>,
        #[serde(
            default,
            deserialize_with = "deserialize_present_value",
            skip_serializing_if = "Option::is_none"
        )]
        context: Option<serde_json::Value>,
    },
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
