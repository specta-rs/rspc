#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use rspc::{Procedure, ProcedureError, ResolverError, Router, TestCaller};
use rspc_devtools::{
    DEVTOOLS_PROCEDURE_KEY, DEVTOOLS_SCHEMA_KEY, DEVTOOLS_STATS_KEY, DEVTOOLS_TRACES_KEY, Devtools,
    DevtoolsSchema, ProcedureStats, TraceEntry, TraceFilter, procedure_schema_bundle,
};
use rspc_procedure::{CallEvent, CallOutcome, ProcedureKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    NotFound { id: u32 },
    Forbidden,
}

impl rspc::Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

/// A user profile record.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct UserProfile {
    /// Unique numeric user id.
    id: u32,
    name: String,
    #[serde(default)]
    nickname: Option<String>,
    tags: BTreeSet<String>,
    scores: [f64; 3],
    meta: BTreeMap<String, i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct TreeNode {
    label: String,
    children: Vec<TreeNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
enum Role {
    Admin,
    Member,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(tag = "kind")]
enum InternalEvent {
    Ping,
    Message { text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(tag = "type", content = "payload")]
enum AdjacentEvent {
    Heartbeat,
    Metric(u32),
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(untagged)]
enum StringOrInt {
    Text(String),
    Number(i32),
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
enum ExternalShape {
    Empty,
    Wrapped(String),
    Named { x: i32, y: i32 },
}

mod alpha {
    use super::*;
    #[derive(Debug, Clone, Serialize, Deserialize, Type)]
    pub struct Item {
        pub alpha_id: u32,
    }
}

mod beta {
    use super::*;
    #[derive(Debug, Clone, Serialize, Deserialize, Type)]
    pub struct Item {
        pub beta_label: String,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct LoginInput {
    username: String,
    password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct LoginOutput {
    ok: bool,
    access_token: String,
}

fn build_demo_router() -> Router<()> {
    let billing = Router::<()>::new()
        .timeout(Some(Duration::from_millis(250)))
        .supervise_mutations(true)
        .max_concurrent_mutations(Some(4))
        .procedure(
            "charge",
            Procedure::builder::<AppError>()
                .response_limit(Some(4096))
                .mutation(|_, amount: u32| async move {
                    if amount == 0 {
                        return Err(AppError::Forbidden);
                    }
                    Ok(amount)
                }),
        )
        .procedure(
            "uncapped",
            Procedure::builder::<AppError>()
                .timeout(None)
                .response_limit(None)
                .max_concurrent_mutations(None)
                .mutation(|_, _: ()| async move { Ok("ok".to_string()) }),
        );

    Router::<()>::new()
        .procedure(
            "users.get",
            Procedure::builder::<AppError>().query(|_, id: u32| async move {
                if id == 0 {
                    return Err(AppError::NotFound { id });
                }
                Ok(UserProfile {
                    id,
                    name: format!("user-{id}"),
                    nickname: None,
                    tags: BTreeSet::from(["rust".to_string()]),
                    scores: [1.0, 2.0, 3.0],
                    meta: BTreeMap::from([("level".to_string(), 7)]),
                })
            }),
        )
        .procedure(
            "users.list",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                Ok(Page {
                    items: vec![Role::Admin, Role::Member],
                    next_cursor: None,
                })
            }),
        )
        .procedure(
            "shapes.all",
            Procedure::builder::<AppError>().query(
                |_,
                 _: (
                    TreeNode,
                    InternalEvent,
                    AdjacentEvent,
                    StringOrInt,
                    ExternalShape,
                    alpha::Item,
                    beta::Item,
                )| async move { Ok(()) },
            ),
        )
        .procedure(
            "auth.login",
            Procedure::builder::<AppError>().mutation(|_, input: LoginInput| async move {
                Ok(LoginOutput {
                    ok: !input.username.is_empty(),
                    access_token: "live_secret_token_xyz".to_string(),
                })
            }),
        )
        .procedure(
            "boom",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                panic!("SECRET_DB_CRASH: connection refused");
                #[allow(unreachable_code)]
                Ok::<String, AppError>(String::new())
            }),
        )
        .procedure(
            "ticks",
            Procedure::builder::<AppError>().subscription(|_, count: u32| async move {
                Ok(futures_util::stream::iter(
                    (0..count).map(Ok::<_, AppError>),
                ))
            }),
        )
        .nest("billing", billing)
}

#[test]
fn schema_conversion_covers_structs_enums_tags_generics_recursive_collision_policies_and_sources() {
    let (procedures, types) = build_demo_router().build().unwrap();
    let (_procedures, handle) = Devtools::new(procedures, &types).mount();
    let schema = handle.schema();

    assert_eq!(schema.protocol, "rspc-v3");
    assert_eq!(schema.procedure_count, 8);
    assert_eq!(schema.procedures.len(), 8);

    // Source locations point into this test file with real non-zero lines.
    let users_get = schema
        .procedures
        .iter()
        .find(|p| p.key == "users.get")
        .unwrap();
    assert_eq!(users_get.kind, "query");
    assert!(
        users_get.source.file.ends_with("devtools.rs"),
        "unexpected source file: {}",
        users_get.source.file
    );
    assert!(users_get.source.line > 0);
    assert_eq!(
        users_get.input_schema,
        json!({ "type": "integer", "minimum": 0 })
    );
    assert_eq!(
        users_get.output_schema,
        json!({ "$ref": "#/$defs/UserProfile" })
    );
    assert_eq!(
        users_get.error_schema,
        json!({ "$ref": "#/$defs/AppError" })
    );

    // Struct fields, docs, fixed array, unique set, map.
    let profile_def = schema.defs.get("UserProfile").unwrap();
    assert_eq!(profile_def["type"], "object");
    assert_eq!(profile_def["description"], "A user profile record.");
    assert_eq!(
        profile_def["properties"]["id"]["description"],
        "Unique numeric user id."
    );
    assert_eq!(profile_def["properties"]["tags"]["uniqueItems"], true);
    assert_eq!(profile_def["properties"]["scores"]["minItems"], 3);
    assert_eq!(profile_def["properties"]["scores"]["maxItems"], 3);
    assert_eq!(
        profile_def["properties"]["meta"],
        json!({ "type": "object", "additionalProperties": { "type": "integer" } })
    );

    // Generic `Page<Role>` expanded cleanly and references `Role`.
    let users_list = schema
        .procedures
        .iter()
        .find(|p| p.key == "users.list")
        .unwrap();
    assert_eq!(users_list.output_schema["type"], "object");
    assert_eq!(
        users_list.output_schema["properties"]["items"]["items"],
        json!({ "$ref": "#/$defs/Role" })
    );
    assert_eq!(
        schema.defs.get("Role").unwrap(),
        &json!({ "type": "string", "enum": ["Admin", "Member"] })
    );

    // Recursive `TreeNode`, all serde enum tag styles, and colliding `Item` types.
    let tree_def = schema.defs.get("TreeNode").unwrap();
    assert_eq!(
        tree_def["properties"]["children"]["items"],
        json!({ "$ref": "#/$defs/TreeNode" })
    );

    let internal_def = schema.defs.get("InternalEvent").unwrap();
    assert!(internal_def["oneOf"].is_array());
    assert_eq!(
        internal_def["oneOf"][0]["properties"]["kind"]["const"],
        "Ping"
    );
    assert_eq!(
        internal_def["oneOf"][1]["properties"]["kind"]["const"],
        "Message"
    );
    assert_eq!(
        internal_def["oneOf"][1]["properties"]["text"]["type"],
        "string"
    );

    let adjacent_def = schema.defs.get("AdjacentEvent").unwrap();
    assert_eq!(
        adjacent_def["oneOf"][0]["properties"]["type"]["const"],
        "Heartbeat"
    );
    assert_eq!(
        adjacent_def["oneOf"][1]["properties"]["type"]["const"],
        "Metric"
    );
    assert_eq!(
        adjacent_def["oneOf"][1]["properties"]["payload"]["type"],
        "integer"
    );

    let untagged_def = schema.defs.get("StringOrInt").unwrap();
    assert_eq!(
        untagged_def,
        &json!({ "anyOf": [{ "type": "string" }, { "type": "integer" }] })
    );

    let external_def = schema.defs.get("ExternalShape").unwrap();
    assert_eq!(external_def["oneOf"][0], json!({ "const": "Empty" }));
    assert_eq!(
        external_def["oneOf"][1]["properties"]["Wrapped"],
        json!({ "type": "string" })
    );

    // Both `alpha::Item` and `beta::Item` preserved without overwriting each other!
    let item1 = schema.defs.get("Item").unwrap();
    let item2 = schema.defs.get("Item_2").unwrap();
    let has_alpha = item1["properties"].get("alpha_id").is_some()
        || item2["properties"].get("alpha_id").is_some();
    let has_beta = item1["properties"].get("beta_label").is_some()
        || item2["properties"].get("beta_label").is_some();
    assert!(has_alpha && has_beta, "colliding Item defs must both exist");

    // Policies reflected accurately, including explicit opt-outs.
    let charge = schema
        .procedures
        .iter()
        .find(|p| p.key == "billing.charge")
        .unwrap();
    assert_eq!(charge.policy.timeout_ms, Some(250));
    assert!(!charge.policy.timeout_disabled);
    assert_eq!(charge.policy.response_limit_bytes, Some(4096));
    assert_eq!(charge.policy.supervise_mutations, Some(true));
    assert_eq!(charge.policy.max_concurrent_mutations, Some(4));

    let uncapped = schema
        .procedures
        .iter()
        .find(|p| p.key == "billing.uncapped")
        .unwrap();
    assert_eq!(uncapped.policy.timeout_ms, None);
    assert!(uncapped.policy.timeout_disabled);
    assert_eq!(uncapped.policy.response_limit_bytes, None);
    assert!(uncapped.policy.response_limit_disabled);
    assert!(uncapped.policy.max_concurrent_mutations_unlimited);

    // `procedure_schema_bundle` includes ONLY transitive `$defs` needed by that procedure.
    let bundle = procedure_schema_bundle(schema, "users.get").unwrap();
    let bundle_defs = bundle["$defs"].as_object().unwrap();
    assert!(bundle_defs.contains_key("UserProfile"));
    assert!(bundle_defs.contains_key("AppError"));
    assert!(!bundle_defs.contains_key("TreeNode"));
    assert!(!bundle_defs.contains_key("InternalEvent"));
    assert!(procedure_schema_bundle(schema, "nonexistent").is_none());
}

#[test]
fn trace_store_redacts_secrets_enforces_ring_buffer_computes_percentiles_and_filters() {
    let (procedures, types) = build_demo_router().build().unwrap();
    let (_procedures, handle) = Devtools::new(procedures, &types)
        .capacity(4)
        .add_redact_key("custom_pin")
        .mount();
    let observer = handle.observer();

    let event = CallEvent {
        parent_trace_id: None,
        trace_id: 999,
        key: "users.get".into(),
        kind: ProcedureKind::Query,
        http_status: Some(200),
        duration: Duration::from_secs(1),
        items_emitted: 1,
        outcome: CallOutcome::Ok,
        input_json: None,
        output_json: None,
        internal_error: None,
    };
    // Self-traces must be ignored, skipped refreshes contribute only a trace.
    observer.on_call(CallEvent {
        key: DEVTOOLS_TRACES_KEY.into(),
        ..event.clone()
    });
    assert!(handle.traces(&TraceFilter::default()).is_empty());

    observer.on_call(CallEvent {
        parent_trace_id: Some(999),
        trace_id: 1000,
        http_status: None,
        items_emitted: 0,
        outcome: CallOutcome::RefreshSkipped,
        ..event.clone()
    });
    assert_eq!(
        handle.traces(&TraceFilter::default())[0].outcome,
        "refresh_skipped"
    );
    assert!(
        handle
            .traces(&TraceFilter {
                errors_only: Some(true),
                ..Default::default()
            })
            .is_empty()
    );
    assert!(handle.stats().is_empty());

    // Record 5 calls into capacity-4 ring buffer (trace 1 will be evicted).
    let durations_ms = [10u64, 20, 30, 40, 100];
    for (idx, ms) in durations_ms.iter().enumerate() {
        let trace_id = (idx + 1) as u64;
        let (key, outcome, input, output, internal_err) = match trace_id {
            2 => (
                "auth.login",
                CallOutcome::Ok,
                Some(
                    json!({
                        "username": "alice",
                        "password": "plain_password_123",
                        "nested": {
                            "api_key": "sk_live_secret",
                            "custom_pin": "9999",
                            "safe": "visible"
                        },
                        "items": [{ "token": "tok_secret" }]
                    })
                    .to_string(),
                ),
                Some(json!({ "ok": true, "access_token": "jwt_secret" }).to_string()),
                None,
            ),
            3 => (
                "auth.login",
                CallOutcome::BadInput,
                // Truncated/invalid JSON containing a sensitive key must NOT leak the secret!
                Some(r#"{"username":"bob","password":"truncated_secret_value"#.to_string()),
                None,
                None,
            ),
            4 => (
                "users.get",
                CallOutcome::DomainError,
                Some("0".to_string()),
                Some(json!({ "code": "NotFound", "detail": { "id": 0 } }).to_string()),
                None,
            ),
            5 => (
                "boom",
                CallOutcome::Internal,
                Some("null".to_string()),
                None,
                Some("panic: SECRET_DB_CRASH".to_string()),
            ),
            _ => (
                "users.get",
                CallOutcome::Ok,
                Some("1".to_string()),
                Some(json!({ "id": 1 }).to_string()),
                None,
            ),
        };
        observer.on_call(CallEvent {
            trace_id,
            key: key.into(),
            duration: Duration::from_millis(*ms),
            outcome,
            input_json: input,
            output_json: output,
            internal_error: internal_err,
            ..event.clone()
        });
    }

    // Ring buffer kept newest 4 (trace IDs 5, 4, 3, 2 in newest-first order).
    let all = handle.traces(&TraceFilter::default());
    let ids: Vec<u64> = all.iter().map(|t| t.trace_id).collect();
    assert_eq!(ids, vec![5, 4, 3, 2]);

    // Recursive secret redaction on trace 2.
    let t2 = &all[3];
    let t2_str = serde_json::to_string(t2).unwrap();
    assert!(!t2_str.contains("plain_password_123"));
    assert!(!t2_str.contains("sk_live_secret"));
    assert!(!t2_str.contains("9999"));
    assert!(!t2_str.contains("tok_secret"));
    assert!(!t2_str.contains("jwt_secret"));
    assert_eq!(t2.input.as_ref().unwrap()["username"], "alice");
    assert_eq!(t2.input.as_ref().unwrap()["password"], "[REDACTED]");
    assert_eq!(t2.input.as_ref().unwrap()["nested"]["safe"], "visible");
    assert_eq!(
        t2.input.as_ref().unwrap()["nested"]["custom_pin"],
        "[REDACTED]"
    );
    assert_eq!(t2.output.as_ref().unwrap()["access_token"], "[REDACTED]");

    // Truncated unparseable JSON containing `"password"` must NOT leak the secret.
    let t3 = &all[2];
    let t3_str = serde_json::to_string(t3).unwrap();
    assert!(!t3_str.contains("truncated_secret_value"));
    assert!(t3_str.contains("REDACTED"));

    // Source location attached to trace 5.
    assert!(
        all[0]
            .source
            .as_ref()
            .unwrap()
            .file
            .ends_with("devtools.rs")
    );

    // Filters: trace_id, key_prefix, outcome, errors_only, min_duration_ms (including exact boundary), limit.
    let by_id = handle.traces(&TraceFilter {
        trace_id: Some(4),
        ..Default::default()
    });
    assert_eq!(by_id.len(), 1);
    assert_eq!(by_id[0].key, "users.get");

    let by_outcome = handle.traces(&TraceFilter {
        outcome: Some("domain_error".to_string()),
        ..Default::default()
    });
    assert_eq!(by_outcome.len(), 1);
    assert_eq!(by_outcome[0].trace_id, 4);

    let auth_only = handle.traces(&TraceFilter {
        key_prefix: Some("auth.".to_string()),
        ..Default::default()
    });
    assert_eq!(auth_only.len(), 2);

    let errors_only = handle.traces(&TraceFilter {
        errors_only: Some(true),
        ..Default::default()
    });
    assert_eq!(errors_only.len(), 3);

    let exact_duration = handle.traces(&TraceFilter {
        min_duration_ms: Some(100.0),
        ..Default::default()
    });
    assert_eq!(exact_duration.len(), 1);
    assert_eq!(exact_duration[0].trace_id, 5);

    let limited = handle.traces(&TraceFilter {
        limit: Some(2),
        ..Default::default()
    });
    assert_eq!(limited.len(), 2);

    // Rolling stats across all recorded calls (including evicted trace 1 for `users.get`).
    let stats = handle.stats();
    let users_stats = stats.iter().find(|s| s.key == "users.get").unwrap();
    assert_eq!(users_stats.count, 2);
    assert_eq!(users_stats.ok_count, 1);
    assert_eq!(users_stats.domain_error_count, 1);
    assert_eq!(users_stats.failure_count, 0);
    assert!((users_stats.min_ms - 10.0).abs() < 0.01);
    assert!((users_stats.max_ms - 40.0).abs() < 0.01);
    assert!((users_stats.avg_ms - 25.0).abs() < 0.01);

    let boom_stats = stats.iter().find(|s| s.key == "boom").unwrap();
    assert_eq!(boom_stats.failure_count, 1);
    assert_eq!(
        boom_stats.last_error.as_deref(),
        Some("panic: SECRET_DB_CRASH")
    );

    // Explicit percentile & rolling-window cap verification (capacity=100, push 110 calls so first
    // 10 outliers at 1000ms evict and remaining 100 are 1..=100ms).
    let (procs_p, types_p) = build_demo_router().build().unwrap();
    let (_, handle_p) = Devtools::new(procs_p, &types_p)
        .capacity(100)
        .redact_keys(["only_custom_secret"])
        .mount();
    let obs_p = handle_p.observer();
    for trace_id in 1..=10 {
        obs_p.on_call(CallEvent {
            trace_id,
            ..event.clone()
        });
    }
    for ms in 1..=100u64 {
        obs_p.on_call(CallEvent {
            trace_id: ms + 10,
            duration: Duration::from_millis(ms),
            input_json: Some(
                json!({ "password": "kept_when_overridden", "only_custom_secret": "hidden" })
                    .to_string(),
            ),
            output_json: Some(r#"{"truncated_safe_preview":123"#.to_string()),
            ..event.clone()
        });
    }
    let p_stats = handle_p.stats();
    assert_eq!(p_stats[0].count, 110);
    assert!(
        (p_stats[0].p50_ms - 51.0).abs() < 0.01,
        "p50={}",
        p_stats[0].p50_ms
    );
    assert!(
        (p_stats[0].p95_ms - 95.0).abs() < 0.01,
        "p95={}",
        p_stats[0].p95_ms
    );
    assert!(
        (p_stats[0].p99_ms - 99.0).abs() < 0.01,
        "p99={}",
        p_stats[0].p99_ms
    );
    let newest = &handle_p.traces(&TraceFilter {
        limit: Some(1),
        ..Default::default()
    })[0];
    assert_eq!(
        newest.input.as_ref().unwrap()["password"],
        "kept_when_overridden"
    );
    assert_eq!(
        newest.input.as_ref().unwrap()["only_custom_secret"],
        "[REDACTED]"
    );
    assert_eq!(
        newest.output.as_ref().unwrap().as_str(),
        Some(r#"{"truncated_safe_preview":123"#)
    );

    // Clear resets both traces and stats.
    handle.clear_traces();
    assert!(handle.traces(&TraceFilter::default()).is_empty());
    assert!(handle.stats().is_empty());
}

#[test]
fn mounted_devtools_procedures_work_via_test_caller() {
    let (procedures, types) = build_demo_router().build().unwrap();
    let (procedures, handle) = Devtools::new(procedures, &types).mount();
    let caller = TestCaller::from_procedures(procedures);

    handle.observer().on_call(CallEvent {
        parent_trace_id: None,
        trace_id: 7,
        key: "users.get".into(),
        kind: ProcedureKind::Query,
        http_status: Some(200),
        duration: Duration::from_millis(12),
        items_emitted: 1,
        outcome: CallOutcome::Ok,
        input_json: Some("42".to_string()),
        output_json: Some(json!({ "id": 42 }).to_string()),
        internal_error: None,
    });

    futures_executor::block_on(async {
        let schema: DevtoolsSchema = caller
            .query_by_key::<_, DevtoolsSchema, Value>((), DEVTOOLS_SCHEMA_KEY, &())
            .await
            .unwrap();
        assert_eq!(schema.procedure_count, 8);

        let proc_bundle: Option<Value> = caller
            .query_by_key::<_, Option<Value>, Value>((), DEVTOOLS_PROCEDURE_KEY, &"users.get")
            .await
            .unwrap();
        let proc_bundle = proc_bundle.expect("users.get bundle should exist");
        assert_eq!(proc_bundle["procedure"]["key"], "users.get");
        assert!(proc_bundle["$defs"].get("UserProfile").is_some());
        assert!(proc_bundle["$defs"].get("TreeNode").is_none());

        let missing_bundle: Option<Value> = caller
            .query_by_key::<_, Option<Value>, Value>((), DEVTOOLS_PROCEDURE_KEY, &"missing.key")
            .await
            .unwrap();
        assert!(missing_bundle.is_none());

        let traces_all: Vec<TraceEntry> = caller
            .query_by_key::<_, Vec<TraceEntry>, Value>((), DEVTOOLS_TRACES_KEY, &())
            .await
            .unwrap();
        assert_eq!(traces_all.len(), 1);
        assert_eq!(traces_all[0].trace_id, 7);

        let traces_filtered: Vec<TraceEntry> = caller
            .query_by_key::<_, Vec<TraceEntry>, Value>(
                (),
                DEVTOOLS_TRACES_KEY,
                &TraceFilter {
                    key_prefix: Some("billing.".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(traces_filtered.is_empty());

        let stats: Vec<ProcedureStats> = caller
            .query_by_key::<_, Vec<ProcedureStats>, Value>((), DEVTOOLS_STATS_KEY, &())
            .await
            .unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].key, "users.get");
    });
}

mod axum_integration {
    use super::*;
    use std::net::SocketAddr;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    struct RawResp {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl RawResp {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    async fn send_http(addr: SocketAddr, req: &str) -> RawResp {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        tcp.read_to_end(&mut buf).await.unwrap();
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response should have header/body separator");
        let head = std::str::from_utf8(&buf[..split]).unwrap();
        let body = buf[split + 4..].to_vec();
        let mut lines = head.lines();
        let status: u16 = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers = lines
            .filter_map(|l| {
                let (k, v) = l.split_once(':')?;
                Some((k.trim().to_string(), v.trim().to_string()))
            })
            .collect();
        RawResp {
            status,
            headers,
            body,
        }
    }

    #[tokio::test]
    async fn axum_end_to_end_trace_id_correlation_redaction_and_devtools_http() {
        let (procedures, types) = build_demo_router().build().unwrap();
        let (procedures, devtools) = Devtools::new(procedures, &types).mount();

        let app = rspc_axum::Endpoint::new(&procedures, |()| ())
            .observer(devtools.observer())
            .expose_trace_id_header(true)
            .mount("/rspc");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // 1. Client calls panicking `boom` -> 500 Internal (NO secret leaked!) + X-Rspc-Trace-Id.
        let boom_resp = send_http(
            addr,
            "GET /rspc/boom HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(boom_resp.status, 500);
        assert!(!String::from_utf8_lossy(&boom_resp.body).contains("SECRET_DB_CRASH"));
        let boom_trace_id: u64 = boom_resp
            .header("x-rspc-trace-id")
            .expect("x-rspc-trace-id header should be present")
            .parse()
            .unwrap();

        // 2. Client calls `auth.login` with password -> 200 OK + X-Rspc-Trace-Id.
        let login_body = r#"{"username":"alice","password":"super_secret_password"}"#;
        let login_body = format!(r#"{{"input":{login_body}}}"#);
        let login_req = format!(
            "POST /rspc/auth.login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{login_body}",
            login_body.len()
        );
        let login_resp = send_http(addr, &login_req).await;
        assert_eq!(login_resp.status, 200);
        let login_trace_id: u64 = login_resp
            .header("x-rspc-trace-id")
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(boom_trace_id, login_trace_id);

        // 3. Query `~rspc.devtools.traces` by `boom_trace_id` -> exact caught panic + Rust file:line!
        let trace_filter = format!(r#"{{"trace_id":{boom_trace_id}}}"#);
        let trace_filter = format!(r#"{{"input":{trace_filter}}}"#);
        let trace_req = format!(
            "POST /rspc/{DEVTOOLS_TRACES_KEY} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{trace_filter}",
            trace_filter.len()
        );
        let boom_trace_resp = send_http(addr, &trace_req).await;
        assert_eq!(boom_trace_resp.status, 200);
        let boom_trace_json = boom_trace_resp.json();
        let entry = &boom_trace_json["data"][0];
        assert_eq!(entry["key"], "boom");
        assert_eq!(entry["outcome"], "internal");
        assert_eq!(entry["http_status"], 500);
        assert!(
            entry["internal_error"]
                .as_str()
                .unwrap()
                .contains("SECRET_DB_CRASH")
        );
        assert!(
            entry["source"]["file"]
                .as_str()
                .unwrap()
                .ends_with("devtools.rs")
        );

        // 4. Query `~rspc.devtools.traces` by `login_trace_id` -> password & token are REDACTED!
        let login_filter = format!(r#"{{"trace_id":{login_trace_id}}}"#);
        let login_filter = format!(r#"{{"input":{login_filter}}}"#);
        let login_trace_req = format!(
            "POST /rspc/{DEVTOOLS_TRACES_KEY} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{login_filter}",
            login_filter.len()
        );
        let login_trace_resp = send_http(addr, &login_trace_req).await;
        assert_eq!(login_trace_resp.status, 200);
        let login_trace_text = std::str::from_utf8(&login_trace_resp.body).unwrap();
        assert!(!login_trace_text.contains("super_secret_password"));
        assert!(!login_trace_text.contains("live_secret_token_xyz"));
        let login_trace_json = login_trace_resp.json();
        assert_eq!(login_trace_json["data"][0]["input"]["username"], "alice");
        assert_eq!(
            login_trace_json["data"][0]["input"]["password"],
            "[REDACTED]"
        );

        // 5. Query `~rspc.devtools.procedure` for one procedure -> pruned `$defs` bundle.
        let proc_resp = send_http(
            addr,
            &format!(
                "GET /rspc/{DEVTOOLS_PROCEDURE_KEY}?input=%22users.get%22 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(proc_resp.status, 200);
        let proc_json = proc_resp.json();
        assert_eq!(proc_json["data"]["procedure"]["key"], "users.get");
        assert!(proc_json["data"]["$defs"].get("UserProfile").is_some());
        assert!(proc_json["data"]["$defs"].get("TreeNode").is_none());

        // 6. Query `~rspc.devtools.schema` and `~rspc.devtools.stats` over standard HTTP GET.
        let schema_resp = send_http(
            addr,
            &format!(
                "GET /rspc/{DEVTOOLS_SCHEMA_KEY} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(schema_resp.status, 200);
        assert_eq!(schema_resp.json()["data"]["procedure_count"], 8);

        let stats_resp = send_http(
            addr,
            &format!(
                "GET /rspc/{DEVTOOLS_STATS_KEY} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(stats_resp.status, 200);
        // Self-calls to `~rspc.devtools.*` must NOT pollute stats; only `auth.login` and `boom`.
        let stats_arr = stats_resp.json()["data"].as_array().unwrap().clone();
        assert_eq!(stats_arr.len(), 2);
    }
}

#[test]
fn devtools_schema_exposes_context_header_and_middleware_error_schema() {
    use rspc::{ContextHeader, ContextHeaderError, middleware::Layer};

    struct AuthHeader(String);
    impl ContextHeader for AuthHeader {
        const KEY: &'static str = "auth";
        const HEADER: &'static str = "authorization";
        fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
            Ok(Self(raw.to_string()))
        }
    }

    #[allow(dead_code)]
    #[derive(Debug, Serialize, Type)]
    #[serde(tag = "code")]
    enum AuthMwErr {
        Expired,
        Forbidden,
    }

    impl rspc::Error for AuthMwErr {
        fn into_procedure_error(self) -> ProcedureError {
            ResolverError::from_value(self).into()
        }
        fn http_status(&self) -> u16 {
            401
        }
    }

    let router = Router::<()>::new().procedure(
        "secret",
        Procedure::builder::<AppError>()
            .with(Layer::<(), String, AuthHeader, AuthMwErr>::map(
                |(), auth: AuthHeader| async move { Ok(auth.0) },
            ))
            .query(|user: String, _: ()| async move { Ok(user) }),
    );

    let (procs, types) = router.build().unwrap();
    let (_, handle) = Devtools::new(procs, &types).mount();

    let schema = handle.schema();
    let secret = schema
        .procedures
        .iter()
        .find(|p| p.key == "secret")
        .unwrap();
    assert_eq!(secret.context_header.len(), 1);
    assert_eq!(secret.context_header[0].key, "auth");
    assert_eq!(secret.context_header[0].header, "authorization");
    assert!(secret.context_header[0].required);
    assert_eq!(
        secret.middleware_error_schema,
        Some(json!({ "$ref": "#/$defs/AuthMwErr" }))
    );

    let bundle = procedure_schema_bundle(schema, "secret").unwrap();
    assert!(bundle["$defs"].get("AuthMwErr").is_some());
}

#[test]
fn nested_and_recursive_generic_arguments_keep_their_outer_bindings() {
    #[derive(Serialize, Type)]
    struct Inner<T, U> {
        first: T,
        second: U,
    }
    #[derive(Serialize, Type)]
    struct Outer<T, U> {
        swapped: Inner<U, Vec<T>>,
        nested: Page<Vec<T>>,
    }
    #[derive(Serialize, Type)]
    struct Tree<T> {
        value: T,
        children: Vec<Tree<T>>,
    }
    async fn nested(_: ()) -> Result<Outer<String, bool>, String> {
        unreachable!()
    }
    async fn trees(_: ()) -> Result<(Tree<String>, Tree<u32>, Tree<String>), String> {
        unreachable!()
    }
    let (procedures, types) = Router::new()
        .query("nested", nested)
        .query("trees", trees)
        .build()
        .unwrap();
    let schema = rspc_devtools::build_schema(&procedures, &types);
    let props = &schema.procedures[0].output_schema["properties"];
    assert_eq!(props["swapped"]["properties"]["first"]["type"], "boolean");
    assert_eq!(
        props["swapped"]["properties"]["second"]["items"]["type"],
        "string"
    );
    assert_eq!(
        props["nested"]["properties"]["items"]["items"]["items"]["type"],
        "string"
    );
    let bundle = procedure_schema_bundle(&schema, "trees").unwrap();
    let roots = &schema.procedures[1].output_schema["prefixItems"];
    assert_eq!(roots[0], roots[2]);
    for (i, ty) in ["string", "integer"].iter().enumerate() {
        let root = &roots[i];
        let name = root["$ref"]
            .as_str()
            .unwrap()
            .strip_prefix("#/$defs/")
            .unwrap();
        let props = &bundle["$defs"][name]["properties"];
        assert_eq!(props["value"]["type"], *ty);
        assert_eq!(props["children"]["items"], *root);
    }
}

#[test]
fn inline_fields_use_wire_direction_and_literal_suffixes_survive() {
    #[derive(Serialize, Deserialize, Type)]
    #[specta(inline)]
    struct Inline {
        #[serde(skip_deserializing)]
        response: bool,
        #[serde(skip_serializing)]
        request: String,
        #[serde(default)]
        count: u32,
    }
    #[derive(Serialize, Type)]
    #[serde(rename = "Actual_Serialize")]
    struct Actual {
        value: String,
    }
    #[derive(Serialize, Deserialize, Type)]
    #[serde(untagged)]
    enum Width {
        Small(u8),
        Large(u32),
    }
    async fn echo(_: (), value: Inline) -> Result<Inline, String> {
        Ok(value)
    }
    async fn more(_: (), _: Width) -> Result<Actual, String> {
        unreachable!()
    }
    let (procedures, types) = Router::new()
        .query("echo", echo)
        .query("more", more)
        .build()
        .unwrap();
    let schema = rspc_devtools::build_schema(&procedures, &types);
    let value: Inline = serde_json::from_value(json!({"request":"input"})).unwrap();
    assert_eq!(value.request, "input");
    assert_eq!(
        serde_json::to_value(value).unwrap(),
        json!({"response":false,"count":0})
    );
    let echo = &schema.procedures[0];
    assert_eq!(echo.input_schema["required"], json!(["request"]));
    assert!(echo.input_schema["properties"].get("response").is_none());
    assert_eq!(echo.output_schema["required"], json!(["response", "count"]));
    assert!(echo.output_schema["properties"].get("request").is_none());
    assert!(schema.defs.contains_key("Actual_Serialize"));
    assert!(serde_json::from_str::<Width>("1").is_ok());
    assert_eq!(schema.defs["Width"]["anyOf"].as_array().unwrap().len(), 2);
}
