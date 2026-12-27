//! LISTEN and local commits only wake the worker. The durable log determines
//! delivery order, even when two handlers call mark_committed in reverse order.

use std::{
    collections::HashMap,
    future::poll_fn,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use rspc::freshness::{
    ChangeEvent, ChangeListener, ChangeLogError, PreparedChange, ReplayResult, Revision,
    SubscriptionGuard,
};
use serde::Deserialize;
use tokio::{
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::sleep,
};
use tokio_postgres::{AsyncMessage, Config, NoTls};

use crate::{connect, db, read_head, replay};

pub(super) struct Live {
    registry: Arc<Registry>,
    task: JoinHandle<()>,
}

impl Live {
    pub async fn start(config: Config) -> Result<Self, ChangeLogError> {
        let registry = Arc::new(Registry::default());
        let background = registry.clone();
        let (ready, started) = oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::join!(
                listen(&config, &background, ready),
                deliver(&config, &background)
            );
        });
        let live = Self { registry, task };
        started
            .await
            .map_err(|_| ChangeLogError::new("LISTEN task stopped during startup"))??;
        Ok(live)
    }

    pub fn shutdown(&self) {
        self.task.abort();
    }

    pub fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        self.registry.subscribe(scope, listener)
    }

    pub fn seed(&self, scope: &str, head: &Revision) {
        if let Some(entry) = self.registry.lock().scopes.get_mut(scope) {
            if entry.cursor.is_none() {
                // The feed itself supplied the baseline before the worker ran.
                entry.dirty = false;
            }
            entry.include_start(head.clone());
        }
    }

    pub fn on_committed(&self, event: &ChangeEvent) {
        if let (Some(scope), Some(rev)) =
            (&event.scope, event.rev.as_deref().and_then(Revision::parse))
        {
            self.registry.hint(scope, rev);
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
struct Registry {
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    next_id: u64,
    scopes: HashMap<String, Subscribers>,
}

#[derive(Default)]
struct Subscribers {
    generation: u64,
    listeners: HashMap<u64, ChangeListener>,
    cursor: Option<Revision>,
    delivered: bool,
    dirty: bool,
}

impl Subscribers {
    // Before the first delivery, a concurrent head read and the first few
    // notifications can arrive in any order. Keep the earliest required start.
    // Once delivered, only the SQL replay worker may advance the cursor.
    fn include_start(&mut self, start: Revision) {
        if !self.delivered
            && self
                .cursor
                .as_ref()
                .is_none_or(|current| current.epoch == start.epoch && start.seq < current.seq)
        {
            self.cursor = Some(start);
        }
    }
}

struct Pending {
    scope: String,
    generation: u64,
    cursor: Option<Revision>,
}

impl Registry {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn subscribe(self: &Arc<Self>, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        let scope = scope.to_owned();
        let mut state = self.lock();
        state.next_id += 1;
        let id = state.next_id;
        let entry = state.scopes.entry(scope.clone()).or_insert_with(|| {
            // Raw ChangeLog subscribers may never call head() themselves.
            // Establish a baseline for reconciliation on the first guard.
            self.wake.notify_one();
            Subscribers {
                generation: id,
                dirty: true,
                ..Default::default()
            }
        });
        entry.listeners.insert(id, listener);
        let registry = Arc::downgrade(self);
        SubscriptionGuard::new(move || {
            if let Some(registry) = registry.upgrade() {
                registry.remove(&scope, id);
            }
        })
    }

    fn remove(&self, scope: &str, id: u64) {
        let mut state = self.lock();
        if let Some(entry) = state.scopes.get_mut(scope) {
            let removed = entry.listeners.remove(&id);
            if entry.listeners.is_empty() {
                state.scopes.remove(scope);
            }
            drop(state);
            drop(removed);
        }
    }

    fn hint(&self, scope: &str, rev: Revision) {
        let mut state = self.lock();
        let Some(entry) = state.scopes.get_mut(scope) else {
            return;
        };
        if entry.delivered
            && entry
                .cursor
                .as_ref()
                .is_some_and(|c| c.epoch == rev.epoch && c.seq >= rev.seq)
        {
            return;
        }
        entry.include_start(Revision {
            epoch: rev.epoch,
            seq: rev.seq.saturating_sub(1),
        });
        entry.dirty = true;
        self.wake.notify_one();
    }

    fn reconcile(&self) {
        for entry in self.lock().scopes.values_mut() {
            entry.dirty = true;
        }
        self.wake.notify_one();
    }

    fn pending(&self) -> Vec<Pending> {
        self.lock()
            .scopes
            .iter_mut()
            .filter_map(|(scope, entry)| {
                std::mem::take(&mut entry.dirty).then(|| Pending {
                    scope: scope.clone(),
                    generation: entry.generation,
                    cursor: entry.cursor.clone(),
                })
            })
            .collect()
    }

    fn dispatch(&self, pending: &Pending, head: Revision, events: Vec<ChangeEvent>) {
        let scope = pending.scope.as_str();
        let listeners = {
            let mut state = self.lock();
            let Some(entry) = state.scopes.get_mut(scope) else {
                return;
            };
            // The final guard could have dropped and a new feed opened during SQL.
            if entry.generation != pending.generation {
                return;
            }
            if entry.cursor != pending.cursor {
                // A lower initial watermark arrived during replay. A baseline
                // read has no events to retry, and any hint already queued a wake.
                if pending.cursor.is_some() {
                    entry.dirty = true;
                    self.wake.notify_one();
                }
                return;
            }
            entry.cursor = Some(head);
            entry.delivered |= !events.is_empty();
            entry.listeners.clone()
        };
        // Call outside the registry lock. A listener may drop its own guard.
        for (id, listener) in listeners {
            for event in &events {
                if !catch_unwind(AssertUnwindSafe(|| listener(event.clone()))).unwrap_or(false) {
                    self.remove(scope, id);
                    break;
                }
            }
        }
    }
}

fn parse_hint(payload: &str) -> Option<(String, Revision)> {
    #[derive(Deserialize)]
    struct Hint {
        scope: String,
        epoch: String,
        seq: u64,
    }
    let hint: Hint = serde_json::from_str(payload).ok()?;
    if hint.scope.trim().is_empty() || hint.seq == 0 {
        return None;
    }
    let rev = Revision::parse(&Revision::format(&hint.epoch, hint.seq))?;
    Some((hint.scope, rev))
}

type Ready = oneshot::Sender<Result<(), ChangeLogError>>;

async fn listen(config: &Config, registry: &Registry, ready: Ready) {
    let mut ready = Some(ready);
    let mut delay = Duration::from_millis(100);
    loop {
        let error = listen_once(config, registry, &mut ready, &mut delay).await;
        if let Some(sender) = ready.take() {
            let _ = sender.send(Err(error));
            return;
        }
        eprintln!("LISTEN disconnected: {error}. Retrying in {delay:?}");
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

async fn listen_once(
    config: &Config,
    registry: &Registry,
    ready: &mut Option<Ready>,
    delay: &mut Duration,
) -> ChangeLogError {
    let (client, mut connection) = match config.connect(NoTls).await {
        Ok(pair) => pair,
        Err(error) => return db(error),
    };
    let register = client.batch_execute("LISTEN rspc_changes");
    tokio::pin!(register);
    let mut registered = false;
    loop {
        tokio::select! {
            result = &mut register, if !registered => {
                if let Err(error) = result {
                    return db(error);
                }
                registered = true;
                *delay = Duration::from_millis(100);
                if let Some(sender) = ready.take() {
                    let _ = sender.send(Ok(()));
                } else {
                    // Subscribe first, then recover anything committed during the outage.
                    registry.reconcile();
                }
            }
            message = poll_fn(|cx| connection.poll_message(cx)) => match message {
                Some(Ok(AsyncMessage::Notification(n))) => {
                    if let Some((scope, rev)) = parse_hint(n.payload()) {
                        registry.hint(&scope, rev);
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return db(error),
                None => return ChangeLogError::new("LISTEN connection closed"),
            }
        }
    }
}

async fn deliver(config: &Config, registry: &Registry) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.tick().await;
    loop {
        tokio::select! {
            _ = registry.wake.notified() => {}
            _ = interval.tick() => registry.reconcile(),
        }
        for pending in registry.pending() {
            match catch_up(config, &pending).await {
                Ok((head, events)) => registry.dispatch(&pending, head, events),
                Err(error) => {
                    eprintln!("Change replay failed: {error}");
                    sleep(Duration::from_secs(1)).await;
                    registry.reconcile();
                    break;
                }
            }
        }
    }
}

async fn catch_up(
    config: &Config,
    pending: &Pending,
) -> Result<(Revision, Vec<ChangeEvent>), ChangeLogError> {
    let scope = pending.scope.as_str();
    let client = connect(config).await?;
    let head = read_head(&client, scope).await?;
    let Some(cursor) = &pending.cursor else {
        return Ok((head, vec![]));
    };
    let events = match replay(&client, scope, &head, &cursor.to_string()).await? {
        ReplayResult::Events(events) => events,
        // A gap or epoch change makes change_feed emit resync. For a single
        // pruned successor, conservatively invalidate AND evict the entire scope.
        ReplayResult::Resync { .. } => vec![
            PreparedChange {
                scope: scope.to_owned(),
                tags: vec!["*".into()],
                evict: vec!["*".into()],
            }
            .into_event(&head.epoch, head.seq),
        ],
    };
    Ok((head, events))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn rev(seq: u64) -> Revision {
        Revision {
            epoch: "e".into(),
            seq,
        }
    }

    #[test]
    fn notifications_validate_the_payload_and_revision() {
        assert_eq!(
            parse_hint(r#"{"scope":"org:a","epoch":"e","seq":7}"#),
            Some(("org:a".into(), rev(7)))
        );
        for malformed in [
            "not JSON",
            "{}",
            r#"{"scope":"","epoch":"e","seq":1}"#,
            r#"{"scope":"a","epoch":"bad:epoch","seq":1}"#,
            r#"{"scope":"a","epoch":"e","seq":0}"#,
            r#"{"scope":"a","epoch":"e","seq":9007199254740992}"#,
            r#"{"scope":"a","epoch":"e","seq":"1"}"#,
        ] {
            assert_eq!(parse_hint(malformed), None);
        }
    }

    #[test]
    fn guards_and_false_returns_clean_up_without_reviving_stale_work() {
        let registry = Arc::new(Registry::default());
        let guard = registry.subscribe("s", Arc::new(|_| true));
        registry.hint("s", rev(1));
        let pending = registry.pending().remove(0);
        drop(guard);
        assert!(registry.lock().scopes.is_empty());

        let (tx, rx) = mpsc::channel();
        let _guard = registry.subscribe(
            "s",
            Arc::new(move |event| {
                let _ = tx.send(event);
                false
            }),
        );
        registry.dispatch(&pending, rev(1), vec![ChangeEvent::default()]);
        assert!(rx.try_recv().is_err());
        registry.hint("s", rev(2));
        let pending = registry.pending().remove(0);
        registry.dispatch(&pending, rev(3), vec![ChangeEvent::default(); 2]);
        assert_eq!(rx.try_iter().count(), 1);
        assert!(registry.lock().scopes.is_empty());
    }

    #[test]
    fn duplicate_wakes_coalesce_and_cannot_rewind_or_skip_the_cursor() {
        let registry = Arc::new(Registry::default());
        let _guard = registry.subscribe("s", Arc::new(|_| true));
        let baseline = registry.pending().remove(0);
        registry.dispatch(&baseline, rev(0), vec![]);
        registry.hint("other", rev(1));
        assert!(registry.pending().is_empty());
        registry.hint("s", rev(1));
        registry.hint("s", rev(1));
        let pending = registry.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].cursor, Some(rev(0)));
        registry.dispatch(&pending[0], rev(1), vec![ChangeEvent::default()]);
        registry.hint("s", rev(1));
        assert!(registry.pending().is_empty());
        registry.hint("s", rev(3));
        registry.hint("s", rev(2));
        assert_eq!(registry.pending()[0].cursor, Some(rev(1)));
    }

    #[test]
    fn earlier_first_hint_during_replay_restarts_at_the_lower_cursor() {
        let registry = Arc::new(Registry::default());
        let (send, received) = mpsc::channel();
        let _guard = registry.subscribe("s", Arc::new(move |event| send.send(event).is_ok()));
        registry.hint("s", rev(2));
        let in_flight = registry.pending().remove(0);
        registry.hint("s", rev(1));
        registry.dispatch(&in_flight, rev(2), vec![ChangeEvent::default()]);
        assert!(received.try_recv().is_err());
        let retry = registry.pending().remove(0);
        assert_eq!(retry.cursor, Some(rev(0)));
        registry.dispatch(&retry, rev(2), vec![ChangeEvent::default(); 2]);
        assert_eq!(received.try_iter().count(), 2);
    }
}
