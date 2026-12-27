#![cfg(feature = "upload")]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::Request,
};
use futures_util::{StreamExt, stream};
use rspc::{Deps, Freshness, FreshnessScope, Tag, freshness::change_feed};
use rspc_axum::{
    HttpContext,
    upload::{self, Config, Error, Stage},
};
use rspc_procedure::CallContext;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::ServiceExt;

const HEAD: &str = "--abc\r\nContent-Disposition: form-data; name=\"meta\"\r\n\r\n42\r\n--abc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x\"\r\n\r\n";
const END: &str = "\r\n--abc--\r\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PanicAt {
    Authenticate,
    Begin,
    Write,
    Commit,
}

#[derive(Default)]
struct Log {
    writes: AtomicUsize,
    commits: AtomicUsize,
    discarded: AtomicUsize,
    writing: Notify,
    block: bool,
    fail_write: bool,
    stall_commit: bool,
    panic_at: Option<PanicAt>,
}

struct Pending {
    log: Arc<Log>,
    data: Option<Vec<u8>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.data.is_some() {
            self.log.discarded.fetch_add(1, SeqCst);
        }
    }
}

impl Stage for Pending {
    type Output = Vec<u8>;
    type Error = ();

    async fn write(&mut self, bytes: Bytes) -> Result<(), Error<Self::Error>> {
        self.log.writes.fetch_add(1, SeqCst);
        self.log.writing.notify_one();
        assert_ne!(self.log.panic_at, Some(PanicAt::Write));
        if self.log.block {
            std::future::pending::<()>().await;
        }
        if self.log.fail_write {
            return Err(Error::internal(io::Error::other("private storage details")));
        }
        self.data.as_mut().unwrap().extend_from_slice(&bytes);
        Ok(())
    }

    async fn commit(mut self, _: Deps) -> Result<Vec<u8>, Error<Self::Error>> {
        assert_ne!(self.log.panic_at, Some(PanicAt::Commit));
        if self.log.stall_commit {
            std::future::pending::<()>().await;
        }
        self.log.commits.fetch_add(1, SeqCst);
        Ok(self.data.take().unwrap())
    }
}

struct BearerToken(String);
impl CallContext for BearerToken {
    const KEY: &'static str = "auth";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

fn app(log: &Arc<Log>, config: Config) -> Router {
    let log = log.clone();
    let mapping = HttpContext::new()
        .include_context::<BearerToken>()
        .bearer::<BearerToken>()
        .build_mapping()
        .unwrap();
    Router::new().route(
        "/",
        upload::route_with(
            config,
            mapping,
            move |token: BearerToken, _headers| {
                assert_ne!(log.panic_at, Some(PanicAt::Authenticate));
                let log = log.clone();
                async move {
                    assert_eq!(token.0, "test");
                    Ok::<_, std::convert::Infallible>(log)
                }
            },
            |log, id: u32| async move {
                assert_eq!(id, 42);
                assert_ne!(log.panic_at, Some(PanicAt::Begin));
                Ok(Pending {
                    log,
                    data: Some(vec![]),
                })
            },
        ),
    )
}

fn request(body: impl Into<Body>) -> Request<Body> {
    Request::post("/")
        .header("content-type", "multipart/form-data; boundary=abc")
        .header("authorization", "Bearer test")
        .header("x-rspc-upload", "1")
        .body(body.into())
        .unwrap()
}

async fn send(router: &Router, req: Request<Body>, status: u16) -> Value {
    let response = router.clone().oneshot(req).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(actual, status, "{json}");
    json
}

fn single_permit_app(log: &Arc<Log>) -> Router {
    app(
        log,
        Config {
            concurrency: 1,
            ..Config::default()
        },
    )
}

#[tokio::test]
async fn callback_panics_return_fixed_internal_and_drop_unpublished_stages() {
    for at in [
        PanicAt::Authenticate,
        PanicAt::Begin,
        PanicAt::Write,
        PanicAt::Commit,
    ] {
        let log = Arc::new(Log {
            panic_at: Some(at),
            ..Log::default()
        });
        let router = single_permit_app(&log);
        // A second request also reaches the callback only if the permit was released.
        for attempt in 1..=2 {
            let reply = send(&router, request(format!("{HEAD}bytes{END}")), 500).await;
            assert_eq!(
                reply,
                json!({"type":"failure","code":"Internal","message":"internal server error"})
            );
            assert_eq!(log.commits.load(SeqCst), 0);
            assert_eq!(
                log.discarded.load(SeqCst),
                if at >= PanicAt::Write { attempt } else { 0 }
            );
        }
    }
}

#[tokio::test]
async fn rejects_headers_and_auth_before_reading_any_bytes() {
    let router = app(&Arc::default(), Config::default());
    for (name, status) in [
        ("authorization", 401),
        ("x-rspc-upload", 403),
        ("origin", 403),
        ("content-type", 415),
    ] {
        let mut req = request(Body::from_stream(stream::poll_fn(
            |_| -> std::task::Poll<Option<io::Result<Bytes>>> { panic!("polled body") },
        )));
        req.headers_mut().remove(name);
        if name == "origin" {
            req.headers_mut()
                .insert(name, "https://other.example".parse().unwrap());
        }
        assert_eq!(send(&router, req, status).await["type"], "failure");
    }
}

#[tokio::test]
async fn binary_is_streamed_across_arbitrary_frame_boundaries() {
    let log = Arc::default();
    let router = app(
        &log,
        Config {
            origin: Some("https://app.example".into()),
            ..Config::default()
        },
    );
    let data = [0, 0xff, 0xfe, 13, 10, 0x89, 80, 78, 71].repeat(500);
    let wire = [HEAD.as_bytes(), &data, END.as_bytes()].concat();
    let body = Body::from_stream(stream::iter(
        wire.into_iter().map(|b| Ok::<_, io::Error>(vec![b])),
    ));
    let mut req = request(body);
    req.headers_mut()
        .insert("origin", "https://app.example".parse().unwrap());
    assert_eq!(
        send(&router, req, 200).await,
        json!({"type":"ok","data":data})
    );
    assert!(log.writes.load(SeqCst) > 1);
    assert_eq!(log.commits.load(SeqCst), 1);
    assert_eq!(log.discarded.load(SeqCst), 0);
}

#[tokio::test]
async fn metadata_and_file_shape_are_validated_before_staging() {
    let log = Arc::default();
    let router = app(&log, Config::default());
    for head in [
        HEAD.replace("42", "null"),
        HEAD.replace("form-data", "attachment"),
        HEAD.replace("42", "{"),
        HEAD.replace("meta", "file"),
        HEAD.replace("file\"", "meta\""),
        HEAD.replace("; filename=\"x\"", ""),
    ] {
        send(&router, request(format!("{head}x{END}")), 400).await;
    }
    let router = app(
        &log,
        Config {
            metadata_bytes: 1,
            ..Config::default()
        },
    );
    send(&router, request(format!("{HEAD}x{END}")), 413).await;
    assert_eq!(log.discarded.load(SeqCst) + log.commits.load(SeqCst), 0);
}

fn split(last: io::Result<Bytes>) -> Body {
    Body::from_stream(stream::iter([
        Ok(Bytes::from(format!("{HEAD}already staged"))),
        last,
    ]))
}

#[tokio::test]
async fn invalid_end_or_limits_rollback_even_after_staging() {
    let log = Arc::default();
    let router = app(&log, Config::default());
    for tail in [
        Ok(Bytes::from(format!(
            "\r\n--abc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"extra\"\r\n\r\nx{END}"
        ))),
        Ok(Bytes::from_static(b"\r\n--abc\r\nbroken")),
        Ok(Bytes::from_static(b"\r\n--abc--oops")),
        Err(io::Error::other("connection reset")),
    ] {
        send(&router, request(split(tail)), 400).await;
    }
    for config in [
        Config {
            file_bytes: 14,
            ..Config::default()
        },
        Config {
            total_bytes: HEAD.len() + 14,
            ..Config::default()
        },
    ] {
        let router = app(&log, config);
        send(
            &router,
            request(split(Ok(Bytes::from(format!("x{END}"))))),
            413,
        )
        .await;
    }
    assert!(log.writes.load(SeqCst) >= 6);
    assert_eq!(log.discarded.load(SeqCst), 6);
    assert_eq!(log.commits.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn clean_http_eof_is_required_and_cancellation_releases_the_permit() {
    let log = Arc::default();
    let router = single_permit_app(&log);
    let stalled = || {
        request(Body::from_stream(
            stream::iter([Ok::<_, io::Error>(format!("{HEAD}partial{END}"))])
                .chain(stream::pending()),
        ))
    };
    let task = tokio::spawn(router.clone().oneshot(stalled()));
    log.writing.notified().await;
    send(&router, request(""), 503).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    send(&router, stalled(), 504).await;
    assert_eq!(log.discarded.load(SeqCst), 2);
    assert_eq!(log.commits.load(SeqCst), 0);
    send(&router, request(format!("{HEAD}done{END}")), 200).await;
}

#[tokio::test(start_paused = true)]
async fn slow_storage_applies_backpressure_and_times_out() {
    let log = Arc::new(Log {
        block: true,
        ..Log::default()
    });
    let router = app(&log, Config::default());
    let first = stream::iter([Ok::<_, io::Error>(format!("{HEAD}{}", "x".repeat(4096)))]);
    let body =
        Body::from_stream(first.chain(stream::poll_fn(|_| panic!("read past blocked write"))));
    send(&router, request(body), 504).await;
    assert_eq!(log.discarded.load(SeqCst), 1);
    assert_eq!(log.commits.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn failed_write_and_timed_out_commit_discard_the_stage() {
    for (failure, status) in [
        (
            Log {
                fail_write: true,
                ..Log::default()
            },
            500,
        ),
        (
            Log {
                stall_commit: true,
                ..Log::default()
            },
            504,
        ),
    ] {
        let log = Arc::new(failure);
        let router = app(&log, Config::default());
        let reply = send(&router, request(format!("{HEAD}bytes{END}")), status).await;
        assert!(!reply.to_string().contains("private storage details"));
        assert_eq!(log.discarded.load(SeqCst), 1);
        assert_eq!(log.commits.load(SeqCst), 0);
    }
}

#[derive(Tag)]
enum PhotoTag {
    Album(u32),
    Recent,
}

/// Publishes to the album `42`, then fails if asked to.
struct Photo {
    log: rspc::freshness::SharedChangeLog,
    outcome: &'static str,
}

impl Stage for Photo {
    type Output = String;
    type Error = String;

    async fn write(&mut self, bytes: Bytes) -> Result<(), Error<String>> {
        self.outcome = match &bytes[..] {
            b"ok" => "ok",
            b"committed" => "committed",
            _ => "rejected",
        };
        Ok(())
    }

    async fn commit(self, deps: Deps) -> Result<String, Error<String>> {
        use rspc::freshness::ChangeLog;
        deps.write(PhotoTag::Album(42));
        if self.outcome == "rejected" {
            return Err(Error::public("rejected".into()));
        }
        if self.outcome == "committed" {
            // The transaction is over when thumbnailing fails.
            let scope = deps.scope().unwrap().to_owned();
            let event = self
                .log
                .record(&scope, vec!["PhotoTag/Album/42".into()], vec![])
                .await;
            deps.mark_committed(event.unwrap().unwrap());
            return Err(Error::public("no thumbnail".into()));
        }
        Ok("photo".into())
    }
}

#[tokio::test]
async fn uploads_send_the_receipts_of_a_mutation_and_reach_the_change_feed() {
    let log = rspc::freshness::SharedChangeLog::new(rspc::freshness::InMemoryChangeLog::new());
    let (procedures, _) = rspc::Router::<()>::new()
        .freshness(Freshness::with_changelog(log.clone()))
        .freshness_scope(|()| FreshnessScope::new("user:7").ok())
        .procedure("changes", change_feed())
        .build()
        .unwrap();
    let routes = rspc_axum::HttpRoutes::from(procedures);
    let photos = upload::operation::<u32, String, String>("/photos", Config::default())
        .writes([PhotoTag::Recent]);
    let app = photos.mount_scoped(
        rspc_axum::Endpoint::new(routes.clone(), |()| ()).mount("/rpc"),
        &routes,
        |user: &u32| FreshnessScope::new(format!("user:{user}")).ok(),
        |(), _| async { Ok::<_, std::convert::Infallible>(7u32) },
        move |_, _: u32| {
            let log = log.clone();
            async move { Ok(Photo { log, outcome: "" }) }
        },
    );
    let post = |body: &str| {
        let mut req = request(format!("{HEAD}{body}{END}"));
        *req.uri_mut() = "/photos".parse().unwrap();
        req
    };
    let feed = Request::get("/rpc/changes").body(Body::empty()).unwrap();
    let mut feed = app
        .clone()
        .oneshot(feed)
        .await
        .unwrap()
        .into_body()
        .into_data_stream();
    let mut next = async || {
        let bytes = feed.next().await.unwrap().unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let data = text.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
        serde_json::from_str::<Value>(data).unwrap()["data"].take()
    };
    assert_eq!(next().await["type"], "ready");

    let reply = send(&app, post("ok"), 200).await;
    assert_eq!(reply["data"], "photo");
    let change = &reply["change"];
    assert_eq!(change["scope"], "user:7");
    assert_eq!(
        change["tags"],
        json!(["PhotoTag/Album/42", "PhotoTag/Recent"])
    );
    assert_eq!(&next().await["event"], change);

    // Nothing was published, so there is nothing to invalidate.
    let reply = send(&app, post("nope"), 422).await;
    assert_eq!(reply, json!({"type": "error", "error": "rejected"}));

    // Published, then failed: the error still says what changed.
    let reply = send(&app, post("committed"), 422).await;
    assert_eq!(reply["error"], "no thumbnail");
    assert_eq!(reply["change"]["tags"], json!(["PhotoTag/Album/42"]));
    assert_eq!(next().await["event"], reply["change"]);
}

#[tokio::test]
async fn an_upload_outside_any_router_still_names_what_it_changed() {
    let photos = upload::operation::<u32, Vec<u8>, ()>("/photos", Config::default())
        .writes([PhotoTag::Recent])
        .evicts([PhotoTag::Album(42)]);
    let app = photos.mount(
        Router::new(),
        |(), _| async { Ok::<_, std::convert::Infallible>(()) },
        |(), _| async {
            Ok(Pending {
                log: Arc::default(),
                data: Some(vec![]),
            })
        },
    );
    let mut req = request(format!("{HEAD}x{END}"));
    *req.uri_mut() = "/photos".parse().unwrap();
    assert_eq!(
        send(&app, req, 200).await["change"],
        json!({"tags": ["PhotoTag/Recent"], "evict": ["PhotoTag/Album/42"]})
    );
}

/// Both sides opt in to inline reads, as for a mutation: the route with `mount_single_flight`, the
/// client with a `refresh` part. Each read runs as the uploader, through its own middleware.
#[tokio::test]
async fn an_upload_answers_refresh_offers_in_its_reply() {
    #[derive(Clone)]
    struct App {
        user: String,
        photos: Arc<AtomicUsize>,
    }
    struct AdminKey;
    impl CallContext for AdminKey {
        const KEY: &'static str = "adminKey";
        const SENSITIVE: bool = false;
        fn parse(_: &str) -> Result<Self, &'static str> {
            Ok(Self)
        }
    }
    async fn count(app: App) -> Result<String, String> {
        Ok(format!("{} for {}", app.photos.load(SeqCst), app.user))
    }
    async fn admin(_: App) -> Result<&'static str, String> {
        Ok("secret")
    }
    struct Add(Arc<AtomicUsize>);
    impl Stage for Add {
        type Output = &'static str;
        type Error = String;
        async fn write(&mut self, _: Bytes) -> Result<(), Error<String>> {
            Ok(())
        }
        async fn commit(self, deps: Deps) -> Result<&'static str, Error<String>> {
            if self.0.fetch_add(1, SeqCst) == 2 {
                deps.skip_single_flight();
            }
            Ok("stored")
        }
    }

    let authed = rspc::Router::<App>::new()
        .then(|app: App, token: BearerToken| async move {
            if token.0 == "test" {
                Ok::<_, String>(App {
                    user: format!("bearer:{}", token.0),
                    ..app
                })
            } else {
                Err("unauthorized".into())
            }
        })
        .procedure("count", rspc::query(count).reads([PhotoTag::Recent]))
        .nest(
            "restricted",
            rspc::Router::<App>::new()
                .then(|app: App| async move {
                    if app.user == "bearer:admin" {
                        Ok::<_, String>(app)
                    } else {
                        Err("admins only".into())
                    }
                })
                .procedure("admin", rspc::query(admin).reads([PhotoTag::Recent])),
        );
    async fn extra_context(_: App) -> Result<&'static str, String> {
        Ok("extra")
    }
    let (procedures, _) = rspc::Router::<App>::new()
        .freshness(Freshness::in_memory())
        .freshness_scope(|app: &App| FreshnessScope::new(format!("user:{}", app.user)).ok())
        .single_flight(true)
        .merge(authed)
        .procedure(
            "extraContext",
            rspc::query(extra_context)
                .with(rspc::middleware::Layer::map(
                    |app: App, _: AdminKey| async move { Ok::<_, String>(app) },
                ))
                .reads([PhotoTag::Recent]),
        )
        .build()
        .unwrap();
    let routes = HttpContext::new()
        .bearer::<BearerToken>()
        .bind(procedures)
        .unwrap();
    let photos = Arc::new(AtomicUsize::new(0));
    let (stage, root) = (photos.clone(), photos.clone());
    let app = upload::operation::<u32, &'static str, String>("/photos", Config::default())
        .context::<BearerToken, std::convert::Infallible>()
        .writes([PhotoTag::Recent])
        .single_flight(rspc_axum::SingleFlight::new().max_reads(4))
        .mount_single_flight(
            Router::new(),
            &routes,
            |user: &String| FreshnessScope::new(format!("user:{user}")).ok(),
            move |user| App {
                user: user.clone(),
                photos: root.clone(),
            },
            |token: BearerToken, _| async move {
                assert_eq!(token.0, "test");
                Ok::<_, std::convert::Infallible>(format!("bearer:{}", token.0))
            },
            move |_, _: u32| {
                let photos = stage.clone();
                async move { Ok(Add(photos)) }
            },
        );
    let post = |refresh: Option<Value>| {
        let part = refresh.map_or_else(String::new, |refresh| {
            format!(
                "Content-Disposition: form-data; name=\"refresh\"\r\n\r\n{refresh}\r\n--abc\r\n"
            )
        });
        let (meta, file) = HEAD.rsplit_once("--abc\r\n").unwrap();
        let mut req = request(format!("{meta}--abc\r\n{part}{file}bytes{END}"));
        *req.uri_mut() = "/photos".parse().unwrap();
        req
    };
    let offers = json!({"refresh": [
        {"path": ["count"], "input": null},
        {"path": ["restricted", "admin"], "input": null},
        {"path": ["extraContext"], "input": null},
    ]});

    let reply = send(&app, post(Some(offers.clone())), 200).await;
    assert_eq!(reply["data"], "stored");
    let [slot] = reply["refreshed"].as_array().unwrap().as_slice() else {
        panic!("middleware-denied and context-mismatched reads must be left out: {reply}");
    };
    assert_eq!(
        (&slot["index"], &slot["data"]),
        (&json!(0), &json!("1 for bearer:test"))
    );
    assert_eq!(slot["fresh"]["rev"], reply["change"]["rev"]);

    // No offers, no reads. A handler can refuse them, and malformed offers are a client bug that
    // is rejected before anything is stored.
    assert!(send(&app, post(None), 200).await.get("refreshed").is_none());
    let refused = send(&app, post(Some(offers)), 200).await;
    assert!(refused.get("refreshed").is_none() && refused.get("change").is_some());
    for malformed in [
        json!({"nope": 1}),
        json!({"refresh": false}),
        json!({"refresh": {}}),
        json!({"refresh": [], "maxReads": null}),
        json!({"refresh": [], "timeoutMs": null}),
    ] {
        send(&app, post(Some(malformed)), 400).await;
    }
    assert_eq!(photos.load(SeqCst), 3);
}
