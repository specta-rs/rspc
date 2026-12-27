use std::{
    future::poll_fn,
    pin::Pin,
    sync::Arc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures_util::{Stream, StreamExt};
use postgres_changelog::{PgChangeLog, demo};
use rspc::{
    FreshnessScope,
    freshness::{
        ChangeEvent, ChangeFeedEvent, ChangeLog, PreparedChange, QueryFreshness, ReplayResult,
        Revision,
    },
};
use serde::Deserialize;
use serde_json::json;
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use tokio_postgres::{AsyncMessage, NoTls};

const WAIT: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(200);

struct Host {
    url: String,
    http: reqwest::Client,
    log: Arc<PgChangeLog>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Host {
    fn drop(&mut self) {
        // Dropping the whole runtime also cancels Axum's accepted connections,
        // which would outlive an aborted serve() future on the test runtime.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("host thread failed");
        }
    }
}

impl Host {
    async fn start(database: String, scope: FreshnessScope) -> Self {
        let (ready, started) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let thread = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("host runtime")
                .block_on(async move {
                    let log = Arc::new(
                        PgChangeLog::connect(&database)
                            .await
                            .expect("PostgreSQL connection"),
                    );
                    let app = demo::app(log.clone(), scope).await.expect("demo router");
                    let listener = TcpListener::bind("127.0.0.1:0").await.expect("TCP bind");
                    let addr = listener.local_addr().expect("bound address");
                    let _ = ready.send((format!("http://{addr}/rspc"), log));
                    tokio::select! {
                        result = axum::serve(listener, app) => result.expect("HTTP server"),
                        _ = stopped => {}
                    }
                });
        });
        let (url, log) = timeout(WAIT, started)
            .await
            .expect("host startup timed out")
            .expect("host startup failed");
        Self {
            url,
            log,
            stop: Some(stop),
            thread: Some(thread),
            http: reqwest::Client::builder()
                .no_proxy()
                .read_timeout(WAIT * 2)
                .build()
                .expect("HTTP client"),
        }
    }

    async fn write(&self, action: &str, title: &str) -> ChangeEvent {
        #[derive(Deserialize)]
        struct Receipt {
            change: ChangeEvent,
        }
        self.http
            .post(format!("{}/todos.{action}", self.url))
            .json(&json!({"input": title}))
            .send()
            .await
            .expect("mutation")
            .error_for_status()
            .expect("successful mutation")
            .json::<Receipt>()
            .await
            .expect("transactional receipt")
            .change
    }

    async fn list(&self) -> Snapshot {
        self.http
            .get(format!("{}/todos.list", self.url))
            .send()
            .await
            .expect("query")
            .error_for_status()
            .expect("successful query")
            .json()
            .await
            .expect("versioned todo snapshot")
    }

    async fn feed(&self, after: Option<&str>) -> Feed {
        let mut request = self.http.get(format!("{}/changes", self.url));
        if let Some(cursor) = after {
            request = request.header("Last-Event-ID", cursor);
        }
        let response = request
            .send()
            .await
            .expect("open SSE")
            .error_for_status()
            .expect("SSE status");
        assert!(
            response.headers()["content-type"]
                .to_str()
                .expect("content type")
                .starts_with("text/event-stream")
        );
        Feed(Box::pin(response.bytes_stream().eventsource()))
    }
}

#[derive(Deserialize)]
struct Snapshot {
    data: Vec<String>,
    fresh: QueryFreshness,
}

type Frame = Result<Event, EventStreamError<reqwest::Error>>;
struct Feed(Pin<Box<dyn Stream<Item = Frame> + Send>>);

impl Feed {
    async fn expect(&mut self, rev: &str, expected: ChangeFeedEvent) {
        #[derive(Deserialize)]
        struct Envelope {
            data: ChangeFeedEvent,
        }
        let event = timeout(WAIT, self.0.next())
            .await
            .expect("SSE timed out")
            .expect("unexpected EOF")
            .expect("SSE frame");
        assert_eq!(event.id, rev);
        let envelope: Envelope = serde_json::from_str(&event.data).expect("change feed envelope");
        assert_eq!(envelope.data, expected);
    }

    async fn ready(&mut self, scope: &str, rev: &str) {
        self.expect(
            rev,
            ChangeFeedEvent::Ready {
                scope: scope.into(),
                rev: rev.into(),
            },
        )
        .await;
    }

    async fn change(&mut self, event: &ChangeEvent) {
        self.expect(
            revision(event),
            ChangeFeedEvent::Change {
                event: event.clone().into(),
            },
        )
        .await;
    }

    async fn quiet(&mut self) {
        assert!(
            timeout(QUIET, self.0.next()).await.is_err(),
            "unexpected SSE frame or disconnect"
        );
    }
}

fn revision(event: &ChangeEvent) -> &str {
    event.rev.as_deref().expect("certified change")
}

fn assert_successor(scope: &str, before: &str, event: &ChangeEvent) {
    let previous = Revision::parse(before).expect("valid previous watermark");
    assert_eq!(event.scope.as_deref(), Some(scope));
    assert_eq!(event.from.as_deref(), Some(before));
    assert_eq!(
        revision(event),
        Revision::format(&previous.epoch, previous.seq + 1)
    );
    assert_eq!(event.tags, ["TodoTag/Todos"]);
}

async fn cluster(name: &str) -> (String, Host, Host) {
    let database = std::env::var("DATABASE_URL").expect("set DATABASE_URL to run PostgreSQL tests");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let scope = FreshnessScope::new(format!("pg:{name}:{}:{nonce}", std::process::id()))
        .expect("test scope");
    let (a, b) = tokio::join!(
        Host::start(database.clone(), scope.clone()),
        Host::start(database, scope.clone())
    );
    assert_ne!(a.url, b.url);
    (scope.into_string(), a, b)
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn live_on_b_after_a_commits() {
    let (scope, a, b) = cluster("live").await;
    let initial = a.log.head(&scope).await.expect("A head");
    let mut feed = b.feed(None).await;
    feed.ready(&scope, &initial).await;
    let event = a.write("share", "one").await;
    assert_successor(&scope, &initial, &event);
    feed.change(&event).await;
    feed.quiet().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn missed_revocation_survives_abrupt_host_loss() {
    let (scope, a, b) = cluster("failover").await;
    let first = a.write("share", "one").await;
    let mut original = a.feed(None).await;
    original.ready(&scope, revision(&first)).await;
    let before = a.list().await;
    assert_eq!(before.data, ["one"]);
    assert_eq!(before.fresh.scope.as_deref(), Some(scope.as_str()));
    assert!(
        before
            .fresh
            .tags
            .iter()
            .any(|tag| tag == "TodoTag/Shared/one")
    );
    let cursor = before.fresh.rev.expect("A watermark");
    assert_eq!(cursor, revision(&first));

    // Fault injection: stop BOTH delivery paths on A with the SSE socket still
    // open. No race between NOTIFY and the test killing the HTTP host. Use the
    // mutation receipt only as the test oracle, never as the reconnect cursor.
    a.log.shutdown();
    let committed = a.write("revoke", "one").await;
    drop(a);
    let end = timeout(WAIT, original.0.next())
        .await
        .expect("A must close the original SSE socket");
    assert!(
        end.is_none()
            || matches!(&end, Some(Err(EventStreamError::Transport(error))) if !error.is_timeout()),
        "A delivered data before disconnect: {end:?}"
    );
    assert_successor(&scope, &cursor, &committed);
    assert_eq!(committed.evict, ["TodoTag/Shared/one"]);

    let mut resumed = b.feed(Some(&cursor)).await;
    resumed.change(&committed).await;
    resumed.ready(&scope, revision(&committed)).await;
    let after = b.list().await;
    assert!(after.data.is_empty());
    assert_eq!(after.fresh.scope.as_deref(), Some(scope.as_str()));
    // No intervening writers, so the certified watermark must match exactly.
    assert_eq!(after.fresh.rev, committed.rev);
    let next = b.write("share", "two").await;
    assert_successor(&scope, revision(&committed), &next);
    resumed.change(&next).await;
    resumed.quiet().await;
    assert_eq!(
        b.log.since(&scope, &cursor).await.expect("B history"),
        ReplayResult::Events(vec![committed, next])
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn pruned_successor_forces_resync_on_b() {
    let (scope, a, b) = cluster("prune").await;
    let mut feed = a.feed(None).await;
    feed.ready(&scope, &a.log.head(&scope).await.expect("A head"))
        .await;
    let first = a.write("share", "one").await;
    feed.change(&first).await;
    drop(feed);
    a.write("revoke", "one").await;
    let last = a.write("share", "two").await;
    // Remove the cursor AND its successor, leaving a nonempty replay suffix.
    assert_eq!(
        a.log
            .prune_keeping_latest_per_scope(&scope, 1)
            .await
            .expect("prune"),
        2
    );
    let head = revision(&last);
    assert_eq!(
        b.log
            .since(&scope, revision(&first))
            .await
            .expect("pruned history"),
        ReplayResult::Resync { rev: head.into() }
    );
    let mut resumed = b.feed(Some(revision(&first))).await;
    resumed
        .expect(
            head,
            ChangeFeedEvent::Resync {
                scope,
                rev: head.into(),
            },
        )
        .await;
    resumed.quiet().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn rollback_neither_notifies_b_nor_consumes_a_revision() {
    let (scope, a, b) = cluster("rollback").await;
    let before = b.log.head(&scope).await.expect("B head");
    let mut feed = b.feed(None).await;
    feed.ready(&scope, &before).await;
    // Also inspect raw notifications. A spurious wake with no event row
    // would be invisible at the SSE layer. A separate barrier channel lets
    // us check through the rollback without depending on a quiet timeout.
    let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL to run PostgreSQL tests");
    let (probe, mut connection) = tokio_postgres::connect(&url, NoTls)
        .await
        .expect("notification probe");
    let watched = scope.clone();
    let observer = tokio::spawn(async move {
        while let Some(message) = poll_fn(|cx| connection.poll_message(cx)).await {
            if let AsyncMessage::Notification(n) = message.expect("probe connection") {
                if n.channel() == "rspc_rollback_barrier" && n.payload() == watched {
                    return true;
                }
                if n.channel() == "rspc_changes"
                    && serde_json::from_str::<serde_json::Value>(n.payload())
                        .is_ok_and(|hint| hint["scope"] == watched)
                {
                    return false;
                }
            }
        }
        false
    });
    probe
        .batch_execute("LISTEN rspc_changes; LISTEN rspc_rollback_barrier")
        .await
        .expect("arm probe");

    let mut client = a.log.client().await.expect("A client");
    let tx = client.transaction().await.expect("begin");
    let change = PreparedChange {
        scope: scope.clone(),
        tags: vec!["RolledBack".into()],
        evict: vec!["RolledBack/Secret".into()],
    };
    let staged = a.log.record_in_tx(&tx, &change).await.expect("stage event");
    assert_eq!(b.log.head(&scope).await.expect("B head"), before);
    tx.rollback().await.expect("rollback");
    client
        .query_one("SELECT pg_notify('rspc_rollback_barrier', $1)", &[&scope])
        .await
        .expect("send barrier");
    assert!(
        timeout(WAIT, observer)
            .await
            .expect("notification barrier timed out")
            .expect("probe task"),
        "rollback leaked a NOTIFY or closed the probe"
    );
    drop(probe);
    assert_eq!(b.log.head(&scope).await.expect("B head"), before);
    assert_eq!(
        b.log.since(&scope, &before).await.expect("B history"),
        ReplayResult::Events(vec![])
    );
    feed.quiet().await;
    let next = a.write("share", "one").await;
    assert_successor(&scope, &before, &next);
    assert_eq!(staged.rev, next.rev);
    assert!(next.evict.is_empty());
    feed.change(&next).await;
    feed.quiet().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn mixed_local_and_remote_commits_reach_each_listener_once_in_order() {
    let (scope, a, b) = cluster("concurrent").await;
    let initial = b.log.head(&scope).await.expect("initial head");
    let mut feed = b.feed(None).await;
    feed.ready(&scope, &initial).await;
    // The core feed also deduplicates. Observe the underlying callback so it
    // cannot mask duplicate local and LISTEN delivery by this implementation.
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let _guard = b
        .log
        .subscribe(&scope, Arc::new(move |event| send.send(event).is_ok()));
    let writes = (0..12).map(|i| {
        let host = if i % 2 == 0 { &a } else { &b };
        async move { host.write("share", &format!("todo-{i}")).await }
    });
    let mut committed = futures_util::future::join_all(writes).await;
    committed.sort_by_key(|event| Revision::parse(revision(event)).expect("valid receipt").seq);

    let mut cursor = initial.as_str();
    for event in &committed {
        assert_successor(&scope, cursor, event);
        feed.change(event).await;
        assert_eq!(
            timeout(WAIT, received.recv())
                .await
                .expect("callback timeout")
                .as_ref(),
            Some(event)
        );
        cursor = revision(event);
    }
    feed.quiet().await;
    assert!(matches!(
        received.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}
