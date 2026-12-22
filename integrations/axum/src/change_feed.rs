//! Standalone, auth-agnostic Axum SSE change feed (`GET {prefix}/_changes`).
//!
//! Applications mount this on their own Axum route using normal Axum extractors and Tower
//! middleware for access control and scope selection, while [`ChangeFeed`] handles cursor
//! parsing (`Last-Event-ID` / `?after=`), subscribe-before-replay ordering, deduplication,
//! gap/overflow resynchronization, private SSE headers, keepalives, and graceful shutdown.

use std::{
    collections::VecDeque,
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::Body,
    extract::FromRequestParts,
    http::{Response, request::Parts},
    response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures_core::Stream;
use rspc_http::{
    DEFAULT_KEEP_ALIVE, apply_private_sse_headers, internal_error_response, parse_query_param,
    unavailable_response,
};
use rspc_procedure::{
    Procedures,
    freshness::{
        ChangeEvent, ChangeLog, ChangeLogError, FreshnessScope, ReplayResult, Revision,
        SharedChangeLog, SubscriptionGuard,
    },
};
use tokio::sync::mpsc;

use crate::ShutdownHandle;

const CHANGE_FEED_CHANNEL_CAPACITY: usize = 256;

/// Replay cursor extracted from an incoming HTTP request for [`ChangeFeed::stream`].
///
/// Prefers a non-empty `Last-Event-ID` request header and falls back to the `?after=` query
/// parameter (`PROTOCOL.md` FRESH-09).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChangeCursor(pub Option<String>);

impl ChangeCursor {
    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ChangeCursor {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let rev = parts
            .headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| parse_query_param(parts.uri.query(), "after"));
        Ok(Self(rev))
    }
}

/// Reusable Axum SSE responder for a [`ChangeLog`].
///
/// Mount on any application-owned route (conventionally `GET {prefix}/_changes`) alongside normal
/// Axum extractors and Tower middleware:
///
/// ```rust,ignore
/// let feed = rspc_axum::ChangeFeed::new(changelog.clone())
///     .with_shutdown(shutdown.clone());
///
/// let app = axum::Router::new()
///     .merge(rpc)
///     .route(
///         "/rspc/_changes",
///         axum::routing::get(move |tenant: MyAuthTenant, cursor: rspc_axum::ChangeCursor| async move {
///             feed.stream(tenant.scope(), cursor).await
///         }),
///     );
/// ```
#[derive(Clone)]
pub struct ChangeFeed {
    changelog: SharedChangeLog,
    keep_alive: Duration,
    shutdown: Option<ShutdownHandle>,
}

impl ChangeFeed {
    pub fn new(changelog: impl ChangeLog) -> Self {
        Self::from_shared(SharedChangeLog::new(changelog))
    }

    fn from_shared(changelog: SharedChangeLog) -> Self {
        Self {
            changelog,
            keep_alive: DEFAULT_KEEP_ALIVE,
            shutdown: None,
        }
    }

    /// Reuse the router's change log, if configured. The application authenticates
    /// each connection and passes its authorized scope to [Self::stream].
    pub fn for_procedures<C>(procedures: &Procedures<C>) -> Option<Self> {
        let runtime = procedures.freshness()?;
        runtime.changelog.clone().map(Self::from_shared)
    }

    /// Configure the SSE keepalive comment interval (default 15 seconds).
    ///
    /// # Panics
    ///
    /// Panics if `interval` is zero.
    pub fn keep_alive(mut self, interval: Duration) -> Self {
        assert!(
            !interval.is_zero(),
            "keep_alive interval must be greater than zero"
        );
        self.keep_alive = interval;
        self
    }

    /// Link this change feed to an endpoint's [`ShutdownHandle`] so shutdown rejects new
    /// connections with `503 Unavailable` and closes open streams cleanly at EOF (`LIM-04`).
    pub fn with_shutdown(mut self, shutdown: ShutdownHandle) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// Stream scoped freshness changes (`event: change`, `event: ready`, `event: resync`) as an
    /// SSE response for the application-resolved `scope`.
    pub async fn stream(&self, scope: FreshnessScope, cursor: ChangeCursor) -> Response<Body> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(ShutdownHandle::is_shutting_down)
        {
            return unavailable_response().map(Body::from);
        }

        let scope = scope.into_string();
        let changelog = self.changelog.clone();

        // Subscribe BEFORE reading head / replaying so no committed event can slip into a gap.
        let (tx, rx) = mpsc::channel::<ChangeEvent>(CHANGE_FEED_CHANNEL_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflow_flag = Arc::clone(&overflowed);
        let guard = changelog.subscribe(
            &scope,
            Arc::new(move |event| match tx.try_send(event) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    overflow_flag.store(true, Ordering::Release);
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }),
        );

        let mut initial_events: VecDeque<Event> = VecDeque::new();
        let (control, rev) = if let Some(after) = cursor.0 {
            match changelog.since(&scope, &after).await {
                Ok(ReplayResult::Events(events)) => {
                    let mut rev = after;
                    for ev in events {
                        if let Some(ref ev_rev) = ev.rev {
                            rev = ev_rev.clone();
                        }
                        if let Some(sse) = encode_change_sse_event(&ev) {
                            initial_events.push_back(sse);
                        }
                    }
                    ("ready", rev)
                }
                Ok(ReplayResult::Resync { rev }) => ("resync", rev),
                Err(err) => {
                    tracing::error!(error = %err, scope = %scope, "freshness changelog replay failed");
                    return internal_error_response().map(Body::from);
                }
            }
        } else {
            match changelog.head(&scope).await {
                Ok(rev) => ("ready", rev),
                Err(err) => {
                    tracing::error!(error = %err, scope = %scope, "freshness changelog head failed");
                    return internal_error_response().map(Body::from);
                }
            }
        };

        initial_events.push_back(encode_control_sse_event(control, &scope, &rev));
        let shutdown_wait: Option<Pin<Box<dyn Future<Output = bool> + Send>>> =
            self.shutdown.as_ref().map(|handle| {
                let mut shutdown_rx = handle.subscribe();
                Box::pin(async move { shutdown_rx.wait_for(|&stopping| stopping).await.is_ok() })
                    as Pin<Box<dyn Future<Output = bool> + Send>>
            });

        let sse = Sse::new(ChangeFeedStream {
            scope,
            changelog,
            phase: FeedPhase::Initial(initial_events),
            rx,
            overflowed,
            last_emitted: Revision::parse(&rev),
            shutdown_wait,
            _guard: guard,
        })
        .keep_alive(KeepAlive::new().interval(self.keep_alive).text("keepalive"));

        let mut resp = sse.into_response();
        apply_private_sse_headers(resp.headers_mut());
        resp
    }
}

fn encode_control_sse_event(kind: &str, scope: &str, rev: &str) -> Event {
    let data = serde_json::json!({ "scope": scope, "rev": rev }).to_string();
    let ev = Event::default().event(kind).data(data);
    if rev.is_empty() { ev } else { ev.id(rev) }
}

fn encode_change_sse_event(change: &ChangeEvent) -> Option<Event> {
    let data = serde_json::to_string(change).ok()?;
    let mut ev = Event::default().event("change").data(data);
    if let Some(ref rev) = change.rev {
        ev = ev.id(rev.as_str());
    }
    Some(ev)
}

/// Explicit state machine for `/_changes` SSE delivery.
///
/// Illegal states are unrepresentable: `Resyncing` cannot poll stale buffered `rx` items until
/// `changelog.head(&scope)` completes and updates `last_emitted`.
enum FeedPhase {
    Initial(VecDeque<Event>),
    Live,
    Resyncing(Pin<Box<dyn Future<Output = Result<String, ChangeLogError>> + Send>>),
    Closed,
}

struct ChangeFeedStream {
    scope: String,
    changelog: SharedChangeLog,
    phase: FeedPhase,
    rx: mpsc::Receiver<ChangeEvent>,
    overflowed: Arc<AtomicBool>,
    last_emitted: Option<Revision>,
    shutdown_wait: Option<Pin<Box<dyn Future<Output = bool> + Send>>>,
    _guard: SubscriptionGuard,
}

impl ChangeFeedStream {
    fn live_event(&mut self, change: &ChangeEvent) -> Option<Event> {
        if let Some(rev) = change.rev.as_deref()
            && let Some(parsed) = Revision::parse(rev)
        {
            if let Some(prev) = &self.last_emitted {
                if prev.epoch == parsed.epoch && parsed.seq <= prev.seq {
                    return None;
                }
                let gap = change
                    .from
                    .as_deref()
                    .and_then(Revision::parse)
                    .is_some_and(|from| from.epoch == prev.epoch && from.seq > prev.seq);
                if prev.epoch != parsed.epoch || gap {
                    self.last_emitted = Some(parsed);
                    return Some(encode_control_sse_event("resync", &self.scope, rev));
                }
            }
            self.last_emitted = Some(parsed);
        }
        encode_change_sse_event(change)
    }

    fn check_overflow(&mut self) -> bool {
        if !self.overflowed.swap(false, Ordering::AcqRel) {
            return false;
        }
        // Drain stale queued events before reading head so any event emitted AFTER head()
        // remains in `rx` while any event BEFORE head() is deduplicated by `last_emitted`.
        while self.rx.try_recv().is_ok() {}
        let changelog = self.changelog.clone();
        let scope = self.scope.clone();
        self.phase = FeedPhase::Resyncing(Box::pin(async move { changelog.head(&scope).await }));
        true
    }
}

impl Stream for ChangeFeedStream {
    type Item = Result<Event, Infallible>;

    #[deny(clippy::wildcard_enum_match_arm)]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if matches!(this.phase, FeedPhase::Closed) {
            return Poll::Ready(None);
        }
        if let Some(shutdown_wait) = this.shutdown_wait.as_mut()
            && let Poll::Ready(triggered) = shutdown_wait.as_mut().poll(cx)
        {
            this.shutdown_wait = None;
            if triggered {
                this.phase = FeedPhase::Closed;
                return Poll::Ready(None);
            }
        }
        loop {
            match &mut this.phase {
                FeedPhase::Closed => return Poll::Ready(None),
                FeedPhase::Initial(queue) => {
                    if let Some(ev) = queue.pop_front() {
                        return Poll::Ready(Some(Ok(ev)));
                    }
                    this.phase = FeedPhase::Live;
                }
                FeedPhase::Resyncing(resync_fut) => match resync_fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(rev)) => {
                        this.phase = FeedPhase::Live;
                        if let Some(parsed) = Revision::parse(&rev) {
                            this.last_emitted = Some(parsed);
                        }
                        return Poll::Ready(Some(Ok(encode_control_sse_event(
                            "resync",
                            &this.scope,
                            &rev,
                        ))));
                    }
                    Poll::Ready(Err(err)) => {
                        tracing::error!(error = %err, scope = %this.scope, "freshness changelog resync head failed");
                        this.phase = FeedPhase::Closed;
                        return Poll::Ready(None);
                    }
                },
                FeedPhase::Live => {
                    if this.check_overflow() {
                        continue;
                    }
                    let received = this.rx.poll_recv(cx);
                    if let Poll::Ready(None) = received {
                        this.phase = FeedPhase::Closed;
                        return Poll::Ready(None);
                    }
                    if this.check_overflow() {
                        continue;
                    }
                    let Poll::Ready(Some(change)) = received else {
                        return Poll::Pending;
                    };
                    if let Some(event) = this.live_event(&change) {
                        return Poll::Ready(Some(Ok(event)));
                    }
                }
            }
        }
    }
}
