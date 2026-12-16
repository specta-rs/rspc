use super::*;
use rspc::TestError;
use serde_json::{json, Value};

#[test]
fn typed_reads_only_load_notes_for_visible_details() {
    let caller = TestCaller::new(router()).unwrap();
    let ctx = Context::sample(7, true);
    block_on(async {
        let project = caller.query(ctx.clone(), summary, 1).await.unwrap();
        assert_eq!(project.name, "Library");
        let list = caller.query(ctx.clone(), summaries, ()).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].name, "Park");
        assert_eq!(ctx.note_reads(), 0);

        let full = caller.query(ctx.clone(), detail, 1).await.unwrap();
        assert_eq!(full.summary.id, project.id);
        assert_eq!(full.notes, "Order the new shelves.");
        assert_eq!(ctx.note_reads(), 1);
        let all = caller.query(ctx.clone(), details, ()).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].summary.name, list[1].name);
        assert_eq!(all[1].notes, "Confirm the planting schedule.");
        assert_eq!(ctx.note_reads(), 3);
    });
}

#[test]
fn both_views_check_team_and_only_details_require_notes_access() {
    let caller = TestCaller::new(router()).unwrap();
    block_on(async {
        let member = Context::sample(7, false);
        assert!(caller.query(member.clone(), summary, 1).await.is_ok());
        assert!(caller.query(member.clone(), summaries, ()).await.is_ok());
        assert!(matches!(
            caller.query(member.clone(), detail, 1).await,
            Err(TestError::Domain(e)) if e == "Forbidden"
        ));
        assert!(matches!(
            caller.query(member.clone(), details, ()).await,
            Err(TestError::Domain(e)) if e == "Forbidden"
        ));
        assert_eq!(member.note_reads(), 0);

        let editor = Context::sample(7, true);
        for id in [2, 99] {
            assert!(matches!(
                caller.query(editor.clone(), summary, id).await,
                Err(TestError::Domain(e)) if e == "Not found"
            ));
            assert!(matches!(
                caller.query(editor.clone(), detail, id).await,
                Err(TestError::Domain(e)) if e == "Not found"
            ));
        }
        assert_eq!(editor.note_reads(), 0);
    });
}

#[test]
fn raw_json_contains_only_the_public_fields() {
    // Deserializing into a response struct could silently discard extra fields.
    let caller = TestCaller::new(router()).unwrap();
    let ctx = Context::sample(7, true);
    let library = json!({"id": 1, "projectName": "Library"});
    let park = json!({"id": 3, "projectName": "Park"});
    let mut full_library = library.clone();
    full_library["notes"] = json!("Order the new shelves.");
    let mut full_park = park.clone();
    full_park["notes"] = json!("Confirm the planting schedule.");

    for (key, input, expected) in [
        ("summary", json!(1), library.clone()),
        ("summaries", Value::Null, json!([library, park])),
        ("detail", json!(1), full_library.clone()),
        ("details", Value::Null, json!([full_library, full_park])),
    ] {
        let actual =
            block_on(caller.query_by_key::<_, Value, String>(ctx.clone(), key, &input)).unwrap();
        assert_eq!(actual, expected, "{key}");
    }
}

#[test]
fn generated_typescript_matches_the_checked_in_contract() {
    let (_, types) = router().build().unwrap();
    let ts = Typescript::default().export(&types).unwrap();
    assert_eq!(ts, include_str!("../bindings.ts"));
}
