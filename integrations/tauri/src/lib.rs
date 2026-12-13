//! [Tauri](https://tauri.app) integration for [rspc](https://rspc.dev).
//!
//! # Example
//!
//! ```rust
//! use rspc::Router;
//!
//! let router = Router::new();
//! let (procedures, _types) = router.build().unwrap();
//!
//! tauri::Builder::default()
//!     .plugin(tauri_plugin_rspc::init(procedures, |window| todo!()))
//!     .run(tauri::generate_context!())
//!     .expect("error while running tauri application");
//! ```
//!
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/rspc/raw/main/.github/logo.png"
)]

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use rspc_procedure::{ProcedureError, Procedures};
use serde::{de::Error, Deserialize, Serialize};
use serde_json::value::RawValue;
use tauri::{
    async_runtime::{spawn, JoinHandle},
    generate_handler,
    ipc::{Channel, InvokeResponseBody, IpcResponse},
    plugin::{Builder, TauriPlugin},
    Manager,
};

struct Subscription {
    handle: JoinHandle<()>,
    // Identifies this task's own entry, so a task whose id was reused by a
    // newer call cannot remove the newer subscription when it finishes.
    token: Arc<()>,
}

struct RpcHandler<R, TCtxFn, TCtx> {
    subscriptions: Mutex<HashMap<u32, Subscription>>,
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
    fn subscriptions(&self) -> MutexGuard<'_, HashMap<u32, Subscription>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn handle_rpc_impl(
        self: Arc<Self>,
        window: tauri::Window<R>,
        channel: tauri::ipc::Channel<IpcResultResponse>,
        req: Request,
    ) -> CommandResult {
        match req {
            Request::Request { path, input } => {
                let id = channel.id();
                let ctx = (self.ctx_fn)(window);

                let Some(procedure) = self.procedures.get(&Cow::Borrowed(&*path)) else {
                    return CommandResult::failed(ProcedureError::NotFound);
                };

                if !procedure.context_headers().is_empty() {
                    return CommandResult::Failed {
                        code: 400,
                        value: serde_json::json!({
                            "~rspc": true,
                            "variant": "ContextHeader",
                            "message": "HTTP ContextHeader is not supported on the Tauri transport",
                        }),
                    };
                }

                let mut stream = match input {
                    Some(i) => procedure.exec_with_deserializer(ctx, i.as_ref()),
                    None => procedure.exec_with_deserializer(ctx, serde_json::Value::Null),
                };

                // Input deserialization and synchronous handler panics are
                // immediate failures. Report them through the command result
                // (before execution starts) rather than on the channel, so the
                // client does not call `onStarted` for a call that never ran.
                if let Some(err) = stream.take_immediate_error() {
                    return CommandResult::failed(err);
                }

                // Register the handle before the task can remove it. The task
                // blocks on this same lock until `insert` has run, so a fast
                // resolver cannot remove the entry after it was spawned but
                // before it was inserted.
                let mut subscriptions = self.subscriptions();
                let this = self.clone();
                let token = Arc::new(());
                let task_token = token.clone();
                let handle = spawn(async move {
                    while let Some(value) = stream.next().await {
                        let sent = match value {
                            Ok(v) => match v.as_serialize() {
                                Some(value) => send(
                                    &channel,
                                    Response::Value {
                                        code: 200,
                                        value: &value,
                                    },
                                ),
                                None => false,
                            },
                            Err(err) => send(
                                &channel,
                                Response::Value {
                                    code: error_code(&err),
                                    value: &err,
                                },
                            ),
                        };

                        // The webview that started the call is gone (reload or
                        // close). Stop the stream and drop the procedure stream
                        // instead of leaking the subscription.
                        if !sent {
                            break;
                        }
                    }

                    let mut subscriptions = this.subscriptions();
                    if subscriptions
                        .get(&id)
                        .is_some_and(|current| Arc::ptr_eq(&current.token, &task_token))
                    {
                        subscriptions.remove(&id);
                    }
                    drop(subscriptions);

                    send::<()>(&channel, Response::Done);
                });

                // If the client uses an existing ID, we assume the previous subscription is no longer required.
                if let Some(old) = subscriptions.insert(id, Subscription { handle, token }) {
                    old.handle.abort();
                }

                CommandResult::Started
            }
            Request::Abort(id) => {
                if let Some(h) = self.subscriptions().remove(&id) {
                    h.handle.abort();
                }
                CommandResult::Aborted
            }
        }
    }
}

trait HandleRpc<R: tauri::Runtime>: Send + Sync {
    fn handle_rpc(
        self: Arc<Self>,
        window: tauri::Window<R>,
        channel: tauri::ipc::Channel<IpcResultResponse>,
        req: Request,
    ) -> CommandResult;
}

impl<R, TCtxFn, TCtx> HandleRpc<R> for RpcHandler<R, TCtxFn, TCtx>
where
    R: tauri::Runtime,
    TCtxFn: Fn(tauri::Window<R>) -> TCtx + Send + Sync + 'static,
    TCtx: Send + 'static,
{
    fn handle_rpc(
        self: Arc<Self>,
        window: tauri::Window<R>,
        channel: tauri::ipc::Channel<IpcResultResponse>,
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
    channel: tauri::ipc::Channel<IpcResultResponse>,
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
        .setup(move |app_handle, _| {
            if !app_handle.manage(State(Arc::new(RpcHandler {
                subscriptions: Default::default(),
                ctx_fn,
                procedures,
                phantom: Default::default(),
            }))) {
                return Err("Attempted to mount `rspc_tauri::plugin` multiple times. Please ensure you only mount it once!".into());
            }

            Ok(())
        })
        .build()
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
enum Request {
    /// A request to execute a procedure.
    Request {
        path: String,
        // #[serde(borrow)]
        input: Option<Box<RawValue>>,
    },
    /// Abort a running task
    /// You must provide the ID of the Tauri channel provided when the task was started.
    Abort(u32),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Response<'a, T: Serialize> {
    Value { code: u16, value: &'a T },
    Done,
}

/// The value `invoke` resolves with.
///
/// Pre-execution failures are reported here, not on the channel, so the client
/// can tell whether a subscription ever started.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum CommandResult {
    Started,
    Failed { code: u16, value: serde_json::Value },
    Aborted,
}

impl CommandResult {
    fn failed(err: ProcedureError) -> Self {
        let code = error_code(&err);
        // `ProcedureError` is always serializable, but never panic in the IPC
        // path if a user's resolver error value is not.
        let value = serde_json::to_value(&err).unwrap_or_else(|_| {
            serde_json::json!({
                "~rspc": true,
                "variant": "ResolverPanic",
                "message": "procedure error could not be serialized",
            })
        });
        Self::Failed { code, value }
    }
}

// This is a breaking change. Resolver errors previously came from the user.
fn error_code(err: &ProcedureError) -> u16 {
    match err {
        ProcedureError::NotFound => 404,
        ProcedureError::Deserialize(_) => 400,
        ProcedureError::Downcast(_) => 400,
        ProcedureError::Resolver(_) => 500,
        ProcedureError::Middleware(mw) => match mw.status() {
            s @ 400..=499 => s,
            500.. => 500,
            _ => 422,
        },
        ProcedureError::Unwind(_) => 500,
    }
}

fn send<'a, T: Serialize>(channel: &Channel<IpcResultResponse>, value: Response<'a, T>) -> bool {
    channel
        .send(IpcResultResponse(
            serde_json::to_string(&value)
                .map(InvokeResponseBody::Json)
                .map_err(|err| err.to_string()),
        ))
        .is_ok()
}

#[derive(Clone)]
struct IpcResultResponse(Result<InvokeResponseBody, String>);

impl IpcResponse for IpcResultResponse {
    fn body(self) -> tauri::Result<InvokeResponseBody> {
        self.0.map_err(|err| serde_json::Error::custom(err).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_results_match_the_client_wire_format() {
        assert_eq!(
            serde_json::to_value(CommandResult::Started).ok(),
            Some(serde_json::json!({ "type": "started" }))
        );
        assert_eq!(
            serde_json::to_value(CommandResult::Aborted).ok(),
            Some(serde_json::json!({ "type": "aborted" }))
        );
        assert_eq!(
            serde_json::to_value(CommandResult::failed(ProcedureError::NotFound)).ok(),
            Some(serde_json::json!({
                "type": "failed",
                "code": 404,
                "value": {
                    "~rspc": true,
                    "variant": "NotFound",
                    "message": "procedure not found",
                },
            }))
        );
    }
}
