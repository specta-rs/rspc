use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use tokio::sync::{watch, Notify};

/// Controls one generation of a mounted [endpoint](crate::Endpoint).
#[derive(Clone, Debug)]
pub struct ShutdownHandle {
    pub(crate) state: Arc<ShutdownState>,
}

impl ShutdownHandle {
    /// Reject new calls with 503 and end active subscriptions with a terminal
    /// Unavailable frame (LIM-04, SSE-06). Already running queries may finish.
    pub fn begin_shutdown(&self) {
        self.state.close_admission();
        // An admitted subscription may still be between its last check and subscribe().
        self.state.shutdown_tx.send_replace(true);
    }

    /// Returns true once shutdown has been initiated.
    pub fn is_shutting_down(&self) -> bool {
        self.state.is_shutting_down()
    }

    /// Number of currently running supervised mutations in this generation.
    pub fn in_flight_mutations(&self) -> usize {
        self.state.mutations.count.load(Ordering::SeqCst)
    }

    /// Begin graceful shutdown and wait for supervised mutations only.
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.state.mutations.wait().await;
    }

    /// Like [shutdown](Self::shutdown), returning false if the deadline expires.
    pub async fn shutdown_timeout(&self, timeout: Duration) -> bool {
        self.begin_shutdown();
        tokio::time::timeout(timeout, self.state.mutations.wait())
            .await
            .is_ok()
    }

    pub(crate) fn begin_drain(&self) {
        self.begin_shutdown();
        self.state.drain_tx.send_replace(true);
    }

    /// Close admission and wait up to one shared timeout for all generation work.
    ///
    /// Pending request bodies, context extraction and queries are cancelled with
    /// 503. Inline reads stop without discarding the write result. SSE producers
    /// release when the terminal frame is polled or the body is dropped. Executing
    /// mutations retain their usual supervision and disconnect behavior.
    ///
    /// False means work may still be running. The deadline never aborts a write
    /// or frees its permit. Call again to wait longer. This tracks adapter work,
    /// excluding network flushes and tasks spawned independently by application code.
    pub async fn drain_timeout(&self, timeout: Duration) -> bool {
        self.begin_drain();
        tokio::time::timeout(timeout, async {
            // Every handoff (to a stream or detached write) registers before
            // the request guard leaves. No new handoffs after requests hit zero.
            self.state.requests.wait().await;
            self.state.mutations.wait().await;
        })
        .await
        .is_ok()
    }
}

#[derive(Debug)]
pub(crate) struct ShutdownState {
    shutting_down: AtomicBool,
    requests: Arc<InFlight>,
    mutations: Arc<InFlight>,
    shutdown_tx: watch::Sender<bool>,
    drain_tx: watch::Sender<bool>,
}

impl ShutdownState {
    pub(crate) fn new() -> Self {
        Self {
            shutting_down: AtomicBool::new(false),
            requests: Arc::default(),
            mutations: Arc::default(),
            shutdown_tx: watch::Sender::new(false),
            drain_tx: watch::Sender::new(false),
        }
    }

    pub(crate) fn close_admission(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub(crate) async fn until_drained<F: Future>(&self, work: F) -> Option<F::Output> {
        let mut drain = self.drain_tx.subscribe();
        tokio::select! {
            biased;
            _ = drain.wait_for(|&draining| draining) => None,
            result = work => Some(result),
        }
    }

    pub(crate) fn try_enter_request(&self) -> Option<InFlightGuard> {
        self.requests.try_enter(self)
    }

    pub(crate) fn try_enter_supervised_mutation(&self) -> Option<InFlightGuard> {
        self.mutations.try_enter(self)
    }

    // Overlap the request and response guards even when shutdown has already
    // begun. The admitted stream still owes a terminal frame and producer drop.
    pub(crate) fn track_subscription(&self) -> InFlightGuard {
        self.requests.enter()
    }
}

#[derive(Debug, Default)]
struct InFlight {
    count: AtomicUsize,
    notify: Notify,
}

impl InFlight {
    fn enter(self: &Arc<Self>) -> InFlightGuard {
        self.count.fetch_add(1, Ordering::SeqCst);
        InFlightGuard(self.clone())
    }

    fn try_enter(self: &Arc<Self>, state: &ShutdownState) -> Option<InFlightGuard> {
        // Rejections after closure must not keep an otherwise idle drain busy.
        if state.is_shutting_down() {
            return None;
        }
        // Increment before rechecking the gate. With SeqCst either shutdown
        // sees this registration or we see its closed gate and roll back.
        let guard = self.enter();
        (!state.is_shutting_down()).then_some(guard)
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) struct InFlightGuard(Arc<InFlight>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.notify.notify_waiters();
        }
    }
}
