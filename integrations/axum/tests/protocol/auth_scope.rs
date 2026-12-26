use super::*;
use rspc::{
    Deps, Freshness, FreshnessScope, LastEventId, RouterBuildError, Tracked,
    freshness::{InMemoryChangeLog, change_feed},
    middleware::Layer,
};

#[derive(Type, Serialize)]
enum AuthError {
    Unauthorized,
}

impl Error for AuthError {
    fn http_status(&self) -> u16 {
        401
    }
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

struct User(u32);
struct OrgUser {
    user: User,
    org_id: &'static str,
}

async fn login(calls: Arc<AtomicUsize>, token: Option<AuthHeader>) -> Result<User, AuthError> {
    calls.fetch_add(1, Ordering::SeqCst);
    match token.as_ref().map(|t| t.0.as_str()) {
        Some("alice") => Ok(User(7)),
        Some("bob") => Ok(User(8)),
        _ => Err(AuthError::Unauthorized),
    }
}

async fn require_org(user: User) -> Result<OrgUser, AuthError> {
    Ok(OrgUser {
        user,
        org_id: "acme",
    })
}

fn user_scope(user: &User) -> Option<FreshnessScope> {
    FreshnessScope::new(format!("user:{}", user.0)).ok()
}

fn org_scope(ctx: &OrgUser) -> Option<FreshnessScope> {
    FreshnessScope::new(format!("org:{}", ctx.org_id)).ok()
}

fn authed(log: &Arc<InMemoryChangeLog>) -> Router<Arc<AtomicUsize>, User> {
    Router::new()
        .freshness(Freshness::with_changelog(log.clone()))
        .then(login)
        .freshness_scope(user_scope)
}

#[tokio::test]
async fn authenticate_before_typed_input_but_after_http_framing() {
    static DECODES: AtomicUsize = AtomicUsize::new(0);

    #[derive(Type, Deserialize)]
    struct Fields {
        query: String,
        limit: usize,
        offset: usize,
    }
    #[derive(Type)]
    struct Search(Fields);
    impl<'de> Deserialize<'de> for Search {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            DECODES.fetch_add(1, Ordering::SeqCst);
            Fields::deserialize(de).map(Self)
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(InMemoryChangeLog::new());
    let (procedures, _) = authed(&log)
        .then(|| Layer::<User>::around(|ctx, _, _, next| async move { Ok(next.exec(ctx).await?) }))
        .query(
            "internal.users.search-v0",
            |_: User, Search(fields): Search| async move {
                Ok::<_, String>((fields.query, fields.limit, fields.offset))
            },
        )
        .mutation("write", |_: User, _: Search| async { Ok::<_, String>(()) })
        .subscription("events", |_: User, _: Search| async {
            Ok::<_, String>(stream::empty::<Result<(), String>>())
        })
        .build()
        .unwrap();
    let root = calls.clone();
    let routes = HttpContext::new()
        .bearer::<AuthHeader>()
        .bind(procedures)
        .unwrap();
    let addr = serve(
        Endpoint::new(routes, move |()| root.clone())
            .body_limit(128)
            .mount("/rspc"),
    )
    .await;

    // Invalid wire framing never reaches application middleware.
    for (line, status) in [
        ("GET /rspc/internal.users.search-v0?input=%7B", 400),
        ("GET /rspc/write", 405),
        ("POST /rspc/write", 415),
    ] {
        assert_eq!(request(addr, line).await.status, status, "{line}");
    }
    let oversized = json!("x".repeat(130)).to_string();
    assert_eq!(post_json(addr, "/rspc/write", &oversized).await.status, 413);
    for body in [r#"{"input":0,"input":1}"#, r#"{"input":null,"refresh":{}}"#] {
        assert_eq!(post_envelope(addr, "/rspc/write", body).await.status, 400);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let missing = "internal.users.search-v0?input=%7B%22query%22%3A%22test%22%2C%22limit%22%3A5%7D";
    for denied in [
        request(addr, &format!("GET /rspc/{missing}")).await,
        get_as(addr, "internal.users.search-v0?input=false", "expired").await,
        request(addr, "GET /rspc/events?input=false").await,
        post_json(addr, "/rspc/write", "false").await,
    ] {
        assert_eq!(denied.status, 401);
        assert_eq!(
            denied.json(),
            json!({"type":"middleware_error","error":"Unauthorized"})
        );
    }
    assert_eq!(DECODES.load(Ordering::SeqCst), 0);
    assert_eq!(log.active_scope_count(), 0);

    // Keep Serde's original byte offsets, including whitespace in the raw input.
    for (path, column) in [
        (missing.to_owned(), 26),
        (missing.replace("%2C", "%2C%20"), 27),
    ] {
        let invalid = get_as(addr, &path, "alice").await;
        assert_eq!(invalid.status, 400);
        assert_eq!(
            invalid.json(),
            json!({
                "type":"failure","code":"BadInput",
                "message":format!("missing field `offset` at line 1 column {column}")
            })
        );
    }
    let invalid_sub = get_as(addr, "events?input=false", "alice").await;
    assert_eq!(invalid_sub.status, 400);
    assert_eq!(invalid_sub.header("content-type"), Some("application/json"));
    assert_eq!(invalid_sub.json()["code"], "BadInput");
    assert_eq!(DECODES.load(Ordering::SeqCst), 3);
    assert_eq!(log.active_scope_count(), 0);
}

#[derive(rspc::Tag)]
enum ItemTag {
    List,
}

#[test]
fn change_feed_requires_a_change_log_and_scope() {
    let plain = Router::<()>::new()
        .procedure("changes", change_feed())
        .build();
    assert!(matches!(
        plain,
        Err(errs) if errs.iter().any(|e| matches!(e, RouterBuildError::MissingChangeLog { .. }))
    ));

    let stateless = Router::<()>::new()
        .freshness(Freshness::stateless())
        .freshness_scope(|_| Some(FreshnessScope::shared()))
        .procedure("changes", change_feed())
        .build();
    assert!(matches!(
        stateless,
        Err(errs) if errs.iter().any(|e| matches!(e, RouterBuildError::MissingChangeLog { .. }))
    ));

    let unscoped = Router::<()>::new()
        .freshness(Freshness::in_memory())
        .procedure("changes", change_feed())
        .build();
    assert!(matches!(
        unscoped,
        Err(errs) if errs.iter().any(|e| matches!(e, RouterBuildError::MissingFreshnessScope { .. }))
    ));
}

#[tokio::test]
async fn header_auth_scopes_live_feed_and_each_inline_page() {
    let log = Arc::new(InMemoryChangeLog::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (procedures, _) = authed(&log)
        .single_flight(true)
        .procedure("changes", change_feed())
        .procedure(
            "read",
            rspc::query(|user: User, deps: Deps| async move {
                assert_eq!(
                    deps.scope(),
                    user_scope(&user).as_ref().map(FreshnessScope::as_str)
                );
                Ok::<_, String>(user.0)
            })
            .reads([ItemTag::List]),
        )
        .procedure(
            "page",
            rspc::query(
                |user: User, cursor: usize| async move { Ok::<_, String>((user.0, cursor)) },
            )
            .reads([ItemTag::List])
            .next_page(|cursor, _| Some(cursor + 1)),
        )
        .mutation("write", |user: User, deps: Deps| async move {
            assert_eq!(
                deps.scope(),
                user_scope(&user).as_ref().map(FreshnessScope::as_str)
            );
            deps.write(ItemTag::List);
            assert!(deps.pending_change().is_none());
            Ok::<_, String>(())
        })
        .build()
        .unwrap();

    let root = calls.clone();
    let routes = HttpContext::new()
        .bearer::<AuthHeader>()
        .bind(procedures)
        .unwrap();
    let (app, shutdown) = Endpoint::new(routes, move |()| root.clone())
        .keep_alive(Duration::from_secs(10))
        .single_flight(SingleFlight::new().timeout(Duration::from_secs(2)))
        .mount_with_shutdown("/rspc");
    let addr = serve(app).await;

    let denied = request(addr, "GET /rspc/changes?scope=user:7").await;
    assert_eq!(denied.status, 401);
    assert_eq!(
        denied.json(),
        json!({"type":"middleware_error","error":"Unauthorized"})
    );
    let duplicate = get_as(addr, "changes", "alice\r\nAuthorization: Bearer bob").await;
    assert_eq!(duplicate.status, 400);
    assert_eq!(log.active_scope_count(), 0);

    let before = get_as(addr, "read", "alice").await.json();
    assert_eq!(before["fresh"]["scope"], "user:7");
    let mut feed = open_raw(addr, &bearer_get("changes", "alice")).await;
    let mut bytes = vec![];
    let mut wait_for = async |needle: &str| {
        while !String::from_utf8_lossy(&bytes).contains(needle) {
            assert_ne!(feed.read_buf(&mut bytes).await.unwrap(), 0);
        }
    };
    let deadline = Duration::from_secs(2);
    tokio::time::timeout(deadline, wait_for(r#""type":"ready""#))
        .await
        .unwrap();
    log.record_sync("user:8", vec!["BobOnly".into()], vec![])
        .unwrap();

    let body = r#"{"input":null,"refresh":[{"path":["read"],"input":null},{"path":["page"],"input":1,"pages":2}]}"#;
    let count = calls.load(Ordering::SeqCst);
    let response =
        post_with_headers(addr, "/rspc/write", body, "Authorization: Bearer alice\r\n").await;
    assert_eq!(response.status, 200);
    let result = response.json();
    assert_eq!(calls.load(Ordering::SeqCst) - count, 4, "{result}");
    assert_eq!(result["change"]["scope"], "user:7");
    assert_eq!(result["change"]["from"], before["fresh"]["rev"]);
    assert_eq!(result["change"]["rev"], log.head_sync("user:7"));
    let slots = result["refreshed"].as_array().unwrap();
    assert_eq!(slots.len(), 2);
    for slot in slots {
        assert_eq!(slot["fresh"]["scope"], "user:7");
        assert_eq!(slot["fresh"]["rev"], result["change"]["rev"]);
        match slot["index"].as_u64().unwrap() {
            0 => assert_eq!(slot["data"], 7),
            1 => {
                assert_eq!(slot["pages"][0]["data"], json!([7, 1]));
                assert_eq!(slot["pages"][1]["data"], json!([7, 2]));
            }
            _ => panic!("unexpected slot"),
        }
    }
    tokio::time::timeout(deadline, wait_for(r#""type":"change""#))
        .await
        .unwrap();
    shutdown.begin_shutdown();
    tokio::time::timeout(deadline, feed.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    let stream = parse_raw_http(&bytes);
    assert_eq!(stream.status, 200);
    assert_eq!(
        stream.header("cache-control"),
        Some("private, no-store, no-transform")
    );
    assert_eq!(stream.header("vary"), Some("authorization, Last-Event-ID"));
    let text = String::from_utf8(stream.body).unwrap();
    let frames: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|json| serde_json::from_str(json).unwrap())
        .collect();
    assert_eq!(
        frames,
        [
            json!({"type":"ok","data":{"type":"ready","scope":"user:7","rev":before["fresh"]["rev"]}}),
            json!({"type":"ok","data":{"type":"change","event":result["change"].clone()}}),
            json!({"type":"failure","code":"Unavailable","message":"service unavailable"}),
        ]
    );
}

#[tokio::test]
async fn stateless_single_flight_rejects_cross_scope_refreshes_and_resumable_auth_runs_before_decode()
 {
    let calls = Arc::new(AtomicUsize::new(0));
    let user_scope_calls = Arc::new(AtomicUsize::new(0));
    let u_calls = Arc::clone(&user_scope_calls);
    let authed_base = move || {
        let u_calls = Arc::clone(&u_calls);
        Router::<Arc<AtomicUsize>>::new()
            .then(login)
            .freshness_scope(move |u: &User| {
                u_calls.fetch_add(1, Ordering::SeqCst);
                user_scope(u)
            })
    };
    let org_router = authed_base()
        .then(require_org)
        .freshness_scope(org_scope)
        .single_flight(true)
        .procedure(
            "read",
            rspc::query(|ctx: OrgUser| async move { Ok::<_, String>(ctx.user.0) })
                .reads([ItemTag::List]),
        );
    let me_router = authed_base()
        .single_flight(true)
        .procedure(
            "read",
            rspc::query(|user: User| async move { Ok::<_, String>(user.0) }).reads([ItemTag::List]),
        )
        .procedure(
            "write",
            rspc::mutation(|_: User| async { Ok::<_, String>(()) }).writes([ItemTag::List]),
        )
        .subscription(
            "stream",
            |user: User, _id: u32, last: LastEventId| async move {
                let first = format!("{}:{}", user.0, last.get().unwrap_or("start"));
                Ok::<_, String>(stream::iter([Ok(Tracked::new("e1", first))]))
            },
        );

    let (procedures, _) = Router::<Arc<AtomicUsize>>::new()
        .freshness(Freshness::stateless())
        .freshness_scope(|_| None)
        .nest("me", me_router)
        .nest("org", org_router)
        .build()
        .unwrap();
    let root = calls.clone();
    let routes = HttpContext::new()
        .bearer::<AuthHeader>()
        .bind(procedures)
        .unwrap();
    let addr = serve(
        Endpoint::new(routes, move |()| root.clone())
            .single_flight(SingleFlight::new().timeout(Duration::from_secs(2)))
            .mount("/rspc"),
    )
    .await;

    // org.read refines user_scope -> org_scope; outer user_scope extractor never runs!
    let org_res = get_as(addr, "org.read", "alice").await;
    assert_eq!(org_res.status, 200);
    assert_eq!(org_res.json()["fresh"]["scope"], "org:acme");
    assert_eq!(user_scope_calls.load(Ordering::SeqCst), 0);

    // Stateless mutation in `user:7` must include `me.read` (`user:7`) and skip `org.read` (`org:acme`).
    let body = r#"{"input":null,"refresh":[{"path":["me","read"],"input":null},{"path":["org","read"],"input":null}]}"#;
    let res = post_with_headers(
        addr,
        "/rspc/me.write",
        body,
        "Authorization: Bearer alice\r\n",
    )
    .await;
    assert_eq!(res.status, 200);
    let json = res.json();
    assert_eq!(json["change"]["scope"], "user:7");
    let slots = json["refreshed"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["index"], 0);
    assert_eq!(slots[0]["fresh"]["scope"], "user:7");

    // Resumable subscription: invalid Last-Event-ID fails 400 before auth; unauthenticated bad input fails 401 before decode.
    let before_calls = calls.load(Ordering::SeqCst);
    let bad_id = send_raw(
        addr,
        "GET /rspc/me.stream?input=false HTTP/1.1\r\nHost: localhost\r\nLast-Event-ID: bad id\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(bad_id.status, 400);
    assert_eq!(bad_id.json()["code"], "BadInput");
    assert_eq!(calls.load(Ordering::SeqCst), before_calls);

    let denied = send_raw(
        addr,
        "GET /rspc/me.stream?input=false HTTP/1.1\r\nHost: localhost\r\nLast-Event-ID: e0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(denied.status, 401);
    assert_eq!(denied.header("content-type"), Some("application/json"));

    let bad_input = get_as(addr, "me.stream?input=false", "alice").await;
    assert_eq!(bad_input.status, 400);
    assert_eq!(bad_input.json()["code"], "BadInput");

    let ok_stream = send_raw(
        addr,
        "GET /rspc/me.stream?input=1 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer alice\r\nLast-Event-ID: e0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(ok_stream.status, 200);
    assert!(String::from_utf8_lossy(&ok_stream.body).contains("7:e0"));
}
