use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures_util::stream;
use rspc::{
    CallContext, ContextErrorReason, Error, Procedure, ProcedureError, ResolverError, Router,
    RouterBuildError, TestCaller, TestError,
    middleware::{DownstreamErrorKind, Layer, LayerError},
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthToken(String);

impl CallContext for AuthToken {
    const KEY: &'static str = "auth";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw.starts_with("tok_") {
            Ok(Self(raw.trim_start_matches("tok_").to_string()))
        } else {
            Err("expected tok_ prefix")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TenantId(String);

impl CallContext for TenantId {
    const KEY: &'static str = "tenant";
    const SENSITIVE: bool = false;

    fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw.starts_with("org_") {
            Ok(Self(raw.to_string()))
        } else {
            Err("tenant id must start with org_")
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

async fn tenant(mut ctx: AuthedCtx, id: Option<TenantId>) -> Result<AuthedCtx, Infallible> {
    ctx.tenant = id.map(|h| h.0);
    Ok(ctx)
}

fn optional_tenant() -> Layer<AuthedCtx, AuthedCtx, Option<TenantId>, Infallible> {
    Layer::map(tenant)
}

#[test]
fn prepared_call_extracts_context_on_first_poll_at_both_registration_sites() {
    let query = |ctx: AuthedCtx, n: u32| async move { Ok(format!("{}:{n}", ctx.user)) };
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
        // Missing required context fails in prepare before execution starts.
        assert!(matches!(
            routes[key].prepare([], None),
            Err(rspc::PrepareError::BadContext {
                key: Some("auth"),
                reason: ContextErrorReason::Missing,
                ..
            })
        ));
        let prepared = routes[key]
            .prepare([("auth", "tok_alice")], None)
            .expect("valid auth context");
        let mut call = prepared.exec_with_deserializer(BaseCtx::default(), serde_json::json!(7));
        let out = futures_executor::block_on(call.next()).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(out.as_serialize().unwrap()).unwrap(),
            serde_json::json!("alice:7")
        );
    }
}

#[test]
fn tuple_context_arg_works_in_middleware_and_router_then() {
    async fn auth_and_tenant(
        base: BaseCtx,
        (token, tenant): (AuthToken, Option<TenantId>),
    ) -> Result<AuthedCtx, AuthError> {
        let mut ctx = authenticate(base, token).await?;
        ctx.tenant = tenant.map(|t| t.0);
        Ok(ctx)
    }

    async fn who(ctx: AuthedCtx) -> Result<String, String> {
        Ok(format!("{}:{}", ctx.user, ctx.tenant.unwrap_or_default()))
    }

    let (procedures, types) = Router::new()
        .then(auth_and_tenant)
        .query("who", who)
        .build()
        .expect("tuple context arg builds");
    let info = &types.procedures()[0];
    assert_eq!(info.context.len(), 2);
    assert_eq!(info.context[0].key, "auth");
    assert!(info.context[0].required);
    assert!(info.context[0].sensitive);
    assert_eq!(info.context[1].key, "tenant");
    assert!(!info.context[1].required);
    assert!(!info.context[1].sensitive);

    let caller = TestCaller::from_procedures(procedures);
    futures_executor::block_on(async {
        let alice = caller.with_context::<AuthToken>("tok_alice");
        assert_eq!(
            alice.query(BaseCtx::default(), who, ()).await.unwrap(),
            "alice:"
        );
        let scoped = alice.with_context::<TenantId>("org_9");
        assert_eq!(
            scoped.query(BaseCtx::default(), who, ()).await.unwrap(),
            "alice:org_9"
        );
        assert_eq!(
            scoped
                .without_context::<TenantId>()
                .query(BaseCtx::default(), who, ())
                .await
                .unwrap(),
            "alice:"
        );
    });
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
fn async_router_middleware_preserves_required_and_optional_context() {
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
    assert_eq!(info.context.len(), 2);

    let caller = TestCaller::from_procedures(procedures);
    let call = rspc::query(who);
    futures_executor::block_on(async {
        let ctx = BaseCtx::default();
        assert!(matches!(
            caller.query(ctx.clone(), who, ()).await,
            Err(TestError::BadContext {
                key: Some(k),
                reason: ContextErrorReason::Missing,
                ..
            }) if k == "auth"
        ));
        let alice = caller.with_context::<AuthToken>("tok_alice");
        assert_eq!(
            alice
                .call(ctx.clone(), call.at(()))
                .await
                .expect("optional tenant omitted"),
            "alice:"
        );
        assert_eq!(
            alice
                .with_context::<TenantId>("org_a")
                .call(ctx.clone(), call.at(()))
                .await
                .expect("valid tenant"),
            "alice:org_a"
        );
        assert!(matches!(
            caller
                .with_context::<AuthToken>("tok_forbidden")
                .call(ctx, call.at(()))
                .await,
            Err(TestError::Middleware { status: 403, .. })
        ));
    });
}

#[test]
fn layers_call_context_around_and_test_caller() {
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
                "public",
                Procedure::builder::<Infallible>().query(|_: BaseCtx, _: ()| async { Ok("ok") }),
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

        // Required context missing -> BadContext Missing
        let missing = caller
            .query_by_key::<_, String, DomainError>(BaseCtx { tag: "t" }, "profile", &1u32)
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            TestError::BadContext {
                key: Some(k),
                reason: ContextErrorReason::Missing,
                ..
            } if k == "auth"
        ));

        let alice = caller.with_context::<AuthToken>("tok_alice");
        // Typed context on a caller projects cleanly to public procedures without failing as unknown.
        assert_eq!(
            alice
                .query_by_key::<_, String, serde_json::Value>(BaseCtx::default(), "public", &())
                .await
                .unwrap(),
            "ok"
        );
        assert_eq!(
            alice
                .query_by_key::<_, String, DomainError>(BaseCtx { tag: "t" }, "profile", &5u32)
                .await
                .unwrap(),
            "t:alice:none:5"
        );
        assert_eq!(
            alice
                .with_context::<TenantId>("org_42")
                .query_by_key::<_, String, DomainError>(BaseCtx { tag: "t" }, "profile", &5u32)
                .await
                .unwrap(),
            "t:alice:org_42:5"
        );

        // Invalid optional tenant must never degrade to None.
        let bad_tenant = alice
            .with_context::<TenantId>("bad_tenant")
            .query_by_key::<_, String, DomainError>(BaseCtx { tag: "t" }, "profile", &5u32)
            .await
            .unwrap_err();
        assert!(matches!(
            bad_tenant,
            TestError::BadContext {
                key: Some(k),
                reason: ContextErrorReason::Invalid,
                ..
            } if k == "tenant"
        ));

        // Raw context tests unknown (never echoing unknown key) and duplicate rejection.
        let unknown = alice
            .with_raw_context(&[("secretExtraKey", "val")])
            .query_by_key::<_, String, DomainError>(BaseCtx::default(), "profile", &1u32)
            .await
            .unwrap_err();
        assert!(matches!(
            unknown,
            TestError::BadContext {
                key: None,
                reason: ContextErrorReason::Unknown,
                ref message,
            } if !message.contains("secretExtraKey")
        ));

        let dup = caller
            .with_raw_context(&[("auth", "tok_a"), ("auth", "tok_b")])
            .query_by_key::<_, String, DomainError>(BaseCtx::default(), "profile", &1u32)
            .await
            .unwrap_err();
        assert!(matches!(
            dup,
            TestError::BadContext {
                key: Some(k),
                reason: ContextErrorReason::Duplicate,
                ..
            } if k == "auth"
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
            ("tok_expired", 401, serde_json::json!({ "code": "Expired" })),
            (
                "tok_rate-limited",
                429,
                serde_json::json!({ "retry_after_secs": 60 }),
            ),
        ] {
            let err = caller
                .with_context::<AuthToken>(token)
                .query_by_key::<_, String, DomainError>(BaseCtx::default(), "profile", &1u32)
                .await
                .unwrap_err();
            let TestError::Middleware { status, error } = err else {
                panic!("expected Middleware {expected_status}, got {err:?}");
            };
            assert_eq!(status, expected_status);
            assert_eq!(error, expected_error);
        }

        // Domain error passes through Layer::around and is observed with status 422.
        let not_found = alice
            .query_by_key::<_, String, DomainError>(BaseCtx::default(), "profile", &0u32)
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

        // Mutation & subscription with context
        let updated: String = caller
            .with_context::<AuthToken>("tok_bob")
            .mutation_by_key::<_, String, DomainError>(
                BaseCtx::default(),
                "update",
                &"ada".to_string(),
            )
            .await
            .unwrap();
        assert_eq!(updated, "bob:ada");

        let items: Vec<String> = caller
            .with_context::<AuthToken>("tok_carol")
            .subscription_by_key::<_, String, DomainError>(BaseCtx::default(), "feed", &())
            .await
            .unwrap();
        assert_eq!(items, vec!["carol:1", "carol:2"]);

        let feed = rspc::subscription(feed);
        assert!(matches!(
            caller.subscribe(BaseCtx::default(), feed.at(())),
            Err(TestError::BadContext {
                key: Some(k),
                reason: ContextErrorReason::Missing,
                ..
            }) if k == "auth"
        ));
        let open = |token| {
            caller
                .with_context::<AuthToken>(token)
                .subscribe(BaseCtx::default(), feed.at(()))
                .unwrap()
        };
        assert_eq!(open("tok_bob").collect_up_to(1).await.unwrap(), ["bob:1"]);
        let mut denied = open("tok_forbidden");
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
fn router_build_validates_call_context_invariants() {
    macro_rules! bad_ctx {
        ($name:ident, $key:expr) => {
            struct $name;
            impl CallContext for $name {
                const KEY: &'static str = $key;
                fn parse(_: &str) -> Result<Self, &'static str> {
                    Ok(Self)
                }
            }
        };
    }

    bad_ctx!(BadKeyEmpty, "");
    bad_ctx!(BadKeyUpper, "Auth");
    bad_ctx!(BadKeyLeadingDash, "-bad");
    bad_ctx!(BadKeyTrailingDot, "bad.");
    bad_ctx!(BadKeyDoubleDash, "bad--key");
    bad_ctx!(BadKeyMixedDoubleSep, "bad_.key");
    bad_ctx!(BadKeyColon, "bad:key");
    bad_ctx!(BadKeyProto, "__proto__");
    bad_ctx!(BadKeyThen, "then");
    bad_ctx!(BadKeyClass, "class");

    bad_ctx!(OkKeyDash, "tenant-id");
    bad_ctx!(OkKeySnake, "org_id");
    bad_ctx!(OkKeyDot, "acme.tenant");

    bad_ctx!(ConflictA, "shared");
    bad_ctx!(ConflictB, "shared");

    fn assert_invalid_ctx(res: Result<(), Vec<RouterBuildError>>) {
        let errs = res.expect_err("expected InvalidContext error");
        assert!(
            errs.iter()
                .any(|e| matches!(e, RouterBuildError::InvalidContext { .. })),
            "expected InvalidContext, got: {errs:?}"
        );
    }

    fn ctx_layer<C: CallContext>() -> Layer<(), (), C> {
        Layer::map(|(), _| async { Ok(()) })
    }

    fn query<C: CallContext>() -> Procedure<(), (), ()> {
        Procedure::builder::<Infallible>()
            .with(ctx_layer::<C>())
            .query(|(), _: ()| async { Ok(()) })
    }

    fn build_single<C: CallContext>() -> Result<(), Vec<RouterBuildError>> {
        Router::new()
            .procedure("p", query::<C>())
            .build()
            .map(|_| ())
    }

    assert_invalid_ctx(build_single::<BadKeyEmpty>());
    assert_invalid_ctx(build_single::<BadKeyUpper>());
    assert_invalid_ctx(build_single::<BadKeyLeadingDash>());
    assert_invalid_ctx(build_single::<BadKeyTrailingDot>());
    assert_invalid_ctx(build_single::<BadKeyDoubleDash>());
    assert_invalid_ctx(build_single::<BadKeyMixedDoubleSep>());
    assert_invalid_ctx(build_single::<BadKeyColon>());
    assert_invalid_ctx(build_single::<BadKeyProto>());
    assert_invalid_ctx(build_single::<BadKeyThen>());
    assert_invalid_ctx(build_single::<BadKeyClass>());

    assert!(build_single::<OkKeyDash>().is_ok());
    assert!(build_single::<OkKeySnake>().is_ok());
    assert!(build_single::<OkKeyDot>().is_ok());

    #[cfg(feature = "typescript")]
    {
        let (_, types) = Router::new()
            .procedure(
                "sep",
                Procedure::builder::<Infallible>()
                    .with(ctx_layer::<OkKeyDash>())
                    .with(ctx_layer::<OkKeySnake>())
                    .with(ctx_layer::<OkKeyDot>())
                    .query(|(), _: ()| async { Ok(()) }),
            )
            .build()
            .unwrap();
        let exported = rspc::Typescript::default().export(&types).unwrap();
        assert!(
            exported.contains(
                r#"context: { "tenant-id": "secret"; org_id: "secret"; "acme.tenant": "secret" }"#
            ),
            "expected quoted dash/dot keys and unquoted snake key:\n{exported}"
        );
        assert!(
            exported.contains(r#""acme.tenant": {"secret":true},"#)
                && exported.contains(r#"org_id: {"secret":true},"#)
                && exported.contains(r#""tenant-id": {"secret":true},"#),
            "expected rpc.context.keys with separator keys:\n{exported}"
        );
    }

    // Duplicate key in the same procedure chain across two layers
    let dup_chain = Router::<()>::new()
        .procedure(
            "dup",
            Procedure::builder::<Infallible>()
                .with(ctx_layer::<AuthToken>())
                .with(Layer::<(), (), Option<AuthToken>, Infallible>::map(
                    |(), _| async { Ok(()) },
                ))
                .query(|(), _: ()| async { Ok(()) }),
        )
        .build()
        .map(|_| ());
    assert_invalid_ctx(dup_chain);

    // Duplicate key inside a single tuple ContextArg
    let dup_tuple = Router::<()>::new()
        .procedure(
            "dupTuple",
            Procedure::builder::<Infallible>()
                .with(
                    Layer::<(), (), (AuthToken, Option<AuthToken>), Infallible>::map(
                        |(), _| async { Ok(()) },
                    ),
                )
                .query(|(), _: ()| async { Ok(()) }),
        )
        .build()
        .map(|_| ());
    assert_invalid_ctx(dup_tuple);

    // Different Rust CallContext types sharing one KEY across procedures
    let conflict = Router::new()
        .procedure("a", query::<ConflictA>())
        .procedure("b", query::<ConflictB>())
        .build()
        .map(|_| ());
    assert_invalid_ctx(conflict);
}

#[cfg(feature = "typescript")]
#[test]
fn typescript_export_emits_context_middleware_error_and_source_maps() {
    use std::collections::{BTreeMap, BTreeSet};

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

    // Transport-neutral export has no @rspc/client import and no HTTP header fields.
    let neutral = rspc::Typescript::default().export(&types).unwrap();
    assert!(
        !neutral.contains("@rspc/client"),
        "transport-neutral export must not import from @rspc/client:\n{neutral}"
    );
    assert!(
        neutral.contains(r#"public: { kind: "query", input: null, output: string, error: never }"#),
        "public procedure must omit context and middlewareError:\n{neutral}"
    );
    assert!(
        neutral.contains(
            r#"protected: { kind: "query", input: null, output: string, error: DomainError, context: { auth: "secret"; tenant?: "public" }, middlewareError: AuthError | RateLimitError }"#
        ),
        "protected procedure must emit secret/public context and middlewareError union:\n{neutral}"
    );
    assert!(
        neutral.contains(r#"auth: {"secret":true},"#)
            && neutral.contains(r#"tenant: {"secret":false},"#)
            && neutral.contains(r#"procedures: [[["protected"],{"auth":true,"tenant":false}]]"#),
        "expected transport-neutral rpc.context:\n{neutral}"
    );
    // Directional serde (Phase::Serialize) strips `skip_serializing` fields from middleware errors!
    assert!(
        !neutral.contains("internal_bucket"),
        "skip_serializing field must not appear on middlewareError type:\n{neutral}"
    );

    // HTTP-bound export attaches resolved `http` and `bearer` metadata.
    let http_bindings = BTreeMap::from([
        (
            "auth".to_owned(),
            rspc::HttpContextBinding {
                header: "authorization".to_owned(),
                scheme: "bearer",
                sensitive: true,
            },
        ),
        (
            "tenant".to_owned(),
            rspc::HttpContextBinding {
                header: "x-tenant-id".to_owned(),
                scheme: "header",
                sensitive: false,
            },
        ),
    ]);
    let exported = rspc::Typescript::default()
        .with_http_context(http_bindings.clone())
        .export(&types)
        .unwrap();
    assert!(
        exported.contains(r#"auth: {"bearer":true,"http":"authorization","secret":true},"#)
            && exported.contains(r#"tenant: {"http":"x-tenant-id","secret":false},"#),
        "expected HTTP context metadata:\n{exported}"
    );

    // The contract hash ignores how HTTP carries the keys. The plan hash covers every part of it.
    let manifest = types.operation_manifest().unwrap();
    let contract = manifest.contract_hash();
    let hash = manifest.http_plan_hash(&http_bindings);
    assert!(exported.contains(&format!("export const httpPlanHash = \"{hash}\" as const;")));
    assert!(exported.contains("\tcontractHash,\n\thttpPlanHash,\n"));
    assert!(exported.contains(&contract) && neutral.contains(&contract));
    assert!(!neutral.contains("httpPlanHash"));
    let changed = |change: fn(&mut rspc::HttpContextBinding)| {
        let mut bindings = http_bindings.clone();
        change(bindings.get_mut("tenant").unwrap());
        manifest.http_plan_hash(&bindings)
    };
    let hashes = [
        hash,
        changed(|b| b.header = "x-org-id".into()),
        changed(|b| b.scheme = "api-key"),
        changed(|b| b.sensitive = true),
    ];
    assert_eq!(BTreeSet::from(hashes).len(), 4);

    // A key that only file routes use has no procedure to carry it. The type and the runtime
    // metadata still name it, so `withContext` can bind it.
    let mut with_route = http_bindings.clone();
    with_route.insert(
        "uploadKey".to_owned(),
        rspc::HttpContextBinding {
            header: "x-upload-key".to_owned(),
            scheme: "api-key",
            sensitive: true,
        },
    );
    let exporter = rspc::Typescript::default().with_http_context(with_route);
    let route = r#"uploadKey: {"http":"x-upload-key","secret":true},"#;
    let marker = r#"} & import("@rspc/client").RouteContext<{ uploadKey: "secret"; }>"#;
    let bindings = exporter.export(&types).unwrap();
    assert!(bindings.contains(route) && bindings.contains(marker));
    let manifest = exporter
        .export_manifest(&types.operation_manifest().unwrap())
        .unwrap();
    assert!(
        manifest.contains(
            r#""routeContext":[{"http":"x-upload-key","key":"uploadKey","secret":true}]"#
        )
    );
    assert!(manifest.contains(marker) && !exported.contains("RouteContext"));

    // Source maps mode: `rpc.context` in bindings.ts, no `@rspc/client` import in `_t.d.ts`
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("rspc-ctx-sourcemap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bindings_path = dir.join("bindings.ts");
    rspc::Typescript::default()
        .with_http_context(http_bindings)
        .enable_source_maps()
        .export_to(&bindings_path, &types)
        .unwrap();

    let main_ts = std::fs::read_to_string(&bindings_path).unwrap();
    let d_ts = std::fs::read_to_string(dir.join("bindings_t.d.ts")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(main_ts.contains(r#"auth: {"bearer":true,"http":"authorization","secret":true},"#));
    assert!(!d_ts.contains("@rspc/client"));
    assert!(d_ts.contains(r#"context: { auth: "secret"; tenant?: "public" }"#));
    assert!(d_ts.contains("AuthError"));
    assert!(d_ts.contains("RateLimitError"));
    assert!(d_ts.contains("DomainError"));

    // A router WITHOUT call context emits no context block.
    let (_, plain_types) = Router::<()>::new()
        .procedure(
            "ping",
            Procedure::builder::<Infallible>().query(|(), _: ()| async { Ok("pong") }),
        )
        .build()
        .unwrap();
    let plain = rspc::Typescript::default().export(&plain_types).unwrap();
    assert!(!plain.contains("context:"));
    assert!(!plain.contains("middlewareError"));
}

#[test]
fn router_layers_and_transforms_share_context_errors_policies_and_factory_identity() {
    use rspc::ProcedureExt;
    fn profile() -> rspc::Query<AuthedCtx, u32, String, DomainError> {
        Procedure::builder::<DomainError>()
            .with(optional_tenant())
            .with(Layer::transform(
                |ctx: AuthedCtx, id: u32, next| async move {
                    let result = next.exec(ctx, id + 1).await?;
                    Ok(result.map(|name: String| format!("user:{name}")))
                },
            ))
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
    #[derive(rspc::Tag)]
    enum ProfileTag {
        Profile,
    }
    fn edit() -> rspc::Mutation<BaseCtx, (), (), String> {
        Procedure::builder::<String>()
            .mutation(|_, _| async { Ok(()) })
            .writes([ProfileTag::Profile])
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
    assert_eq!(info.context.len(), 2);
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
        let alice = caller
            .with_context::<AuthToken>("tok_alice")
            .with_context::<TenantId>("org_a");
        assert_eq!(
            alice.call(ctx.clone(), profile.at(0)).await.unwrap(),
            "user:alice:org_a:1"
        );
        assert!(matches!(
            caller.call(ctx.clone(), profile.at(0)).await,
            Err(TestError::BadContext {
                key: Some(k),
                reason: ContextErrorReason::Missing,
                ..
            }) if k == "auth"
        ));
        assert!(matches!(
            caller
                .with_context::<AuthToken>("tok_forbidden")
                .call(ctx.clone(), profile.at(0))
                .await,
            Err(TestError::Middleware { status: 403, .. })
        ));
        assert!(matches!(
            alice.call(ctx.clone(), profile.at(1)).await,
            Err(TestError::Middleware { status: 429, .. })
        ));
        assert!(matches!(
            alice.call(ctx.clone(), profile.at(2)).await,
            Err(TestError::Domain(DomainError::NotFound))
        ));
        let res = caller.mutation_fresh(ctx, edit, ()).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["ProfileTag/Profile"]);
    });
}

#[cfg(feature = "typescript")]
#[test]
fn generated_manifest_matches_serde_and_the_client_fixture() {
    use std::collections::BTreeMap;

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
    #[derive(rspc::Tag)]
    enum ManifestTag {
        Tree,
    }
    let private = Router::new()
        .then(authenticate)
        .register("get.tree", get)
        .procedure(
            "save",
            Procedure::builder::<String>()
                .with(optional_tenant())
                .mutation(|_, _: ()| async { Ok(()) })
                .writes([ManifestTag::Tree]),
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
    assert!(read.context[0].required);
    assert!(!read.context[1].required);
    assert!(ops[3].invalidates);
    let caller = TestCaller::from_procedures(procedures).with_context::<AuthToken>("tok_alice");
    let mut request = json!({
        "value": {"draft": "root"},
        "children": [{"value": {"draft": "leaf", "count": 255}, "children": []}]
    });
    let run = |input: &Value| {
        futures_executor::block_on(caller.query_by_key::<_, Value, Value>(
            BaseCtx::default(),
            &read.key,
            input,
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

    let exporter = Typescript::default().with_http_context(BTreeMap::from([
        (
            "auth".to_owned(),
            rspc::HttpContextBinding {
                header: "authorization".to_owned(),
                scheme: "bearer",
                sensitive: true,
            },
        ),
        (
            "tenant".to_owned(),
            rspc::HttpContextBinding {
                header: "x-tenant-id".to_owned(),
                scheme: "header",
                sensitive: false,
            },
        ),
    ]));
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
