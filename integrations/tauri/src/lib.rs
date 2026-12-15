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
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use rspc_procedure::{ConcurrencyLimiter, ProcedureKind, Procedures};
use rspc_protocol::{Call, Frame, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tauri::{
    async_runtime::{spawn, JoinHandle},
    generate_handler,
    plugin::{Builder, TauriPlugin},
    Manager,
};

type CallId = (String, u32);

struct Subscription {
    handle: Option<JoinHandle<()>>,
    // Identifies this task's own entry, so a task whose id was reused by a
    // newer call cannot remove the newer subscription when it finishes.
    token: Arc<()>,
}

struct RpcHandler<R, TCtxFn, TCtx> {
    subscriptions: Mutex<HashMap<CallId, Subscription>>,
    supervised_limit: Arc<ConcurrencyLimiter>,
    ctx_fn: TCtxFn,
    procedures: Procedures<TCtx>,
    phantom: std::marker::PhantomData<fn() -> R>,
}

impl<R, TCtxFn, TCtx> RpcHandler<R, TCtxFn, TCtx>
where
    R: tauri::Runtime,
    TCtxFn: Fn(tauri::Window<R>) -> TCtx + Send + Sync + 'static,
    TCtx: Send + 'static,
{
    fn subscriptions(&self) -> MutexGuard<'_, HashMap<CallId, Subscription>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn handle_rpc_impl(
        self: Arc<Self>,
        window: tauri::Window<R>,
        channel: tauri::ipc::Channel<WireFrame>,
        req: Request,
    ) -> CommandResult {
        match req {
            Request::Start {
                path,
                input,
                kind: requested,
            } => {
                let id = (window.label().to_owned(), channel.id());
                let Some(procedure) = self.procedures.get(path.as_str()) else {
                    return CommandResult::reject(404, "NotFound", "procedure not found");
                };
                let kind = procedure.kind();
                if requested
                    != match kind {
                        ProcedureKind::Query => "query",
                        ProcedureKind::Mutation => "mutation",
                        ProcedureKind::Subscription => "subscription",
                    }
                {
                    return CommandResult::failed(Frame::bad_input("wrong procedure kind"));
                }
                if !procedure.context_headers().is_empty() {
                    return CommandResult::reject(
                        400,
                        "ContextHeader",
                        "HTTP ContextHeader is not supported on the Tauri transport",
                    );
                }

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
                let mut stream = match input {
                    Some(i) => procedure.exec_with_deserializer(ctx, i.as_ref()),
                    None => procedure.exec_with_deserializer(ctx, serde_json::Value::Null),
                };
                if let Some(err) = stream.take_immediate_error() {
                    return CommandResult::failed(Frame::error(err, limit));
                }
                let mut call = Call::new(stream, kind, limit);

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
                            if !registration.active()
                                || channel.send(WireFrame::from(frame)).is_err()
                            {
                                break;
                            }
                        }
                    } else {
                        let frame = call.unary(timeout.map(tokio::time::sleep)).await;
                        if registration.active() {
                            let _ = channel.send(WireFrame::from(frame));
                        }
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

struct Registration<R, C, F> {
    owner: Arc<RpcHandler<R, F, C>>,
    id: CallId,
    token: Arc<()>,
}

impl<R, C, F> Registration<R, C, F> {
    fn active(&self) -> bool {
        self.owner
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.id)
            .is_some_and(|s| Arc::ptr_eq(&s.token, &self.token))
    }
}
impl<R, C, F> Drop for Registration<R, C, F> {
    fn drop(&mut self) {
        let mut entries = self
            .owner
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if entries
            .get(&self.id)
            .is_some_and(|s| Arc::ptr_eq(&s.token, &self.token))
        {
            entries.remove(&self.id);
        }
    }
}

trait HandleRpc<R: tauri::Runtime>: Send + Sync {
    fn disconnect(&self, label: &str);
    fn handle_rpc(
        self: Arc<Self>,
        window: tauri::Window<R>,
        channel: tauri::ipc::Channel<WireFrame>,
        req: Request,
    ) -> CommandResult;
}

impl<R, TCtxFn, TCtx> HandleRpc<R> for RpcHandler<R, TCtxFn, TCtx>
where
    R: tauri::Runtime,
    TCtxFn: Fn(tauri::Window<R>) -> TCtx + Send + Sync + 'static,
    TCtx: Send + 'static,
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
        window: tauri::Window<R>,
        channel: tauri::ipc::Channel<WireFrame>,
        req: Request,
    ) -> CommandResult {
        Self::handle_rpc_impl(self, window, channel, req)
    }
}

// Tauri commands can't be generic except for their runtime,
// so we need to store + access the handler behind a trait.
// This way handle_rpc_impl has full access to the generics it was instantiated with,
// while State can be stored a) as a singleton (enforced by the type system!) and b) as type erased Tauri state
struct State<R>(Arc<dyn HandleRpc<R>>);

#[tauri::command]
fn handle_rpc<R: tauri::Runtime>(
    state: tauri::State<'_, State<R>>,
    window: tauri::Window<R>,
    channel: tauri::ipc::Channel<WireFrame>,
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
    TCtxFn: Fn(tauri::Window<R>) -> TCtx + Send + Sync + 'static,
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
            {
                if let Some(state) = app.try_state::<State<R>>() {
                    state.0.disconnect(label);
                }
            }
        })
        .setup(move |app_handle, _| {
            let handler = RpcHandler {
                subscriptions: Default::default(),
                supervised_limit: Arc::new(ConcurrencyLimiter::new(
                    rspc_protocol::DEFAULT_MAX_CONCURRENT_MUTATIONS,
                )),
                ctx_fn,
                procedures,
                phantom: Default::default(),
            };
            if !app_handle.manage(State(Arc::new(handler))) {
                return Err("rspc plugin already mounted".into());
            }

            Ok(())
        })
        .build()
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
    },
    /// Abort a running task
    /// You must provide the ID of the Tauri channel provided when the task was started.
    Abort(u32),
}

/// Keep the dispatch status outside the canonical envelope. Sending a
/// RawValue preserves numeric precision and never invokes user serializers.
#[derive(Serialize)]
struct WireFrame {
    status: u16,
    envelope: Box<RawValue>,
}
impl From<Frame> for WireFrame {
    fn from(frame: Frame) -> Self {
        let status = match frame.outcome {
            Outcome::Ok | Outcome::Done => 200,
            Outcome::Domain => 422,
            Outcome::Middleware(status) => status,
            Outcome::BadInput => 400,
            Outcome::Internal => 500,
            Outcome::Timeout => 504,
            Outcome::Unavailable => 503,
        };
        Self {
            status,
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
    fn reject(status: u16, code: &str, message: &str) -> Self {
        let envelope = serde_json::value::to_raw_value(
            &serde_json::json!({"type":"failure","code":code,"message":message}),
        )
        .unwrap_or_default();
        Self::Failed {
            frame: WireFrame { status, envelope },
        }
    }
}

#[cfg(test)]
mod tests;
