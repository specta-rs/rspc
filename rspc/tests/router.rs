use std::fmt;

use rspc::{Procedure, ProcedureError, Router};
use serde::Serialize;
use specta::Type;

#[test]
fn errors() {
    let router = <Router>::new()
        .procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        )
        .procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        );

    assert_eq!(
        format!("{:?}", router.build().unwrap_err()),
        "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:12:13 Duplicate: rspc/tests/router.rs:14:10\n]"
    );

    let router = <Router>::new()
        .procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        )
        .merge(<Router>::new().procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        ));

    assert_eq!(format!("{:?}", router.build().unwrap_err()), "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:31:13 Duplicate: rspc/tests/router.rs:27:13\n]");

    let router = <Router>::new()
        .nest(
            "abc",
            <Router>::new().procedure(
                "kjl",
                Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
            ),
        )
        .nest(
            "abc",
            <Router>::new().procedure(
                "def",
                Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
            ),
        );

    assert_eq!(format!("{:?}", router.build().unwrap_err()), "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:41:17 Duplicate: rspc/tests/router.rs:44:10\n]");
}

#[test]
fn setup_runs_router_first_then_procedures_in_key_order() {
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));

    let procedure = || {
        Procedure::builder()
            .setup({
                let seen = seen.clone();
                move |_state, meta| {
                    seen.lock()
                        .unwrap()
                        .push(format!("procedure:{}", meta.name()))
                }
            })
            .query(|_, _: ()| async { Ok::<_, Infallible>(()) })
    };

    let router = <Router>::new()
        .setup({
            let seen = seen.clone();
            move |_state| seen.lock().unwrap().push("router".to_string())
        })
        .nest(
            "users",
            <Router>::new()
                // Registered out of order to assert procedure setup runs in sorted key order.
                .procedure("list", procedure())
                .procedure("get", procedure()),
        );

    router.build().unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "router".to_string(),
            "procedure:users.get".to_string(),
            "procedure:users.list".to_string(),
        ]
    );
}

#[derive(Type, Debug)]
pub enum Infallible {}

impl fmt::Display for Infallible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl Serialize for Infallible {
    fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        unreachable!()
    }
}

impl std::error::Error for Infallible {}

impl rspc::Error for Infallible {
    fn into_procedure_error(self) -> ProcedureError {
        unreachable!()
    }
}

#[test]
fn policy_precedence_root_nested_merged_and_procedure() {
    use std::{sync::Arc, time::Duration};

    use rspc_procedure::ConcurrencyLimit;

    let make_mut = || Procedure::builder().mutation(|_, _: ()| async { Ok::<_, Infallible>(()) });

    // Grandchild router sets its own timeout & supervise_mutations, inherits response_limit & cap.
    let grandchild = <Router>::new()
        .procedure("leaf", make_mut())
        .timeout(Some(Duration::from_secs(3)))
        .supervise_mutations(false);

    // Nested child sets defaults (registered AFTER procedures to prove order independence),
    // and includes one procedure that explicitly opts out of every outer setting.
    let billing = <Router>::new()
        .procedure("charge", make_mut())
        .procedure("refund", make_mut())
        .procedure(
            "preview",
            make_mut()
                .timeout(None)
                .response_limit(None)
                .supervise_mutations(false)
                .max_concurrent_mutations(None),
        )
        .procedure(
            "reconcile",
            Procedure::builder()
                .timeout(Some(Duration::from_secs(120)))
                .response_limit(Some(4096))
                .supervise_mutations(true)
                .max_concurrent_mutations(Some(1))
                .mutation(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        )
        .nest("stripe", grandchild)
        .timeout(Some(Duration::from_secs(60)))
        .response_limit(Some(2048))
        .supervise_mutations(true)
        .max_concurrent_mutations(Some(4));

    // Merged child sets its own defaults and overrides root for its procedures.
    let merged_override = <Router>::new()
        .supervise_mutations(true)
        .max_concurrent_mutations(Some(2))
        .procedure("merged_a", make_mut())
        .procedure("merged_b", make_mut());

    // Merged child with NO settings inherits from root.
    let merged_inherit = <Router>::new().procedure("merged_plain", make_mut());

    // Root sets defaults AFTER nest/merge to prove order independence.
    let root = <Router>::new()
        .procedure("root_mut", make_mut())
        .nest("billing", billing)
        .merge(merged_override)
        .merge(merged_inherit)
        .timeout(Some(Duration::from_secs(10)))
        .response_limit(Some(512))
        .supervise_mutations(false)
        .max_concurrent_mutations(Some(16));

    let (procs, _) = root.build().unwrap();

    // 1. Root procedure inherits root defaults.
    let root_p = procs.get("root_mut").unwrap().policy();
    assert_eq!(root_p.timeout, Some(Some(Duration::from_secs(10))));
    assert_eq!(root_p.response_limit, Some(Some(512)));
    assert_eq!(root_p.supervise_mutations, Some(false));
    let root_lim = match &root_p.max_concurrent_mutations {
        ConcurrencyLimit::Limited(l) => {
            assert_eq!(l.limit(), 16);
            Arc::clone(l)
        }
        other => panic!("expected root limiter, got {other:?}"),
    };

    // 2. Merged child without its own settings inherits root defaults AND shares root's limiter.
    let plain_p = procs.get("merged_plain").unwrap().policy();
    assert_eq!(plain_p.timeout, Some(Some(Duration::from_secs(10))));
    assert_eq!(plain_p.supervise_mutations, Some(false));
    match &plain_p.max_concurrent_mutations {
        ConcurrencyLimit::Limited(l) => assert!(Arc::ptr_eq(l, &root_lim)),
        other => panic!("expected shared root limiter, got {other:?}"),
    }

    // 3. Merged child with its own settings overrides root and shares its own limiter across siblings.
    let ma = procs.get("merged_a").unwrap().policy();
    let mb = procs.get("merged_b").unwrap().policy();
    assert_eq!(ma.timeout, Some(Some(Duration::from_secs(10)))); // inherited from root
    assert_eq!(ma.supervise_mutations, Some(true)); // overridden by merged child
    match (&ma.max_concurrent_mutations, &mb.max_concurrent_mutations) {
        (ConcurrencyLimit::Limited(la), ConcurrencyLimit::Limited(lb)) => {
            assert_eq!(la.limit(), 2);
            assert!(Arc::ptr_eq(la, lb));
            assert!(!Arc::ptr_eq(la, &root_lim));
        }
        other => panic!("expected shared merged limiter, got {other:?}"),
    }

    // 4. Nested child overrides root, and sibling procedures share one limiter.
    let charge = procs.get("billing.charge").unwrap().policy();
    let refund = procs.get("billing.refund").unwrap().policy();
    assert_eq!(charge.timeout, Some(Some(Duration::from_secs(60))));
    assert_eq!(charge.response_limit, Some(Some(2048)));
    assert_eq!(charge.supervise_mutations, Some(true));
    let billing_lim = match (
        &charge.max_concurrent_mutations,
        &refund.max_concurrent_mutations,
    ) {
        (ConcurrencyLimit::Limited(lc), ConcurrencyLimit::Limited(lr)) => {
            assert_eq!(lc.limit(), 4);
            assert!(Arc::ptr_eq(lc, lr));
            assert!(!Arc::ptr_eq(lc, &root_lim));
            Arc::clone(lc)
        }
        other => panic!("expected shared billing limiter, got {other:?}"),
    };

    // 5. Grandchild overrides billing on timeout & supervise_mutations, inherits billing's
    //    response_limit and shared billing limiter!
    let leaf = procs.get("billing.stripe.leaf").unwrap().policy();
    assert_eq!(leaf.timeout, Some(Some(Duration::from_secs(3))));
    assert_eq!(leaf.supervise_mutations, Some(false));
    assert_eq!(leaf.response_limit, Some(Some(2048)));
    match &leaf.max_concurrent_mutations {
        ConcurrencyLimit::Limited(l) => assert!(Arc::ptr_eq(l, &billing_lim)),
        other => panic!("expected inherited billing limiter, got {other:?}"),
    }

    // 6. Procedure explicit opt-outs override nested router & root defaults.
    let preview = procs.get("billing.preview").unwrap().policy();
    assert_eq!(preview.timeout, Some(None));
    assert_eq!(preview.response_limit, Some(None));
    assert_eq!(preview.supervise_mutations, Some(false));
    assert!(matches!(
        preview.max_concurrent_mutations,
        ConcurrencyLimit::Unlimited
    ));

    // 7. Procedure explicit settings override nested router & get their own dedicated limiter.
    let reconcile = procs.get("billing.reconcile").unwrap().policy();
    assert_eq!(reconcile.timeout, Some(Some(Duration::from_secs(120))));
    assert_eq!(reconcile.response_limit, Some(Some(4096)));
    assert_eq!(reconcile.supervise_mutations, Some(true));
    match &reconcile.max_concurrent_mutations {
        ConcurrencyLimit::Limited(l) => {
            assert_eq!(l.limit(), 1);
            assert!(!Arc::ptr_eq(l, &billing_lim));
        }
        other => panic!("expected dedicated procedure limiter, got {other:?}"),
    }
}

#[test]
#[should_panic(expected = "router timeout must be greater than zero")]
fn router_zero_timeout_is_rejected() {
    let _ = <Router>::new().timeout(Some(std::time::Duration::ZERO));
}

#[test]
#[should_panic(expected = "response_limit must be greater than zero")]
fn router_zero_response_limit_is_rejected() {
    let _ = <Router>::new().response_limit(Some(0));
}

#[test]
#[should_panic(expected = "max_concurrent_mutations must be greater than zero")]
fn router_zero_max_concurrent_mutations_is_rejected() {
    let _ = <Router>::new().max_concurrent_mutations(Some(0));
}

#[test]
fn builtin_infallible_and_string_error_impls_and_from_value_work() {
    use std::convert::Infallible as StdInfallible;

    use rspc::{ResolverError, TestCaller, TestError};

    let router = <Router>::new()
        .procedure(
            "ping",
            Procedure::builder::<StdInfallible>().query(|_, _: ()| async { Ok("pong") }),
        )
        .procedure(
            "check",
            Procedure::builder::<String>().query(|_, ok: bool| async move {
                if ok {
                    Ok("good")
                } else {
                    Err("bad request".to_string())
                }
            }),
        );

    let (procs, types) = router.build().unwrap();
    let caller = TestCaller::from_procedures(procs);

    futures_executor::block_on(async {
        let pong: String = caller
            .query::<_, String, serde_json::Value>((), "ping", &())
            .await
            .unwrap();
        assert_eq!(pong, "pong");

        let ok: String = caller
            .query::<_, String, String>((), "check", &true)
            .await
            .unwrap();
        assert_eq!(ok, "good");

        let err = caller
            .query::<_, String, String>((), "check", &false)
            .await
            .unwrap_err();
        assert!(matches!(err, TestError::Domain(msg) if msg == "bad request"));
    });

    // `ResolverError::from_value` requires no dummy source error type parameter.
    let re = ResolverError::from_value("simple");
    assert!(re.error().is_none());

    #[cfg(feature = "typescript")]
    {
        let ts = rspc::Typescript::default().export(&types).unwrap();
        assert!(
            ts.contains("error: never"),
            "Infallible should export as never:\n{ts}"
        );
        assert!(
            ts.contains("error: string"),
            "String should export as string:\n{ts}"
        );
    }
    #[cfg(not(feature = "typescript"))]
    let _ = types;
}

#[test]
fn middleware_extension_and_builder_setup_hooks_all_run_in_registration_order() {
    use std::{
        convert::Infallible as StdInfallible,
        sync::{Arc, Mutex},
    };

    use rspc::{middleware::Layer, Extension};

    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let push = |label: &'static str| {
        let log = Arc::clone(&log);
        move |_state: &mut rspc::State, meta: rspc::ProcedureMeta| {
            log.lock().unwrap().push(format!("{label}:{}", meta.name()));
        }
    };

    let mw_a =
        Layer::transform(|ctx: (), input: (), next| async move { next.exec(ctx, input).await })
            .setup(push("mw_a_1"))
            .setup(push("mw_a_2"));

    let ext = Extension::new().setup(push("ext_1")).setup(push("ext_2"));

    let mw_b =
        Layer::transform(|ctx: (), input: (), next| async move { next.exec(ctx, input).await })
            .setup(push("mw_b_1"))
            .setup(push("mw_b_2"));

    let router = <Router>::new().nest(
        "api",
        <Router>::new().procedure(
            "run",
            Procedure::builder::<StdInfallible>()
                .with(mw_a)
                .with(ext)
                .with(mw_b)
                .setup(push("proc_1"))
                .setup(push("proc_2"))
                .query(|_, _: ()| async { Ok(()) }),
        ),
    );

    router.build().unwrap();

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "mw_a_1:api.run",
            "mw_a_2:api.run",
            "ext_1:api.run",
            "ext_2:api.run",
            "mw_b_1:api.run",
            "mw_b_2:api.run",
            "proc_1:api.run",
            "proc_2:api.run",
        ]
    );
}

#[test]
fn router_rejects_invalid_keys_prefix_overlaps_and_flattened_collisions() {
    use std::convert::Infallible as StdInfallible;

    use rspc::RouterBuildError;

    let dummy = || Procedure::builder::<StdInfallible>().query(|_, _: ()| async { Ok(()) });

    for bad_key in [
        "",
        ".leading",
        "trailing.",
        "double..dot",
        "slash/key",
        "then",
        "users.then",
        "toJSON",
        "toString",
        "valueOf",
        "__proto__",
        "constructor",
        "prototype",
    ] {
        let errs = <Router>::new()
            .procedure(bad_key, dummy())
            .build()
            .unwrap_err();
        assert!(
            matches!(&errs[..], [RouterBuildError::InvalidProcedureKey { .. }]),
            "expected InvalidProcedureKey for '{bad_key}', got {errs:?}"
        );

        let nest_errs = <Router>::new()
            .nest(bad_key, <Router>::new().procedure("ok", dummy()))
            .build()
            .unwrap_err();
        assert!(
            matches!(
                &nest_errs[..],
                [RouterBuildError::InvalidProcedureKey { .. }]
            ),
            "expected InvalidProcedureKey for nest prefix '{bad_key}', got {nest_errs:?}"
        );
    }

    // Merge prefix overlap (`["users"]` vs `["users", "get"]`) must return error, not panic!
    let overlap_errs = <Router>::new()
        .procedure("users", dummy())
        .merge(<Router>::new().nest("users", <Router>::new().procedure("get", dummy())))
        .build()
        .unwrap_err();
    assert!(
        matches!(
            &overlap_errs[..],
            [RouterBuildError::DuplicateProcedureKey { .. }]
        ),
        "expected DuplicateProcedureKey for prefix overlap, got {overlap_errs:?}"
    );

    // Flattened wire key collision (`"users.get"` vs `nest("users", "get")`) must return error!
    let flat_errs = <Router>::new()
        .procedure("users.get", dummy())
        .nest("users", <Router>::new().procedure("get", dummy()))
        .build()
        .unwrap_err();
    assert!(
        matches!(
            &flat_errs[..],
            [RouterBuildError::DuplicateProcedureKey { .. }]
        ),
        "expected DuplicateProcedureKey for flattened collision, got {flat_errs:?}"
    );
}

#[test]
fn same_context_layers_cover_the_group_and_leave_parent_siblings_alone() {
    use rspc::{middleware::Layer, LayeredRouter, TestCaller, TestError};

    let read = || Procedure::builder::<String>().query(|_: (), _: ()| async { Ok(7u32) });
    let group: LayeredRouter = Router::new()
        .procedure("first", read())
        .procedure("second", read())
        .with(|| Layer::<(), (), (), String>::map(|_, _| async { Err("denied".into()) }));
    let caller = TestCaller::new(Router::new().merge(group).procedure("public", read())).unwrap();
    futures_executor::block_on(async {
        for name in ["first", "second"] {
            assert!(matches!(
                caller.query::<_, u32, String>((), name, &()).await,
                Err(TestError::Middleware { .. })
            ));
        }
        assert_eq!(
            caller
                .query::<_, u32, String>((), "public", &())
                .await
                .unwrap(),
            7
        );
    });
}
