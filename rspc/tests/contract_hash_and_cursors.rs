#![allow(dead_code)]

use std::time::Duration;

use rspc::{
    ContextHeader, Cursor, CursorInitial, Deps, Freshness, Router, RouterBuildError, Tag,
    Typescript, cursor, query,
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Tag)]
enum TestTag {
    Items,
}

#[derive(Deserialize, Type)]
#[serde(rename_all = "camelCase")]
struct DeOnlyInput {
    team_id: String,
    cursor: Option<String>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct SerOnlyPage {
    items: Vec<String>,
    next_cursor: Option<String>,
}

#[derive(Deserialize, Type)]
struct OmittableCursorInput {
    #[serde(default)]
    after: String,
}

#[derive(Serialize, Type)]
struct SkipNonePage {
    items: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

#[derive(Deserialize, Type)]
struct FlattenedFilter {
    team_id: String,
}

#[derive(Deserialize, Type)]
#[serde(rename_all = "camelCase")]
struct FlattenedInput {
    #[serde(flatten)]
    filter: FlattenedFilter,
    after: Option<u32>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    end_cursor: Option<u32>,
    start_cursor: Option<u32>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct RelayStylePage {
    items: Vec<String>,
    page_info: PageInfo,
}

#[derive(Deserialize, Serialize, Type)]
struct RecursiveNode {
    id: u32,
    next: Option<Box<RecursiveNode>>,
}

#[derive(Deserialize, Serialize, Type)]
struct BoxA<T> {
    value: T,
}

#[derive(Deserialize, Serialize, Type)]
struct BoxB<U> {
    value: U,
}

#[derive(Serialize, Type)]
struct OrderA {
    /// Original doc comment
    alpha: String,
    beta: u32,
}

#[derive(Serialize, Type)]
struct OrderB {
    /// Completely different doc comment
    #[deprecated = "old"]
    beta: u32,
    alpha: String,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct RenamedStruct {
    first_name: String,
}

#[derive(Serialize, Type)]
struct UnrenamedStruct {
    first_name: String,
}

struct TenantHeader(#[allow(dead_code)] String);
impl ContextHeader for TenantHeader {
    const KEY: &'static str = "tenant";
    const HEADER: &'static str = "x-tenant-id";
    fn parse(value: &str) -> Result<Self, rspc::ContextHeaderError> {
        Ok(Self(value.to_owned()))
    }
}

#[test]
fn contract_hash_is_structural_name_free_doc_free_and_order_insensitive() {
    let (_, types_a) = Router::<()>::new()
        .query("a", |_: (), _: ()| async {
            Ok::<_, String>(OrderA {
                alpha: "x".into(),
                beta: 1,
            })
        })
        .query("b", |_: (), _: ()| async {
            Ok::<_, String>(BoxA {
                value: RecursiveNode { id: 1, next: None },
            })
        })
        .build()
        .unwrap();

    // Reordered registration, renamed Rust types & generic parameter, reordered struct fields,
    // edited doc comments, added deprecation, and added freshness tuning knobs (reads, max_age,
    // single_flight) — wire contract is structurally identical!
    let (_, types_b) = Router::<()>::new()
        .single_flight(true)
        .freshness(Freshness::in_memory())
        .procedure(
            "b",
            query(|_: (), _: ()| async {
                Ok::<_, String>(BoxB {
                    value: RecursiveNode { id: 1, next: None },
                })
            })
            .reads([TestTag::Items])
            .max_age(Duration::from_secs(30)),
        )
        .query("a", |_: (), _: ()| async {
            #[allow(deprecated)]
            Ok::<_, String>(OrderB {
                beta: 1,
                alpha: "x".into(),
            })
        })
        .build()
        .unwrap();

    let manifest_a = types_a.operation_manifest().unwrap();
    let manifest_b = types_b.operation_manifest().unwrap();

    let hash_a = manifest_a.contract_hash();
    let hash_b = manifest_b.contract_hash();
    assert!(hash_a.starts_with("v1-"));
    assert_eq!(hash_a.len(), 27);
    assert_eq!(hash_a, hash_b);
    assert_eq!(
        manifest_a.canonical_contract(),
        manifest_b.canonical_contract()
    );

    // Compact `rpc` export and `manifest` export agree on the exact same `contractHash`.
    let ts_rpc = Typescript::default().export(&types_b).unwrap();
    let ts_manifest = Typescript::default().export_manifest(&manifest_b).unwrap();
    let needle = format!("export const contractHash = \"{hash_b}\" as const;");
    assert!(ts_rpc.contains(&needle));
    assert!(ts_manifest.contains(&needle));
    assert!(ts_rpc.contains("features: { freshness: true }"));
    assert!(ts_manifest.contains("\"freshness\":true"));
    assert!(!types_a.freshness_enabled());
    assert!(types_b.freshness_enabled());
}

#[test]
fn contract_hash_changes_on_wire_shape_context_or_cursor_changes() {
    let (_, base) = Router::<()>::new()
        .query("u", |_: (), _: ()| async {
            Ok::<_, String>(UnrenamedStruct {
                first_name: "a".into(),
            })
        })
        .build()
        .unwrap();
    let (_, renamed) = Router::<()>::new()
        .query("u", |_: (), _: ()| async {
            Ok::<_, String>(RenamedStruct {
                first_name: "a".into(),
            })
        })
        .build()
        .unwrap();
    assert_ne!(
        base.operation_manifest().unwrap().contract_hash(),
        renamed.operation_manifest().unwrap().contract_hash(),
        "wire field rename must change contractHash"
    );

    let (_, with_ctx) = Router::<()>::new()
        .then(|_: (), _tenant: TenantHeader| async { Ok::<_, String>(()) })
        .query("u", |_: (), _: ()| async {
            Ok::<_, String>(UnrenamedStruct {
                first_name: "a".into(),
            })
        })
        .build()
        .unwrap();
    assert_ne!(
        base.operation_manifest().unwrap().contract_hash(),
        with_ctx.operation_manifest().unwrap().contract_hash(),
        "adding required context header must change contractHash"
    );

    let (_, plain_list) = Router::<()>::new()
        .query("list", |_: (), _: DeOnlyInput| async {
            Ok::<_, String>(SerOnlyPage {
                items: vec![],
                next_cursor: None,
            })
        })
        .build()
        .unwrap();
    let (_, paginated_list) = Router::<()>::new()
        .procedure(
            "list",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(SerOnlyPage {
                    items: vec![],
                    next_cursor: None,
                })
            })
            .cursor(cursor!(cursor => next_cursor)),
        )
        .build()
        .unwrap();
    assert_ne!(
        plain_list.operation_manifest().unwrap().contract_hash(),
        paginated_list.operation_manifest().unwrap().contract_hash(),
        "adding declarative cursor must change contractHash"
    );
}

#[test]
fn cursor_macro_resolves_serde_renames_and_steps_without_reverse_traits() {
    let (procedures, types) = Router::<()>::new()
        .procedure(
            "posts.list",
            query(|_: (), _input: DeOnlyInput| async {
                Ok::<_, String>(SerOnlyPage {
                    items: vec!["a".into()],
                    next_cursor: Some("c2".into()),
                })
            })
            .cursor(cursor!(cursor => next_cursor)),
        )
        .build()
        .unwrap();

    // Plain paginated query does NOT force freshness_enabled!
    assert!(!types.freshness_enabled());

    let info = &types.procedures()[0];
    assert!(info.paginated);
    let resolved = info.cursor.as_ref().expect("cursor metadata resolved");
    assert_eq!(resolved.field, "cursor");
    assert_eq!(resolved.next, vec!["nextCursor"]);
    assert_eq!(resolved.previous, None);
    assert_eq!(resolved.initial, CursorInitial::Null);
    assert!(!resolved.next_optional);

    // Server JSON stepper works directly on wire JSON (Input is Deserialize-only, Output is Serialize-only!).
    let stepper = procedures
        .get("posts.list")
        .unwrap()
        .freshness()
        .cursor_stepper
        .as_ref()
        .expect("stepper installed");

    // Empty string is a valid non-null cursor (falsy cursor test).
    let step_empty = stepper(
        r#"{"teamId":"t1","cursor":null}"#,
        r#"{"items":["a"],"nextCursor":""}"#,
    )
    .unwrap()
    .expect("empty string cursor continues");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&step_empty).unwrap(),
        serde_json::json!({"teamId": "t1", "cursor": ""})
    );

    // Null terminates pagination.
    assert_eq!(
        stepper(
            r#"{"teamId":"t1","cursor":"c1"}"#,
            r#"{"items":["b"],"nextCursor":null}"#
        )
        .unwrap(),
        None
    );

    // Repeated non-advancing cursor is rejected.
    assert!(
        stepper(
            r#"{"teamId":"t1","cursor":"c1"}"#,
            r#"{"items":["b"],"nextCursor":"c1"}"#
        )
        .is_err()
    );

    // TypeScript output carries cursor literal type AND `rpc.cursors`.
    let ts = Typescript::default().export(&types).unwrap();
    assert!(ts.contains(
        r#"cursor: { field: "cursor", next: ["nextCursor"], initial: "null", nextOptional: false }"#
    ));
    assert!(ts.contains("cursors:"));
    assert!(!ts.contains("features: { freshness: true }"));
}

#[test]
fn wire_cursor_supports_nested_paths_flattened_inputs_previous_and_skip_none() {
    let (procedures, types) = Router::<()>::new()
        .procedure(
            "feed",
            query(|_: (), _input: FlattenedInput| async {
                Ok::<_, String>(RelayStylePage {
                    items: vec![],
                    page_info: PageInfo {
                        end_cursor: Some(0),
                        start_cursor: None,
                    },
                })
            })
            .paginated(
                Cursor::field("after")
                    .next(["pageInfo", "endCursor"])
                    .previous(["pageInfo", "startCursor"]),
            ),
        )
        .procedure(
            "omittable",
            query(|_: (), _input: OmittableCursorInput| async {
                Ok::<_, String>(SkipNonePage {
                    items: vec![],
                    next_cursor: None,
                })
            })
            .paginated(Cursor::field("after").next("next_cursor")),
        )
        .build()
        .unwrap();

    let feed_info = types
        .procedures()
        .into_iter()
        .find(|p| p.key == "feed")
        .unwrap();
    let feed_cursor = feed_info.cursor.unwrap();
    assert_eq!(feed_cursor.field, "after");
    assert_eq!(feed_cursor.next, vec!["pageInfo", "endCursor"]);
    assert_eq!(
        feed_cursor.previous,
        Some(vec!["pageInfo".into(), "startCursor".into()])
    );
    assert_eq!(feed_cursor.initial, CursorInitial::Null);

    // Numeric `0` cursor continues!
    let feed_stepper = procedures
        .get("feed")
        .unwrap()
        .freshness()
        .cursor_stepper
        .as_ref()
        .unwrap();
    let next = feed_stepper(
        r#"{"team_id":"t1","after":null}"#,
        r#"{"items":[],"pageInfo":{"endCursor":0,"startCursor":null}}"#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&next).unwrap(),
        serde_json::json!({"team_id": "t1", "after": 0})
    );

    let omit_info = types
        .procedures()
        .into_iter()
        .find(|p| p.key == "omittable")
        .unwrap();
    let omit_cursor = omit_info.cursor.unwrap();
    assert_eq!(omit_cursor.initial, CursorInitial::Omit);
    assert!(omit_cursor.next_optional);

    // Omitted `next_cursor` (via skip_serializing_if) cleanly terminates pagination.
    let omit_stepper = procedures
        .get("omittable")
        .unwrap()
        .freshness()
        .cursor_stepper
        .as_ref()
        .unwrap();
    assert_eq!(omit_stepper(r#"{}"#, r#"{"items":[]}"#).unwrap(), None);
}

#[test]
fn cursor_validation_errors_suggest_wire_names_and_reject_conflicts() {
    // 1. Typo / un-renamed snake_case wire field suggests camelCase `nextCursor`.
    let errs = Router::<()>::new()
        .procedure(
            "bad_name",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(SerOnlyPage {
                    items: vec![],
                    next_cursor: None,
                })
            })
            .paginated(Cursor::field("cursor").next("next_cursor")),
        )
        .compile()
        .unwrap_err();
    assert!(
        matches!(&errs[0], RouterBuildError::InvalidCursor { reason, .. } if reason.contains("did you mean 'nextCursor'"))
    );

    // 2. Mismatched cursor types (`Option<String>` vs `Option<u32>`).
    #[derive(Serialize, Type)]
    struct IntCursorPage {
        next_cursor: Option<u32>,
    }
    let errs = Router::<()>::new()
        .procedure(
            "mismatch",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(IntCursorPage { next_cursor: None })
            })
            .paginated(Cursor::field("cursor").next("next_cursor")),
        )
        .compile()
        .unwrap_err();
    assert!(
        matches!(&errs[0], RouterBuildError::InvalidCursor { reason, .. } if reason.contains("cursor type mismatch"))
    );

    // 3. Non-nullable next cursor rejected.
    #[derive(Serialize, Type)]
    struct NonNullPage {
        next_cursor: String,
    }
    let errs = Router::<()>::new()
        .procedure(
            "non_null",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(NonNullPage {
                    next_cursor: "x".into(),
                })
            })
            .paginated(Cursor::field("cursor").next("next_cursor")),
        )
        .compile()
        .unwrap_err();
    assert!(
        matches!(&errs[0], RouterBuildError::InvalidCursor { reason, .. } if reason.contains("must be nullable"))
    );

    // 4. Combining `.paginated(...)` and `.next_page(...)` produces ConflictingPagination.
    #[derive(Clone, Serialize, Deserialize, Type)]
    struct RoundTripIn {
        cursor: Option<String>,
    }
    #[derive(Serialize, Deserialize, Type)]
    struct RoundTripOut {
        next_cursor: Option<String>,
    }
    let errs = Router::<()>::new()
        .procedure(
            "conflict",
            query(|_: (), _: RoundTripIn| async {
                Ok::<_, String>(RoundTripOut { next_cursor: None })
            })
            .cursor(cursor!(cursor => next_cursor))
            .next_page(|_, o| {
                o.next_cursor
                    .clone()
                    .map(|c| RoundTripIn { cursor: Some(c) })
            }),
        )
        .compile()
        .unwrap_err();
    assert!(matches!(
        &errs[0],
        RouterBuildError::ConflictingPagination { .. }
    ));

    // 5. Dynamic Deps marks router `freshness_enabled` even without static reads or Router::freshness().
    let (_, dyn_deps_types) = Router::<()>::new()
        .query("dyn", |_: (), _: (), deps: Deps| async move {
            deps.read(TestTag::Items);
            Ok::<_, String>(1u32)
        })
        .build()
        .unwrap();
    assert!(dyn_deps_types.freshness_enabled());
}
