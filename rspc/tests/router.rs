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

    assert_eq!(
        format!("{:?}", router.build().unwrap_err()),
        "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:31:13 Duplicate: rspc/tests/router.rs:27:13\n]"
    );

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

    assert_eq!(
        format!("{:?}", router.build().unwrap_err()),
        "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:44:17 Duplicate: rspc/tests/router.rs:47:10\n]"
    );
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

    let plan = router.compile().unwrap();
    assert_eq!(plan.contract().procedures().len(), 2);
    assert!(seen.lock().unwrap().is_empty());
    let _ = plan.bind();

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

    let plan = root.compile().unwrap();
    let planned = plan.policies().collect::<std::collections::HashMap<_, _>>();
    assert_eq!(planned["billing.preview"].response_limit, Some(None));
    assert_eq!(planned["merged_plain"].response_limit, Some(Some(512)));
    let ConcurrencyLimit::Limited(planned_cap) =
        &planned["billing.stripe.leaf"].max_concurrent_mutations
    else {
        panic!("expected inherited cap before binding");
    };
    let planned_cap = Arc::clone(planned_cap);
    let (procs, _) = plan.bind();

    // Each group shares one limiter. Check the effective settings and the
    // limiter identity independently, including explicit opt-outs.
    let check = |key: &str, seconds: u64, bytes, supervise, cap| {
        let policy = procs[key].policy();
        assert_eq!(
            policy.timeout,
            Some(Some(Duration::from_secs(seconds))),
            "{key}"
        );
        assert_eq!(policy.response_limit, Some(Some(bytes)), "{key}");
        assert_eq!(policy.supervise_mutations, Some(supervise), "{key}");
        let ConcurrencyLimit::Limited(limiter) = &policy.max_concurrent_mutations else {
            panic!("expected a limiter for {key}");
        };
        assert_eq!(limiter.limit(), cap, "{key}");
        Arc::clone(limiter)
    };

    let root = check("root_mut", 10, 512, false, 16);
    let inherited = check("merged_plain", 10, 512, false, 16);
    let merged = check("merged_a", 10, 512, true, 2);
    let sibling = check("merged_b", 10, 512, true, 2);
    let charge = check("billing.charge", 60, 2048, true, 4);
    let refund = check("billing.refund", 60, 2048, true, 4);
    let leaf = check("billing.stripe.leaf", 3, 2048, false, 4);
    let reconcile = check("billing.reconcile", 120, 4096, true, 1);

    assert!(Arc::ptr_eq(&root, &inherited));
    assert!(Arc::ptr_eq(&merged, &sibling));
    assert!(Arc::ptr_eq(&charge, &refund));
    assert!(Arc::ptr_eq(&charge, &leaf));
    assert!(Arc::ptr_eq(&planned_cap, &leaf));
    assert!(!Arc::ptr_eq(&root, &merged));
    assert!(!Arc::ptr_eq(&root, &charge));
    assert!(!Arc::ptr_eq(&charge, &reconcile));

    let preview = procs["billing.preview"].policy();
    assert_eq!(preview.timeout, Some(None));
    assert_eq!(preview.response_limit, Some(None));
    assert_eq!(preview.supervise_mutations, Some(false));
    assert!(matches!(
        preview.max_concurrent_mutations,
        ConcurrencyLimit::Unlimited
    ));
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
            .query_by_key::<_, String, serde_json::Value>((), "ping", &())
            .await
            .unwrap();
        assert_eq!(pong, "pong");

        let ok: String = caller
            .query_by_key::<_, String, String>((), "check", &true)
            .await
            .unwrap();
        assert_eq!(ok, "good");

        let err = caller
            .query_by_key::<_, String, String>((), "check", &false)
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

    use rspc::{Extension, middleware::Layer};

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
                .query(|_, _: ()| async { Ok(()) })
                .with(Extension::new().setup(push("after_1")))
                .with(Extension::new().setup(push("after_2"))),
        ),
    );

    let plan = router.compile().unwrap();
    assert!(log.lock().unwrap().is_empty());
    let _ = plan.bind();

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
            "after_1:api.run",
            "after_2:api.run",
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
    let collision = || {
        <Router>::new()
            .setup(|_| panic!("invalid routes must not run setup"))
            .procedure("users.get", dummy())
            .nest("users", <Router>::new().procedure("get", dummy()))
    };
    let flat_errs = collision().compile().unwrap_err();
    assert_eq!(flat_errs, collision().build().unwrap_err());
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
    use rspc::{LayeredRouter, TestCaller, TestError, middleware::Layer};

    let read = || Procedure::builder::<String>().query(|_: (), _: ()| async { Ok(7u32) });
    let group: LayeredRouter = Router::new()
        .procedure("first", read())
        .procedure("second", read())
        .with(|| Layer::<(), (), (), String>::map(|_, _| async { Err("denied".into()) }));
    let caller = TestCaller::new(Router::new().merge(group).procedure("public", read())).unwrap();
    futures_executor::block_on(async {
        for name in ["first", "second"] {
            assert!(matches!(
                caller.query_by_key::<_, u32, String>((), name, &()).await,
                Err(TestError::Middleware { .. })
            ));
        }
        assert_eq!(
            caller
                .query_by_key::<_, u32, String>((), "public", &())
                .await
                .unwrap(),
            7
        );
    });
}

#[test]
fn bind_with_state_shares_initial_values_with_setup_and_calls() {
    use rspc::{State, TestCaller, middleware::Layer, mutation, query};

    async fn read(value: u32) -> Result<u32, String> {
        Ok(value)
    }
    async fn write(_: u32) -> Result<(), String> {
        Ok(())
    }
    fn service() -> Layer<(), u32, (), String> {
        Layer::around(|(), (), meta, next| async move {
            Ok(next.exec(*meta.state().get::<u32>().unwrap()).await?)
        })
    }

    #[derive(rspc::Tag)]
    enum PlanTag {
        Read,
    }
    let plan = Router::new()
        .then(service)
        .setup(|state| {
            assert_eq!(query(read).reference().key(state), Some("items.read"));
            *state.get_mut::<u32>().unwrap() += 1;
        })
        .nest("items", Router::new().query("read", read))
        .merge(
            Router::new().procedure(
                "write",
                mutation(write)
                    .writes([PlanTag::Read])
                    .setup(|state, meta| {
                        assert_eq!(meta.name(), "write");
                        *state.get_mut::<u32>().unwrap() += 1;
                    }),
            ),
        )
        .compile()
        .unwrap();
    let info = plan.contract().procedures();
    assert_eq!(info[0].key, "items.read");
    assert_eq!(info[0].middleware_errors.len(), 1);
    assert_eq!(info[1].key, "write");

    let mut state = State::default();
    state.insert(40u32);
    let (procedures, _) = plan.bind_with_state(state);
    let caller = TestCaller::from_procedures(procedures);
    futures_executor::block_on(async {
        assert_eq!(caller.query((), read, ()).await.unwrap(), 42);
        let res = caller.mutation_fresh((), write, ()).await.unwrap();
        assert_eq!(res.change.unwrap().tags, ["PlanTag/Read"]);
    });
}

#[cfg(feature = "typescript")]
#[test]
fn exporting_a_plan_needs_no_setup_and_matches_build() {
    use rspc::{Typescript, query};
    use std::{cell::Cell, rc::Rc};

    async fn echo(_: (), value: String) -> Result<String, String> {
        Ok(value)
    }

    let setups = Rc::new(Cell::new(0));
    let routes = || {
        let root = setups.clone();
        let procedure = setups.clone();
        Router::new()
            .single_flight(true)
            .setup(move |_| root.set(root.get() + 1))
            .nest(
                "api",
                Router::new().procedure(
                    "echo",
                    query(echo).setup(move |_, _| procedure.set(procedure.get() + 1)),
                ),
            )
    };

    let ts = Typescript::default();
    let plan = routes().compile().unwrap();
    let bindings = ts.export(plan.contract()).unwrap();
    assert!(bindings.contains(r#"queries: [["api","echo"]]"#));
    drop(plan);
    assert_eq!(setups.get(), 0);

    let plan = routes().compile().unwrap();
    assert_eq!(ts.export(plan.contract()).unwrap(), bindings);
    assert_eq!(setups.get(), 0);
    let (_, types) = plan.bind();
    assert_eq!(setups.get(), 2);
    assert_eq!(ts.export(&types).unwrap(), bindings);
    let (_, built) = routes().build().unwrap();
    assert_eq!(setups.get(), 4);
    assert_eq!(ts.export(&built).unwrap(), bindings);
}
