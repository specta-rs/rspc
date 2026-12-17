use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures_util::stream;
use rspc::{
    ContextHeader, ContextHeaderError, Error, Procedure, ProcedureError, ResolverError, Router,
    RouterBuildError, TestCaller, TestError,
    middleware::{DownstreamErrorKind, Layer, LayerError},
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthToken(String);

impl ContextHeader for AuthToken {
    const KEY: &'static str = "auth";
    const HEADER: &'static str = "authorization";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        let Some(token) = raw.strip_prefix("Bearer ") else {
            return Err(ContextHeaderError::unauthorized("expected Bearer token"));
        };
        if token.is_empty() {
            return Err(ContextHeaderError::unauthorized("empty Bearer token"));
        }
        Ok(Self(token.to_string()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TenantHeader(String);

impl ContextHeader for TenantHeader {
    const KEY: &'static str = "tenant";
    const HEADER: &'static str = "x-tenant-id";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        if raw.starts_with("org_") {
            Ok(Self(raw.to_string()))
        } else {
            Err(ContextHeaderError::bad_request(
                "tenant id must start with org_",
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code")]
enum AuthError {
    Expired,
    Forbidden,
    InternalMisconfig,
}

impl Error for AuthError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        match self {
            Self::Expired => 401,
            Self::Forbidden => 403,
            Self::InternalMisconfig => 500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
struct RateLimitError {
    retry_after_secs: u32,
    #[serde(skip_serializing)]
    internal_bucket: String,
}

impl Error for RateLimitError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        429
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code")]
enum DomainError {
    NotFound,
}

impl Error for DomainError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

#[derive(Clone, Default)]
struct BaseCtx {
    tag: &'static str,
}

#[derive(Clone)]
struct AuthedCtx {
    user: String,
    tenant: Option<String>,
    tag: &'static str,
}

async fn authenticate(base: BaseCtx, token: AuthToken) -> Result<AuthedCtx, AuthError> {
    match token.0.as_str() {
        "expired" => Err(AuthError::Expired),
        "forbidden" => Err(AuthError::Forbidden),
        user => Ok(AuthedCtx {
            user: user.to_string(),
            tenant: None,
            tag: base.tag,
        }),
    }
}

fn require_auth() -> Layer<BaseCtx, AuthedCtx, AuthToken, AuthError> {
    Layer::map(authenticate)
}

async fn tenant(mut ctx: AuthedCtx, header: Option<TenantHeader>) -> Result<AuthedCtx, Infallible> {
    ctx.tenant = header.map(|h| h.0);
    Ok(ctx)
}

fn optional_tenant() -> Layer<AuthedCtx, AuthedCtx, Option<TenantHeader>, Infallible> {
    Layer::map(tenant)
}

#[test]
fn maps_extract_headers_on_first_poll_at_both_registration_sites() {
    let query = |_: AuthedCtx, n: u32| async move { Ok(n) };
    let (routes, _) = Router::new()
        .procedure(
            "local",
            Procedure::builder::<String>()
                .with(require_auth())
                .query(query),
        )
        .merge(
            Router::new()
                .then(require_auth)
                .procedure("group", Procedure::builder::<String>().query(query)),
        )
        .build()
        .unwrap();

    for key in ["local", "group"] {
        // A failed downcast drops the value as soon as the layer extracts it.
        let probe = Arc::new(());
        let mut headers = rspc_procedure::ParsedContextHeaders::default();
        headers.insert(AuthToken::KEY, Box::new(probe.clone()));
        let mut call = routes[key].exec_with_deserializer_and_context(
            BaseCtx::default(),
            serde_json::json!(1),
            headers,
        );
        assert_eq!(Arc::strong_count(&probe), 2);
        let err = futures_executor::block_on(call.next())
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, ProcedureError::Middleware(e) if e.status() == 401));
        assert_eq!(Arc::strong_count(&probe), 1);
    }
}

#[test]
fn cancelling_a_pending_map_releases_its_guard_at_both_registration_sites() {
    use futures_util::FutureExt;

    type Log = Arc<Mutex<Vec<&'static str>>>;
    struct Guard(Log);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("dropped");
        }
    }

    let layer = || {
        Layer::<Log>::map(|log, ()| async move {
            log.lock().unwrap().push("entered");
            let _guard = Guard(log);
            std::future::pending().await
        })
    };
    async fn read(log: Log) -> Result<(), String> {
        log.lock().unwrap().push("resolver");
        Ok(())
    }
    for router in [
        Router::new().procedure("read", rspc::query(read).with(layer())),
        Router::new().then(layer).query("read", read),
    ] {
        let (routes, _) = router.build().unwrap();
        let log = Log::default();
        let mut call = routes["read"].exec_with_deserializer(log.clone(), serde_json::Value::Null);
        assert!(log.lock().unwrap().is_empty());
        assert!(call.next().now_or_never().is_none());
        assert_eq!(*log.lock().unwrap(), ["entered"]);
        drop(call);
        assert_eq!(*log.lock().unwrap(), ["entered", "dropped"]);
    }
}

#[test]
fn async_router_middleware_preserves_required_and_optional_headers() {
    async fn who(ctx: AuthedCtx) -> Result<String, String> {
        Ok(format!("{}:{}", ctx.user, ctx.tenant.unwrap_or_default()))
    }

    let (procedures, types) = Router::new()
        .then(authenticate)
        .then(tenant)
        .query("who", who)
        .build()
        .expect("valid middleware chain");
    let info = types
        .procedures()
        .into_iter()
        .next()
        .expect("registered query");
    assert_eq!(info.middleware_errors.len(), 1);
    assert_eq!(info.context_headers.len(), 2);

    let caller = TestCaller::from_procedures(procedures);
    let call = rspc::query(who);
    futures_executor::block_on(async {
        let ctx = BaseCtx::default();
        assert!(matches!(
            caller.query(ctx.clone(), who, ()).await,
            Err(TestError::ContextHeader { status: 401, .. })
        ));
        let auth = ("authorization", "Bearer alice");
        let tenant = ("x-tenant-id", "org_a");
        assert_eq!(
            caller
                .call_with_headers(ctx.clone(), call.at(()), &[auth])
                .await
                .expect("optional tenant omitted"),
            "alice:"
        );
        assert_eq!(
            caller
                .call_with_headers(ctx.clone(), call.at(()), &[auth, tenant])
                .await
                .expect("valid tenant"),
            "alice:org_a"
        );
        assert!(matches!(
            caller
                .call_with_headers(ctx, call.at(()), &[("authorization", "Bearer forbidden")])
                .await,
            Err(TestError::Middleware { status: 403, .. })
        ));
    });
}

#[test]
fn layers_context_header_around_and_test_caller() {
    async fn feed(
        ctx: AuthedCtx,
    ) -> Result<impl stream::Stream<Item = Result<String, DomainError>>, DomainError> {
        Ok(stream::iter([
            Ok(format!("{}:1", ctx.user)),
            Ok(format!("{}:2", ctx.user)),
        ]))
    }

    futures_executor::block_on(async {
        let observed = Arc::new(Mutex::new(Vec::<(
            String,
            Option<(DownstreamErrorKind, u16)>,
        )>::new()));
        let observed_c = Arc::clone(&observed);
        let setup_hits = Arc::new(AtomicUsize::new(0));
        let setup_hits_c = Arc::clone(&setup_hits);

        let audit_layer = move || {
            let observed = Arc::clone(&observed_c);
            let setup_hits = Arc::clone(&setup_hits_c);
            Layer::<AuthedCtx, AuthedCtx, (), RateLimitError>::around(move |ctx, (), meta, next| {
                let observed = Arc::clone(&observed);
                async move {
                    if ctx.user == "rate-limited" {
                        // Uses `?` on own TErr (`From<RateLimitError> for LayerError<RateLimitError>`).
                        Err(RateLimitError {
                            retry_after_secs: 60,
                            internal_bucket: "secret".into(),
                        })?;
                    }
                    let key = meta.name().to_string();
                    match next.exec(ctx).await {
                        Ok(out) => {
                            observed.lock().unwrap().push((key, None));
                            Ok(out)
                        }
                        Err(downstream) => {
                            observed
                                .lock()
                                .unwrap()
                                .push((key, Some((downstream.kind(), downstream.status()))));
                            // Uses `?` on DownstreamError (`From<DownstreamError> for LayerError<E>`).
                            Err(downstream)?;
                            unreachable!()
                        }
                    }
                }
            })
            .setup(move |_state, _meta| {
                setup_hits.fetch_add(1, Ordering::SeqCst);
            })
        };

        let router = Router::<BaseCtx>::new()
            .procedure(
                "profile",
                Procedure::builder::<DomainError>()
                    .with(require_auth())
                    .with(optional_tenant())
                    .with(audit_layer())
                    .query(|ctx: AuthedCtx, id: u32| async move {
                        if id == 0 {
                            return Err(DomainError::NotFound);
                        }
                        Ok(format!(
                            "{}:{}:{}:{}",
                            ctx.tag,
                            ctx.user,
                            ctx.tenant.as_deref().unwrap_or("none"),
                            id
                        ))
                    }),
            )
            .procedure(
                "opt_only",
                Procedure::builder::<Infallible>()
                    .with(Layer::<
                        BaseCtx,
                        Option<String>,
                        Option<AuthToken>,
                        Infallible,
                    >::map(
                        |_base, token: Option<AuthToken>| async move { Ok(token.map(|t| t.0)) },
                    ))
                    .query(|user: Option<String>, _: ()| async move { Ok(user) }),
            )
            .procedure(
                "update",
                Procedure::builder::<DomainError>()
                    .with(require_auth())
                    .mutation(|ctx: AuthedCtx, name: String| async move {
                        Ok(format!("{}:{name}", ctx.user))
                    }),
            )
            .procedure("feed", rspc::subscription(feed).with(require_auth()));

        let caller = TestCaller::new(router).unwrap();
        assert_eq!(setup_hits.load(Ordering::SeqCst), 1);

        // Required header missing -> ContextHeader 401
        let missing = caller
            .query_by_key::<_, String, DomainError>(BaseCtx { tag: "t" }, "profile", &1u32)
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            TestError::ContextHeader { status: 401, .. }
        ));

        async fn profile(
            caller: &TestCaller<BaseCtx>,
            ctx: BaseCtx,
            id: u32,
            headers: &[(&str, &str)],
        ) -> Result<String, TestError<DomainError>> {
            caller
                .query_with_headers(ctx, "profile", &id, headers)
                .await
        }

        let alice = ("authorization", "Bearer alice");
        for (headers, expected) in [
            (&[alice][..], "t:alice:none:5"),
            (&[alice, ("x-tenant-id", "org_42")][..], "t:alice:org_42:5"),
        ] {
            let result = profile(&caller, BaseCtx { tag: "t" }, 5, headers)
                .await
                .unwrap();
            assert_eq!(result, expected);
        }

        // Invalid optional tenant must never degrade to None.
        let bad_tenant = profile(
            &caller,
            BaseCtx { tag: "t" },
            5,
            &[alice, ("x-tenant-id", "bad_tenant")],
        )
        .await
        .unwrap_err();
        assert!(matches!(
            bad_tenant,
            TestError::ContextHeader { status: 400, .. }
        ));

        // Same key `auth` required on `profile` and optional on `opt_only`: absent returns None!
        let anon: Option<String> = caller
            .query_by_key::<_, Option<String>, serde_json::Value>(
                BaseCtx::default(),
                "opt_only",
                &(),
            )
            .await
            .unwrap();
        assert_eq!(anon, None);

        for (token, expected_status, expected_error) in [
            (
                "Bearer expired",
                401,
                serde_json::json!({ "code": "Expired" }),
            ),
            (
                "Bearer rate-limited",
                429,
                serde_json::json!({ "retry_after_secs": 60 }),
            ),
        ] {
            let err = profile(&caller, BaseCtx::default(), 1, &[("authorization", token)])
                .await
                .unwrap_err();
            let TestError::Middleware { status, error } = err else {
                panic!("expected Middleware {expected_status}, got {err:?}");
            };
            assert_eq!(status, expected_status);
            assert_eq!(error, expected_error);
        }

        // Domain error passes through Layer::around and is observed with status 422.
        let not_found = profile(&caller, BaseCtx::default(), 0, &[alice])
            .await
            .unwrap_err();
        assert!(matches!(
            not_found,
            TestError::Domain(DomainError::NotFound)
        ));

        let log = observed.lock().unwrap();
        assert!(
            log.iter()
                .any(|(k, err)| k == "profile" && *err == Some((DownstreamErrorKind::Domain, 422)))
        );

        // Mutation & subscription with headers
        let updated: String = caller
            .mutation_with_headers::<_, String, DomainError>(
                BaseCtx::default(),
                "update",
                &"ada".to_string(),
                &[("authorization", "Bearer bob")],
            )
            .await
            .unwrap();
        assert_eq!(updated, "bob:ada");

        let items: Vec<String> = caller
            .subscription_with_headers::<_, String, DomainError>(
                BaseCtx::default(),
                "feed",
                &(),
                &[("authorization", "Bearer carol")],
            )
            .await
            .unwrap();
        assert_eq!(items, vec!["carol:1", "carol:2"]);

        let feed = rspc::subscription(feed);
        assert!(matches!(
            caller.subscribe(BaseCtx::default(), feed.at(())),
            Err(TestError::ContextHeader { status: 401, .. })
        ));
        let open = |token| {
            caller
                .subscribe_with_headers(
                    BaseCtx::default(),
                    feed.at(()),
                    &[("Authorization", token)],
                )
                .unwrap()
        };
        assert_eq!(
            open("Bearer bob").collect_up_to(1).await.unwrap(),
            ["bob:1"]
        );
        let mut denied = open("Bearer forbidden");
        assert!(matches!(
            denied.next().await,
            Some(Err(TestError::Middleware { status: 403, .. }))
        ));
        assert!(denied.next().await.is_none());

        // Verify LayerError variant ergonomics
        let own: LayerError<AuthError> = AuthError::Forbidden.into();
        assert!(matches!(own, LayerError::Own(AuthError::Forbidden)));
    });
}

#[test]
fn router_build_validates_context_header_invariants() {
    macro_rules! bad_ctx {
        ($name:ident, $key:expr, $header:expr) => {
            struct $name;
            impl ContextHeader for $name {
                const KEY: &'static str = $key;
                const HEADER: &'static str = $header;
                fn parse(_: &str) -> Result<Self, ContextHeaderError> {
                    Ok(Self)
                }
            }
        };
    }

    bad_ctx!(BadKeyEmpty, "", "x-ok");
    bad_ctx!(BadKeyDash, "bad-key", "x-ok");
    bad_ctx!(BadKeyProto, "__proto__", "x-ok");
    bad_ctx!(BadHeaderUpper, "ok", "X-Upper");
    bad_ctx!(BadHeaderSpace, "ok", "x bad");
    bad_ctx!(ReservedCookie, "cookieCtx", "cookie");
    bad_ctx!(ReservedContentType, "ct", "content-type");
    bad_ctx!(ReservedHost, "hostCtx", "host");
    bad_ctx!(ReservedSec, "secCtx", "sec-fetch-site");
    bad_ctx!(ReservedProxy, "proxyCtx", "proxy-authorization");

    bad_ctx!(ConflictA, "shared", "x-header-a");
    bad_ctx!(ConflictB, "shared", "x-header-b");
    bad_ctx!(SameHeaderA, "keyA", "x-same-header");
    bad_ctx!(SameHeaderB, "keyB", "x-same-header");

    fn assert_invalid_ctx(res: Result<(), Vec<RouterBuildError>>) {
        let errs = res.expect_err("expected InvalidContextHeader error");
        assert!(
            errs.iter()
                .any(|e| matches!(e, RouterBuildError::InvalidContextHeader { .. })),
            "expected InvalidContextHeader, got: {errs:?}"
        );
    }

    fn header_layer<C: ContextHeader>() -> Layer<(), (), C> {
        Layer::map(|(), _| async { Ok(()) })
    }

    fn query<C: ContextHeader>() -> Procedure<(), (), ()> {
        Procedure::builder::<Infallible>()
            .with(header_layer::<C>())
            .query(|(), _: ()| async { Ok(()) })
    }

    fn build_single<C: ContextHeader>() -> Result<(), Vec<RouterBuildError>> {
        Router::new()
            .procedure("p", query::<C>())
            .build()
            .map(|_| ())
    }

    assert_invalid_ctx(build_single::<BadKeyEmpty>());
    assert_invalid_ctx(build_single::<BadKeyDash>());
    assert_invalid_ctx(build_single::<BadKeyProto>());
    assert_invalid_ctx(build_single::<BadHeaderUpper>());
    assert_invalid_ctx(build_single::<BadHeaderSpace>());
    assert_invalid_ctx(build_single::<ReservedCookie>());
    assert_invalid_ctx(build_single::<ReservedContentType>());
    assert_invalid_ctx(build_single::<ReservedHost>());
    assert_invalid_ctx(build_single::<ReservedSec>());
    assert_invalid_ctx(build_single::<ReservedProxy>());

    // Duplicate key in the same procedure chain
    let dup_chain = Router::<()>::new()
        .procedure(
            "dup",
            Procedure::builder::<Infallible>()
                .with(header_layer::<AuthToken>())
                .with(Layer::<(), (), Option<AuthToken>, Infallible>::map(
                    |(), _| async { Ok(()) },
                ))
                .query(|(), _: ()| async { Ok(()) }),
        )
        .build()
        .map(|_| ());
    assert_invalid_ctx(dup_chain);

    fn build_pair<A: ContextHeader, B: ContextHeader>() -> Result<(), Vec<RouterBuildError>> {
        Router::new()
            .procedure("a", query::<A>())
            .procedure("b", query::<B>())
            .build()
            .map(|_| ())
    }

    // Reject conflicts in both directions across procedures.
    assert_invalid_ctx(build_pair::<ConflictA, ConflictB>());
    assert_invalid_ctx(build_pair::<SameHeaderA, SameHeaderB>());
}

#[cfg(feature = "typescript")]
#[test]
fn typescript_export_emits_context_middleware_error_headers_and_source_maps() {
    let router = Router::<BaseCtx>::new()
        .procedure(
            "public",
            Procedure::builder::<Infallible>().query(|_, _: ()| async { Ok("hi") }),
        )
        .procedure(
            "protected",
            Procedure::builder::<DomainError>()
                .with(require_auth())
                .with(optional_tenant())
                .with(Layer::<AuthedCtx, AuthedCtx, (), RateLimitError>::map(
                    |ctx, ()| async move { Ok(ctx) },
                ))
                .query(|_, _: ()| async { Ok("secret") }),
        );

    let (_, types) = router.build().unwrap();
    let exported = rspc::Typescript::default().export(&types).unwrap();

    assert!(
        exported.contains(r#"import type { ContextHeaderValue } from "@rspc/client";"#),
        "expected ContextHeaderValue import:\n{exported}"
    );
    assert!(
        exported
            .contains(r#"public: { kind: "query", input: null, output: string, error: never }"#),
        "public procedure must omit context and middlewareError:\n{exported}"
    );
    assert!(
        exported.contains(
            r#"protected: { kind: "query", input: null, output: string, error: DomainError, context: { auth: ContextHeaderValue<"auth">; tenant: ContextHeaderValue<"tenant"> | null }, middlewareError: AuthError | RateLimitError }"#
        ),
        "protected procedure must emit context and middlewareError union:\n{exported}"
    );
    assert!(
        exported.contains("export const contextHeaders = {\n\tauth: \"authorization\",\n\ttenant: \"x-tenant-id\",\n} as const;"),
        "expected contextHeaders const:\n{exported}"
    );
    let requirements = r#"procedureContext: [[["protected"],[["auth",true],["tenant",false]]]]"#;
    assert!(exported.contains(requirements), "{exported}");
    // Directional serde (Phase::Serialize) strips `skip_serializing` fields from middleware errors!
    assert!(
        !exported.contains("internal_bucket"),
        "skip_serializing field must not appear on middlewareError type:\n{exported}"
    );

    // Source maps mode: `contextHeaders` in bindings.ts, `ContextHeaderValue` + error imports in `_t.d.ts`
    let dir = std::env::temp_dir().join(format!("rspc-ctx-sourcemap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bindings_path = dir.join("bindings.ts");
    rspc::Typescript::default()
        .enable_source_maps()
        .export_to(&bindings_path, &types)
        .unwrap();

    let main_ts = std::fs::read_to_string(&bindings_path).unwrap();
    let d_ts = std::fs::read_to_string(dir.join("bindings_t.d.ts")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(main_ts.contains("export const contextHeaders = {"));
    assert!(main_ts.contains(requirements));
    assert!(!main_ts.contains("ContextHeaderValue"));
    assert!(d_ts.contains(r#"import type { ContextHeaderValue } from "@rspc/client";"#));
    assert!(d_ts.contains("AuthError"));
    assert!(d_ts.contains("RateLimitError"));
    assert!(d_ts.contains("DomainError"));

    // A router WITHOUT context header emits neither import nor contextHeaders.
    let (_, plain_types) = Router::<()>::new()
        .procedure(
            "ping",
            Procedure::builder::<Infallible>().query(|(), _: ()| async { Ok("pong") }),
        )
        .build()
        .unwrap();
    let plain = rspc::Typescript::default().export(&plain_types).unwrap();
    assert!(!plain.contains("ContextHeaderValue"));
    assert!(!plain.contains("contextHeaders"));
    assert!(!plain.contains("middlewareError"));
}

#[test]
fn router_layers_and_transforms_share_headers_errors_policies_and_factory_identity() {
    use rspc::ProcedureExt;
    fn profile() -> rspc::Query<AuthedCtx, u32, String, DomainError> {
        Procedure::builder::<DomainError>()
            .with(Layer::transform(
                |ctx: AuthedCtx, id: u32, next| async move {
                    let result = next.exec(ctx, id + 1).await?;
                    Ok(result.map(|name: String| format!("user:{name}")))
                },
            ))
            .with(optional_tenant())
            .with(Layer::validate(|id: &u32| {
                if *id == 2 {
                    return Err(RateLimitError {
                        retry_after_secs: 1,
                        internal_bucket: "private".into(),
                    });
                }
                Ok(())
            }))
            .query(|ctx, id| async move {
                if id == 3 {
                    return Err(DomainError::NotFound);
                }
                Ok(format!(
                    "{}:{}:{id}",
                    ctx.user,
                    ctx.tenant.unwrap_or_default()
                ))
            })
            .response_limit(None)
    }
    fn edit() -> rspc::Mutation<BaseCtx, (), (), String> {
        Procedure::builder::<String>()
            .mutation_with_invalidation(|_, _, changes| async move {
                changes.invalidate(profile, 1).unwrap();
                Ok(())
            })
            .invalidates_all(profile)
    }
    let private = Router::new()
        .response_limit(Some(32))
        .register("profile", profile)
        .procedure(
            "other",
            Procedure::builder::<String>().query(|_: AuthedCtx, _: ()| async { Ok(()) }),
        )
        .with(|| require_auth().setup(|_, meta| assert!(meta.name().starts_with("private."))))
        .with(|| Layer::<BaseCtx>::map(|ctx, _| async move { Ok(ctx) }));
    let (procedures, types) = Router::new()
        .register("edit", edit)
        .nest("private", private)
        .build()
        .unwrap();
    let info = types
        .procedures()
        .into_iter()
        .find(|p| p.key == "private.profile")
        .unwrap();
    assert_eq!(info.middleware_errors.len(), 2);
    assert_eq!(info.context_headers.len(), 2);
    let limit = |key: &str| procedures.get(key).unwrap().policy().response_limit;
    assert_eq!(limit("private.profile"), Some(None));
    assert_eq!(limit("private.other"), Some(Some(32)));
    #[cfg(feature = "typescript")]
    {
        let ts = rspc::Typescript::default().export(&types).unwrap();
        assert!(
            ts.contains("middlewareError: AuthError | RateLimitError"),
            "{ts}"
        );
    }
    let caller = TestCaller::from_procedures(procedures);
    futures_executor::block_on(async {
        let ctx = BaseCtx::default();
        let headers = [("authorization", "Bearer alice"), ("x-tenant-id", "org_a")];
        let fetch = |id, headers| caller.call_with_headers(ctx.clone(), profile.at(id), headers);
        assert_eq!(fetch(0, &headers).await.unwrap(), "user:alice:org_a:1");
        assert!(matches!(
            caller.call(ctx.clone(), profile.at(0)).await,
            Err(TestError::ContextHeader { status: 401, .. })
        ));
        assert!(matches!(
            fetch(0, &[("authorization", "Bearer forbidden")]).await,
            Err(TestError::Middleware { status: 403, .. })
        ));
        assert!(matches!(
            fetch(1, &headers).await,
            Err(TestError::Middleware { status: 429, .. })
        ));
        assert!(matches!(
            fetch(2, &headers).await,
            Err(TestError::Domain(DomainError::NotFound))
        ));
        let (_, hints) = caller
            .call_with_invalidations(ctx, edit.at(()), &[])
            .await
            .unwrap();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].path, ["private", "profile"]);
        assert!(hints[0].input.is_none());
    });
}

#[cfg(feature = "typescript")]
#[test]
fn generated_manifest_matches_serde_and_the_client_fixture() {
    use rspc::{ProcedureKind, Typescript};
    use serde_json::{Value, json};

    #[derive(Deserialize, Serialize, Type)]
    struct Tree<T> {
        value: T,
        children: Vec<Tree<T>>,
    }
    #[derive(Deserialize, Serialize, Type)]
    #[specta(inline)]
    struct Item {
        #[serde(default)]
        count: u8,
        #[serde(skip_serializing)]
        draft: String,
        #[serde(skip_deserializing)]
        published: bool,
    }

    fn get() -> rspc::Query<AuthedCtx, Tree<Item>, Tree<Item>, RateLimitError> {
        Procedure::builder::<RateLimitError>()
            .with(optional_tenant())
            .with(Layer::transform(
                |ctx, mut tree: Tree<Item>, next| async move {
                    let result = next.exec(ctx, tree.value.draft.clone()).await?;
                    Ok(result.map(|published: bool| {
                        tree.value.published = published;
                        tree
                    }))
                },
            ))
            .query(|_, draft: String| async move { Ok(!draft.is_empty()) })
    }
    let private = Router::new()
        .then(authenticate)
        .register("get.tree", get)
        .procedure(
            "save",
            Procedure::builder::<String>()
                .with(optional_tenant())
                .mutation(|_, _: ()| async { Ok(()) })
                .invalidates_all(get),
        );
    let (procedures, types) = Router::new()
        .single_flight(true)
        .nest("todos", private)
        .procedure(
            "plain",
            Procedure::builder::<String>().mutation(|_, _: ()| async { Ok(()) }),
        )
        .procedure(
            "events",
            Procedure::builder::<String>()
                .subscription(|_, _: ()| async { Ok(stream::iter([Ok::<_, String>(1u32)])) }),
        )
        .build()
        .unwrap();

    let manifest = types.operation_manifest().unwrap();
    let ops = manifest.operations();
    assert_eq!(ops[0].kind, ProcedureKind::Subscription);
    assert!(!ops[1].invalidates);
    let read = &ops[2];
    assert_eq!(read.path, ["todos", "get.tree"]);
    assert_eq!(read.kind, ProcedureKind::Query);
    assert!(read.single_flight);
    assert_ne!(read.input, read.output);
    assert_eq!(read.middleware_errors.len(), 1);
    assert!(read.context_headers[0].required);
    assert!(!read.context_headers[1].required);
    assert_eq!(ops[3].invalidates_all, [["todos", "get.tree"]]);
    let caller = TestCaller::from_procedures(procedures);
    let mut request = json!({
        "value": {"draft": "root"},
        "children": [{"value": {"draft": "leaf", "count": 255}, "children": []}]
    });
    let run = |input: &Value| {
        futures_executor::block_on(caller.query_with_headers::<_, Value, Value>(
            BaseCtx::default(),
            &read.key,
            input,
            &[("authorization", "Bearer alice")],
        ))
    };
    request.sort_all_objects();
    let mut response = run(&request).unwrap();
    response.sort_all_objects();
    assert_eq!(
        response,
        json!({
            "value": {"count": 0, "published": true},
            "children": [{"value": {"count": 255, "published": false}, "children": []}]
        })
    );
    let mut invalid = request.clone();
    invalid["children"][0]["value"]["count"] = 256.into();
    assert!(matches!(run(&invalid), Err(TestError::BadInput(_))));

    let exporter = Typescript::default()
        .header("// biome-ignore-all format: Rust checks this generated fixture byte for byte.");
    let bindings = exporter.export_manifest(&manifest).unwrap();
    assert_eq!(
        bindings,
        exporter
            .export_manifest(&types.operation_manifest().unwrap())
            .unwrap()
    );
    assert!(
        !exporter
            .export(&types)
            .unwrap()
            .contains("export const manifest")
    );
    let domain = serde_json::to_value(RateLimitError {
        retry_after_secs: 5,
        internal_bucket: "private".into(),
    })
    .unwrap();
    assert_eq!(domain, json!({"retry_after_secs": 5}));
    let middleware = serde_json::to_value(AuthError::Expired).unwrap();
    let fixture = format!(
        r#"{bindings}
type Read = Procedures["todos"]["get.tree"];
export const request = {request} satisfies Read["input"];
export const response = {response} satisfies Read["output"];
export const domain = {domain} satisfies Read["error"];
export const middleware = {middleware} satisfies Read["middlewareError"];
"#
    );

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../packages/client/test/operations.ts");
    if std::env::var_os("UPDATE_RSPC_MANIFEST_FIXTURE").is_some() {
        std::fs::write(&path, &fixture).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), fixture);
}
