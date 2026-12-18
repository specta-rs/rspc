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
    http::{Response, StatusCode, request::Parts},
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
        ChangeEvent, ChangeLog, ChangeLogError, ReplayResult, Revision, ScopeExtractor,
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
        Self {
            changelog: SharedChangeLog::new(changelog),
            keep_alive: DEFAULT_KEEP_ALIVE,
            shutdown: None,
        }
    }

    /// Build a [`ScopedChangeFeed`] reusing the exact [`ChangeLog`] and scope extractor configured
    /// on `procedures` (avoiding duplicated scope-formatting logic between RPC routes and
    /// `/_changes`).
    ///
    /// Returns `None` if `procedures` was not configured with a changelog.
    pub fn for_procedures<TCtx>(procedures: &Procedures<TCtx>) -> Option<ScopedChangeFeed<TCtx>> {
        let changelog = procedures.freshness()?.changelog.clone()?;
        Some(ScopedChangeFeed {
            feed: Self {
                changelog,
                keep_alive: DEFAULT_KEEP_ALIVE,
                shutdown: None,
            },
            scope_extractor: procedures.scope_extractor().cloned(),
        })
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
    pub async fn stream(&self, scope: impl Into<String>, cursor: ChangeCursor) -> Response<Body> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(ShutdownHandle::is_shutting_down)
        {
            return unavailable_response().map(Body::from);
        }

        let scope = scope.into();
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
        let latest_rev = if let Some(after) = cursor.0 {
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
                    initial_events.push_back(encode_control_sse_event("ready", &scope, &rev));
                    Some(rev)
                }
                Ok(ReplayResult::Resync { rev }) => {
                    initial_events.push_back(encode_control_sse_event("resync", &scope, &rev));
                    Some(rev)
                }
                Err(err) => {
                    tracing::error!(error = %err, scope = %scope, "freshness changelog replay failed");
                    return internal_error_response().map(Body::from);
                }
            }
        } else {
            match changelog.head(&scope).await {
                Ok(rev) => {
                    initial_events.push_back(encode_control_sse_event("ready", &scope, &rev));
                    (!rev.is_empty()).then_some(rev)
                }
                Err(err) => {
                    tracing::error!(error = %err, scope = %scope, "freshness changelog head failed");
                    return internal_error_response().map(Body::from);
                }
            }
        };

        let last_emitted = latest_rev.as_deref().and_then(Revision::parse);
        let shutdown_wait: Option<Pin<Box<dyn Future<Output = bool> + Send>>> =
            self.shutdown.as_ref().map(|handle| {
                let mut shutdown_rx = handle.subscribe();
                Box::pin(async move { shutdown_rx.wait_for(|&stopping| stopping).await.is_ok() })
                    as Pin<Box<dyn Future<Output = bool> + Send>>
            });

        let sse = Sse::new(ChangeFeedStream {
            scope,
            changelog,
            phase: if initial_events.is_empty() {
                FeedPhase::Live
            } else {
                FeedPhase::Initial(initial_events)
            },
            rx,
            overflowed,
            last_emitted,
            shutdown_wait,
            _guard: guard,
        })
        .keep_alive(KeepAlive::new().interval(self.keep_alive).text("keepalive"));

        let mut resp = sse.into_response();
        apply_private_sse_headers(resp.headers_mut());
        resp
    }
}

/// Router-bound SSE responder created by [`ChangeFeed::for_procedures`].
///
/// Reuses the router's own `Freshness::scope(...)` extractor so RPC procedures and `/_changes`
/// always agree on scope names.
pub struct ScopedChangeFeed<TCtx> {
    feed: ChangeFeed,
    scope_extractor: Option<ScopeExtractor<TCtx>>,
}

impl<TCtx> Clone for ScopedChangeFeed<TCtx> {
    fn clone(&self) -> Self {
        Self {
            feed: self.feed.clone(),
            scope_extractor: self.scope_extractor.clone(),
        }
    }
}

impl<TCtx> ScopedChangeFeed<TCtx> {
    /// Configure the SSE keepalive comment interval (default 15 seconds).
    pub fn keep_alive(mut self, interval: Duration) -> Self {
        self.feed = self.feed.keep_alive(interval);
        self
    }

    /// Link this change feed to an endpoint's [`ShutdownHandle`].
    pub fn with_shutdown(mut self, shutdown: ShutdownHandle) -> Self {
        self.feed = self.feed.with_shutdown(shutdown);
        self
    }

    /// Resolve the freshness scope for `ctx` using the router's configured extractor.
    pub fn scope_for(&self, ctx: &TCtx) -> Option<String> {
        self.scope_extractor.as_ref().and_then(|f| f(ctx))
    }

    /// Stream scoped freshness changes for `ctx`, returning `403 Forbidden` if the router's scope
    /// extractor returns `None` for this context.
    pub async fn stream_for(&self, ctx: &TCtx, cursor: ChangeCursor) -> Response<Body> {
        let Some(scope) = self.scope_for(ctx) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        self.feed.stream(scope, cursor).await
    }

    /// Access the underlying unscoped [`ChangeFeed`] for custom scope routing.
    pub fn inner(&self) -> &ChangeFeed {
        &self.feed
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
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => {
                            if this.check_overflow() {
                                continue;
                            }
                            return Poll::Pending;
                        }
                        Poll::Ready(None) => {
                            this.phase = FeedPhase::Closed;
                            return Poll::Ready(None);
                        }
                        Poll::Ready(Some(change)) => {
                            if this.check_overflow() {
                                continue;
                            }
                            if let Some(parsed) = change.rev.as_deref().and_then(Revision::parse) {
                                if let Some(ref prev) = this.last_emitted {
                                    if prev.epoch == parsed.epoch && parsed.seq <= prev.seq {
                                        continue;
                                    }
                                    let epoch_changed = prev.epoch != parsed.epoch;
                                    let non_contiguous = change
                                        .from
                                        .as_deref()
                                        .and_then(Revision::parse)
                                        .is_some_and(|from| {
                                            from.epoch == prev.epoch && from.seq > prev.seq
                                        });
                                    if epoch_changed || non_contiguous {
                                        let rev = change.rev.as_deref().unwrap_or("");
                                        this.last_emitted = Some(parsed);
                                        return Poll::Ready(Some(Ok(encode_control_sse_event(
                                            "resync",
                                            &this.scope,
                                            rev,
                                        ))));
                                    }
                                }
                                this.last_emitted = Some(parsed);
                            }
                            if let Some(ev) = encode_change_sse_event(&change) {
                                return Poll::Ready(Some(Ok(ev)));
                            }
                        }
                    }
                }
            }
        }
    }
}
