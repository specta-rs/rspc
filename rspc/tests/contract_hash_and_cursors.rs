#![allow(dead_code, clippy::unwrap_used)]

use std::time::Duration;

#[cfg(feature = "typescript")]
use rspc::Typescript;
use rspc::{
    ContextHeader, Cursor, CursorInitial, Deps, Freshness, FreshnessScope, Procedures,
    ResolvedCursor, Router, RouterBuildError, Tag, Types, cursor, query,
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
    /// Different doc comment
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

struct TenantHeader(String);
impl ContextHeader for TenantHeader {
    const KEY: &'static str = "tenant";
    const HEADER: &'static str = "x-tenant-id";
    fn parse(v: &str) -> Result<Self, rspc::ContextHeaderError> {
        Ok(Self(v.to_owned()))
    }
}

fn router_hash(router: Router<()>) -> String {
    router
        .build()
        .unwrap()
        .1
        .operation_manifest()
        .unwrap()
        .contract_hash()
}

fn cursor_of(types: &Types, key: &str) -> ResolvedCursor {
    types
        .procedures()
        .into_iter()
        .find(|p| p.key == key)
        .unwrap()
        .cursor
        .unwrap()
}

fn step_json(
    procs: &Procedures<()>,
    key: &str,
    input: &str,
    output: &str,
) -> Result<Option<serde_json::Value>, String> {
    let step = procs
        .get(key)
        .unwrap()
        .freshness()
        .cursor_stepper
        .as_ref()
        .unwrap();
    step(input, output).map(|s| s.map(|raw| serde_json::from_str(&raw).unwrap()))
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

    // Reordered routes & fields, renamed Rust types & generic param, changed docs/deprecation,
    // and added freshness tuning knobs (reads, max_age, single_flight): wire contract unchanged.
    let (_, types_b) = Router::<()>::new()
        .single_flight(true)
        .freshness(Freshness::in_memory())
        .freshness_scope(|_| Some(FreshnessScope::shared()))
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

    let (ma, mb) = (
        types_a.operation_manifest().unwrap(),
        types_b.operation_manifest().unwrap(),
    );
    let (ha, hb) = (ma.contract_hash(), mb.contract_hash());
    assert!(ha.starts_with("v1-") && ha.len() == 27 && ha == hb);
    assert_eq!(ma.canonical_contract(), mb.canonical_contract());

    #[cfg(feature = "typescript")]
    {
        let ts_rpc = Typescript::default().export(&types_b).unwrap();
        let ts_manifest = Typescript::default().export_manifest(&mb).unwrap();
        let needle = format!("export const contractHash = \"{hb}\" as const;");
        assert!(ts_rpc.contains(&needle) && ts_manifest.contains(&needle));
        assert!(
            ts_rpc.contains("features: { freshness: true }")
                && ts_manifest.contains("\"freshness\":true")
        );
    }
    assert!(!types_a.freshness_enabled() && types_b.freshness_enabled());
}

#[test]
fn contract_hash_changes_on_wire_shape_context_or_cursor_changes() {
    async fn unrenamed(_: (), _: ()) -> Result<UnrenamedStruct, String> {
        Ok(UnrenamedStruct {
            first_name: "a".into(),
        })
    }
    async fn ser_page(_: (), _: DeOnlyInput) -> Result<SerOnlyPage, String> {
        Ok(SerOnlyPage {
            items: vec![],
            next_cursor: None,
        })
    }

    let base = router_hash(Router::<()>::new().query("u", unrenamed));
    let renamed = router_hash(Router::<()>::new().query("u", |_: (), _: ()| async {
        Ok::<_, String>(RenamedStruct {
            first_name: "a".into(),
        })
    }));
    let with_ctx = router_hash(
        Router::<()>::new()
            .then(|_: (), _: TenantHeader| async { Ok::<_, String>(()) })
            .query("u", unrenamed),
    );
    let plain_list = router_hash(Router::<()>::new().query("list", ser_page));
    let paged_list = router_hash(Router::<()>::new().procedure(
        "list",
        query(ser_page).cursor(cursor!(cursor => next_cursor)),
    ));
    assert_ne!(base, renamed, "wire rename must change contractHash");
    assert_ne!(
        base, with_ctx,
        "required context header must change contractHash"
    );
    assert_ne!(
        plain_list, paged_list,
        "declarative cursor must change contractHash"
    );
}

#[test]
fn cursor_macro_resolves_serde_renames_and_steps_without_reverse_traits() {
    let (procs, types) = Router::<()>::new()
        .procedure(
            "posts.list",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(SerOnlyPage {
                    items: vec!["a".into()],
                    next_cursor: Some("c2".into()),
                })
            })
            .cursor(cursor!(cursor => next_cursor)),
        )
        .build()
        .unwrap();

    assert!(!types.freshness_enabled());
    let info = &types.procedures()[0];
    let resolved = info.cursor.as_ref().unwrap();
    assert!(info.paginated && resolved.field == "cursor" && resolved.next == ["nextCursor"]);
    assert_eq!(
        (&resolved.previous, resolved.initial, resolved.next_optional),
        (&None, CursorInitial::Null, false)
    );

    assert_eq!(
        step_json(
            &procs,
            "posts.list",
            r#"{"teamId":"t1","cursor":null}"#,
            r#"{"items":["a"],"nextCursor":""}"#
        )
        .unwrap(),
        Some(serde_json::json!({"teamId": "t1", "cursor": ""})),
    );
    assert_eq!(
        step_json(
            &procs,
            "posts.list",
            r#"{"teamId":"t1","cursor":"c1"}"#,
            r#"{"items":[],"nextCursor":null}"#
        )
        .unwrap(),
        None,
    );
    assert!(
        step_json(
            &procs,
            "posts.list",
            r#"{"teamId":"t1","cursor":"c1"}"#,
            r#"{"items":[],"nextCursor":"c1"}"#
        )
        .is_err()
    );

    #[cfg(feature = "typescript")]
    {
        let ts = Typescript::default().export(&types).unwrap();
        assert!(ts.contains(
            r#"cursor: { field: "cursor", next: ["nextCursor"], initial: "null", nextOptional: false }"#
        ));
        assert!(ts.contains("cursors:") && !ts.contains("features: { freshness: true }"));
    }
}

#[test]
fn wire_cursor_supports_nested_paths_flattened_inputs_previous_and_skip_none() {
    let (procs, types) = Router::<()>::new()
        .procedure(
            "feed",
            query(|_: (), _: FlattenedInput| async {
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
            query(|_: (), _: OmittableCursorInput| async {
                Ok::<_, String>(SkipNonePage {
                    items: vec![],
                    next_cursor: None,
                })
            })
            .paginated(Cursor::field("after").next("next_cursor")),
        )
        .build()
        .unwrap();

    let feed = cursor_of(&types, "feed");
    assert_eq!(
        (feed.field.as_str(), feed.initial),
        ("after", CursorInitial::Null)
    );
    assert_eq!(feed.next, ["pageInfo", "endCursor"]);
    assert_eq!(
        feed.previous,
        Some(vec!["pageInfo".into(), "startCursor".into()])
    );
    assert_eq!(
        step_json(
            &procs,
            "feed",
            r#"{"team_id":"t1","after":null}"#,
            r#"{"items":[],"pageInfo":{"endCursor":0,"startCursor":null}}"#,
        )
        .unwrap(),
        Some(serde_json::json!({"team_id": "t1", "after": 0})),
    );

    let omit = cursor_of(&types, "omittable");
    assert_eq!(
        (omit.initial, omit.next_optional),
        (CursorInitial::Omit, true)
    );
    assert_eq!(
        step_json(&procs, "omittable", r#"{}"#, r#"{"items":[]}"#).unwrap(),
        None
    );
}

#[test]
fn cursor_validation_errors_suggest_wire_names_and_reject_conflicts() {
    #[derive(Serialize, Type)]
    struct IntCursorPage {
        next_cursor: Option<u32>,
    }
    #[derive(Serialize, Type)]
    struct NonNullPage {
        next_cursor: String,
    }
    #[derive(Clone, Serialize, Deserialize, Type)]
    struct RtIn {
        cursor: Option<String>,
    }
    #[derive(Serialize, Deserialize, Type)]
    struct RtOut {
        next_cursor: Option<String>,
    }

    let check_invalid = |r: Router<()>, needle: &str| {
        let errs = r.compile().unwrap_err();
        assert!(
            matches!(&errs[0], RouterBuildError::InvalidCursor { reason, .. } if reason.contains(needle)),
            "{errs:?}"
        );
    };

    check_invalid(
        Router::<()>::new().procedure(
            "bad",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(SerOnlyPage {
                    items: vec![],
                    next_cursor: None,
                })
            })
            .paginated(Cursor::field("cursor").next("next_cursor")),
        ),
        "did you mean 'nextCursor'",
    );
    check_invalid(
        Router::<()>::new().procedure(
            "mismatch",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(IntCursorPage { next_cursor: None })
            })
            .paginated(Cursor::field("cursor").next("next_cursor")),
        ),
        "cursor type mismatch",
    );
    check_invalid(
        Router::<()>::new().procedure(
            "non_null",
            query(|_: (), _: DeOnlyInput| async {
                Ok::<_, String>(NonNullPage {
                    next_cursor: "x".into(),
                })
            })
            .paginated(Cursor::field("cursor").next("next_cursor")),
        ),
        "must be nullable",
    );

    let conflict = Router::<()>::new()
        .procedure(
            "conflict",
            query(|_: (), _: RtIn| async { Ok::<_, String>(RtOut { next_cursor: None }) })
                .cursor(cursor!(cursor => next_cursor))
                .next_page(|_, o| o.next_cursor.clone().map(|c| RtIn { cursor: Some(c) })),
        )
        .compile()
        .unwrap_err();
    assert!(matches!(
        &conflict[0],
        RouterBuildError::ConflictingPagination { .. }
    ));

    let (_, dyn_types) = Router::<()>::new()
        .query("dyn", |_: (), _: (), deps: Deps| async move {
            deps.read(TestTag::Items);
            Ok::<_, String>(1u32)
        })
        .build()
        .unwrap();
    assert!(dyn_types.freshness_enabled());
}
