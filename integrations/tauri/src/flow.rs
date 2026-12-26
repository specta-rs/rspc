//! Flow control of subscriptions over Tauri channels, which have none of their own (IPC-04).
//!
//! `crates/protocol/tests/message.rs` includes this file, so that its behavior is also tested on
//! hosts without a webview toolkit.

use std::{
    future::poll_fn,
    sync::{Mutex, MutexGuard, PoisonError},
    task::{Poll, Waker},
};

/// Largest window a client may ask for.
pub(crate) const MAX_WINDOW: usize = 1024;
/// Window of a client that does not say.
pub(crate) const DEFAULT_WINDOW: usize = 256;

/// Counts the items a client is still prepared to take.
///
/// The task acquires one credit per item and stops polling the procedure without it, so a slow
/// webview slows the procedure down and nothing piles up in between. A terminal frame needs no
/// credit: a client that stopped reading must still learn that the stream is over. Credit never
/// exceeds the window, so a client that acknowledges too much cannot unbound the queue.
#[derive(Debug)]
pub(crate) struct Credits {
    window: usize,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    available: usize,
    waker: Option<Waker>,
}

impl Credits {
    /// Windows outside `1..=MAX_WINDOW` are clamped.
    pub(crate) fn new(window: usize) -> Self {
        let window = window.clamp(1, MAX_WINDOW);
        Self {
            window,
            state: Mutex::new(State {
                available: window,
                waker: None,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The client consumed `items` more items.
    pub(crate) fn grant(&self, items: usize) {
        let waker = {
            let mut state = self.state();
            state.available = state.available.saturating_add(items).min(self.window);
            if state.available == 0 {
                return;
            }
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Wait until one more item fits. Only one task may wait.
    pub(crate) async fn acquire(&self) {
        poll_fn(|cx| {
            let mut state = self.state();
            if state.available == 0 {
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            state.available -= 1;
            Poll::Ready(())
        })
        .await;
    }
}
