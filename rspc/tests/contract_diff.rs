#![cfg(feature = "contract-diff")]
#![allow(dead_code, clippy::unwrap_used)]

use rspc::{
    OperationManifest, Router,
    diff::{
        ContractDiff,
        Severity::{self, Breaking, Safe, Warning},
        diff_contracts,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use specta::Type;

const EMPTY: &str = r#"["rspc-contract-v1",[]]"#;

fn operation() -> Value {
    let path = ["team", "list"];
    let unit = json!(["tuple", []]);
    let string = json!(["prim", "str"]);
    json!(["op", path, "query", unit, string, string, [], [], null, []])
}

fn snapshot(op: &Value) -> String {
    // Deliberately keep the same cached digest across edits.
    json!(["rspc-contract-v1", [[op[1], "cached", op]]]).to_string()
}

fn compare(old: &Value, new: &Value) -> ContractDiff {
    diff_contracts(&snapshot(old), &snapshot(new)).unwrap()
}

#[track_caller]
fn one(old: &Value, new: &Value, severity: Severity, code: &str) {
    let findings = compare(old, new).findings;
    assert_eq!(findings.len(), 1, "{findings:?}");
    let f = &findings[0];
    assert_eq!((f.severity, f.code), (severity, code), "{f:?}");
}

#[test]
fn operations_and_resumption() {
    let query = operation();
    let saved = snapshot(&query);
    for (old, new, severity, code) in [
        (EMPTY, saved.as_str(), Safe, "OperationAdded"),
        (&saved, EMPTY, Breaking, "OperationRemoved"),
    ] {
        let report = diff_contracts(old, new).unwrap();
        let f = &report.findings[0];
        assert_eq!((f.severity, f.code), (severity, code));
        assert_eq!(f.operation, ["team", "list"]);
    }
    let mut op = query.clone();
    for kind in ["mutation", "subscription"] {
        op[2] = json!(kind);
        one(&query, &op, Breaking, "OperationKindChanged");
    }
    let mut resumed = op.clone();
    resumed.as_array_mut().unwrap().push(json!("resumable"));
    one(&op, &resumed, Safe, "ResumableAdded");
    one(&resumed, &op, Breaking, "ResumableRemoved");
}

#[test]
fn cursors_preserve_the_old_first_page_and_continuation() {
    let plain = operation();
    let mut paged = operation();
    paged[8] = json!(["cursor", "after", ["page", "next"], null, "null", false]);
    one(&plain, &paged, Safe, "CursorAdded");
    one(&paged, &plain, Breaking, "CursorRemoved");
    for (index, value, severity, reverse) in [
        (1, json!("since"), Breaking, Breaking),
        (2, json!(["next"]), Breaking, Breaking),
        (3, json!(["previous"]), Safe, Breaking),
        (4, json!("required"), Breaking, Safe),
        (4, json!("omit"), Breaking, Safe),
        (5, json!(true), Breaking, Safe),
    ] {
        let mut other = paged.clone();
        other[8][index] = value;
        one(&paged, &other, severity, "CursorChanged");
        one(&other, &paged, reverse, "CursorChanged");
    }
}

#[test]
fn portable_context_is_closed() {
    let plain = operation();
    let with = |required: bool, sensitive: bool| {
        let mut op = operation();
        op[7] = json!([["tenant", required, sensitive]]);
        op
    };
    let required = with(true, false);
    let optional = with(false, false);
    one(&plain, &required, Breaking, "ContextAdded");
    one(&plain, &optional, Safe, "ContextAdded");
    one(&optional, &required, Breaking, "ContextRequired");
    one(&required, &optional, Safe, "ContextOptional");
    one(&required, &plain, Breaking, "ContextRemoved");
    one(&optional, &plain, Breaking, "ContextRemoved");
    let sensitive = with(true, true);
    one(&required, &sensitive, Breaking, "ContextSensitivityChanged");
}

// Exercise every type rule on all four roots, including the same reference
// used in opposite directions and at multiple output paths.
fn roots(ty: &Value) -> Value {
    let path = ["team", "list"];
    json!(["op", path, "query", ty, ty, ty, [ty], [], null, []])
}

#[track_caller]
fn matrix(old: &Value, new: &Value, input: Severity, output: Severity, code: &str) {
    let (input_code, output_code) = match code {
        "VariantAdded" => (code, "OutputEnumWidened"),
        "IntegerPrecision" => ("PrimitiveChanged", code),
        _ => (code, code),
    };
    let findings = compare(&roots(old), &roots(new)).findings;
    assert_eq!(findings.len(), 4, "{old} -> {new}: {findings:?}");
    for (root, severity, code) in [
        ("input", input, input_code),
        ("output", output, output_code),
        ("error", output, output_code),
        ("middleware_errors[0]", output, output_code),
    ] {
        let found = findings.iter().find(|f| f.path.starts_with(root));
        assert_eq!(
            found.map(|f| (f.severity, f.code)),
            Some((severity, code)),
            "{old} -> {new} ({root}): {findings:?}"
        );
    }
}

fn object(optional: bool, ty: &Value) -> Value {
    json!(["struct", [], ["named", [["field", [optional, [], ty]]]]])
}

#[test]
fn fields_and_null_are_independent() {
    let empty = json!(["struct", [], ["named", []]]);
    let ty = json!(["prim", "str"]);
    let required = object(false, &ty);
    let optional = object(true, &ty);
    matrix(&empty, &required, Breaking, Safe, "FieldAdded");
    matrix(&empty, &optional, Safe, Safe, "FieldAdded");
    for old in [&required, &optional] {
        matrix(old, &empty, Safe, Breaking, "FieldRemoved");
    }
    matrix(&required, &optional, Safe, Breaking, "FieldOptional");
    matrix(&optional, &required, Breaking, Safe, "FieldRequired");
    let nullable = json!(["null", ty]);
    matrix(&ty, &nullable, Safe, Breaking, "NullableAdded");
    matrix(&nullable, &ty, Breaking, Safe, "NullableRemoved");
    let mut closed = empty;
    let mut old = required;
    old[1] = json!(r#"{"serde:container:deny_unknown_fields": true}"#);
    closed[1] = old[1].clone();
    matrix(&old, &closed, Breaking, Breaking, "FieldRemoved");
}

fn variant(name: &str, ty: &str) -> Value {
    json!([name, false, [], ["unnamed", [[false, [], ["prim", ty]]]]])
}

#[test]
fn enum_variants_and_payloads() {
    let small = json!(["enum", [], [variant("A", "u8")]]);
    let extra = json!(["B", false, [], ["unit"]]);
    let large = json!(["enum", [], [variant("A", "u8"), extra]]);
    matrix(&small, &large, Safe, Warning, "VariantAdded");
    matrix(&large, &small, Breaking, Safe, "VariantRemoved");
    let changed = json!(["enum", [], [variant("A", "u32")]]);
    matrix(&small, &changed, Safe, Breaking, "PrimitiveChanged");
    let mut skipped = small.clone();
    skipped[2][0][1] = json!(true);
    matrix(&small, &skipped, Breaking, Breaking, "VariantSkipChanged");
    let mut untagged = large.clone();
    untagged[1] = json!(r#"{"serde:container:untagged": true}"#);
    let repr = "EnumRepresentationChanged";
    matrix(&large, &untagged, Breaking, Breaking, repr);
    let reversed = |mut ty: Value| {
        ty[2].as_array_mut().unwrap().reverse();
        ty
    };
    let other = reversed(untagged.clone());
    matrix(&untagged, &other, Warning, Warning, "VariantOrderChanged");
    let report = compare(&roots(&large), &roots(&reversed(large.clone())));
    assert!(report.findings.is_empty(), "{report:?}");
}

#[test]
fn numeric_domains_and_javascript_precision() {
    let prim = |name: &str| json!(["prim", name]);
    for (from, to, input, output, code) in [
        ("u16", "u32", Safe, Breaking, "PrimitiveChanged"),
        ("u32", "u16", Breaking, Safe, "PrimitiveChanged"),
        ("i32", "i64", Safe, Breaking, "IntegerPrecision"),
        ("i64", "i32", Breaking, Safe, "PrimitiveChanged"),
        ("u32", "u64", Safe, Breaking, "IntegerPrecision"),
        ("i32", "u64", Breaking, Breaking, "IntegerPrecision"),
        ("u8", "i16", Safe, Breaking, "PrimitiveChanged"),
        ("i16", "u8", Breaking, Safe, "PrimitiveChanged"),
        ("u16", "i16", Breaking, Breaking, "PrimitiveChanged"),
        ("f32", "f64", Safe, Breaking, "PrimitiveChanged"),
        ("bool", "str", Breaking, Breaking, "PrimitiveChanged"),
        ("char", "str", Safe, Breaking, "PrimitiveChanged"),
        ("usize", "u64", Warning, Warning, "PrimitiveChanged"),
        ("i64", "isize", Warning, Warning, "PrimitiveChanged"),
        ("isize", "usize", Warning, Warning, "PrimitiveChanged"),
    ] {
        matrix(&prim(from), &prim(to), input, output, code);
    }
    for int in ["usize", "isize"] {
        for other in ["str", "bool", "f64"] {
            let (a, b) = (prim(int), prim(other));
            matrix(&a, &b, Breaking, Breaking, "PrimitiveChanged");
            matrix(&b, &a, Breaking, Breaking, "PrimitiveChanged");
        }
    }
}

#[test]
fn lists_tuples_maps_and_intersections() {
    let a = json!(["prim", "u16"]);
    let b = json!(["prim", "u32"]);
    let list = json!(["list", a, null, false]);
    let fixed = json!(["list", a, 3, false]);
    let unique = json!(["list", a, null, true]);
    let longer = json!(["list", a, 4, false]);
    matrix(&list, &fixed, Breaking, Safe, "ListLengthChanged");
    matrix(&fixed, &list, Safe, Breaking, "ListLengthChanged");
    matrix(&fixed, &longer, Breaking, Breaking, "ListLengthChanged");
    matrix(&list, &unique, Breaking, Safe, "ListUniquenessChanged");
    matrix(&unique, &list, Safe, Breaking, "ListUniquenessChanged");
    let tuple = json!(["tuple", [a]]);
    let pair = json!(["tuple", [a, a]]);
    matrix(&tuple, &pair, Breaking, Breaking, "TupleArityChanged");
    matrix(&list, &tuple, Breaking, Breaking, "TypeChanged");
    let map = json!(["map", a, b]);
    for (old, wider) in [
        (&list, json!(["list", b, null, false])),
        (&tuple, json!(["tuple", [b]])),
        (&map, json!(["map", b, b])),
    ] {
        matrix(old, &wider, Safe, Breaking, "PrimitiveChanged");
    }
    let narrow = json!(["map", a, a]);
    matrix(&map, &narrow, Breaking, Safe, "PrimitiveChanged");
    let single = json!(["intersection", [a]]);
    let both = json!(["intersection", [a, b]]);
    matrix(&single, &both, Warning, Warning, "IntersectionChanged");
}

#[test]
fn uncertain_codec_and_attribute_changes_are_never_silently_accepted() {
    let custom = json!(["opaque", "Codec", "abc"]);
    for other in [
        json!(["opaque", "Codec", "def"]),
        json!(["opaque", "Other", "abc"]),
        json!(["prim", "str"]),
    ] {
        matrix(&custom, &other, Warning, Warning, "OpaqueCodecChanged");
    }
    let unresolved = json!(["generic-unbound", "T"]);
    let string = json!(["prim", "str"]);
    matrix(&unresolved, &string, Warning, Warning, "UnresolvedType");
    let old = object(false, &custom);
    let mut changed = old.clone();
    changed[2][1][0][1][1] = json!("custom:field");
    matrix(&old, &changed, Warning, Warning, "AttributesChanged");
    let mut changed = old.clone();
    changed[1] = json!("custom:container");
    matrix(&old, &changed, Warning, Warning, "AttributesChanged");
}

#[test]
fn middleware_errors_are_a_structural_set() {
    let mut old = operation();
    old[6] = json!([["ref", 0, []], ["ref", 1, []]]);
    old[9] = json!([[0, ["prim", "str"]], [0, ["prim", "bool"]]]);
    let mut new = old.clone();
    new[9].as_array_mut().unwrap().reverse();
    assert!(compare(&old, &new).findings.is_empty());
    new[6] = json!([["prim", "u8"], ["ref", 0, []], ["ref", 1, []]]);
    one(&old, &new, Warning, "MiddlewareErrorAdded");
    one(&new, &old, Safe, "MiddlewareErrorRemoved");
}

#[test]
fn recursive_generic_graph_uses_bound_arguments_and_local_definition_indices() {
    let tree = |index: usize, ty: &str| {
        let mut op = roots(&json!(["ref", index, [["prim", ty]]]));
        let generic = json!(["generic", 0]);
        let next = json!(["null", ["rec", index, [generic]]]);
        let data = json!(["data", [false, [], generic]]);
        let link = json!(["next", [false, [], next]]);
        let node = json!([1, ["struct", [], ["named", [data, link]]]]);
        op[9] = if index == 0 {
            json!([node])
        } else {
            json!([[0, ["prim", "bool"]], node])
        };
        op
    };
    let old = tree(0, "u8");
    assert!(compare(&old, &tree(1, "u8")).findings.is_empty());
    check_recursive_change(&old, &tree(1, "u32"), ".data");
}

fn check_recursive_change(old: &Value, new: &Value, suffix: &str) {
    let report = compare(old, new);
    assert_eq!(report.findings.len(), 4, "{report:?}");
    assert_eq!((report.summary.safe, report.summary.breaking), (1, 3));
    for f in &report.findings {
        assert!(f.path.ends_with(suffix), "{f:?}");
        assert_eq!(
            f.severity,
            if f.path.starts_with("input") {
                Safe
            } else {
                Breaking
            }
        );
    }
}

#[test]
fn rejects_malformed_snapshots_and_dangling_references_even_on_added_operations() {
    let mut op = operation();
    let base = snapshot(&op);
    let invalid = |old: &str, new: &str, side: &str| {
        let error = diff_contracts(old, new).unwrap_err().to_string();
        assert!(error.contains(side), "{error}");
    };
    for bad in [
        "{",
        "{}",
        r#"["future",[]]"#,
        r#"["rspc-contract-v1",[[1]]]"#,
    ] {
        invalid(bad, &base, "base");
    }
    for bad in [json!(["ref", 9, []]), json!(["list"]), json!(["future", 1])] {
        op[3] = bad;
        invalid(EMPTY, &snapshot(&op), "head");
    }
}

fn manifest<T>() -> OperationManifest
where
    T: Serialize + serde::de::DeserializeOwned + Type + Send + Sync + 'static,
{
    let echo = |(), value: T| async move { Ok::<_, String>(value) };
    let (_, types) = Router::<()>::new().query("echo", echo).build().unwrap();
    types.operation_manifest().unwrap()
}

#[test]
fn resolved_serde_contracts_preserve_cosmetic_edits_and_report_wire_changes() {
    #[derive(Serialize, Deserialize, Type)]
    struct Before<T> {
        /// Before
        id: T,
        next: Option<Box<Before<T>>>,
    }
    #[derive(Serialize, Deserialize, Type)]
    struct After<U> {
        next: Option<Box<After<U>>>,
        /// After
        id: U,
    }
    #[derive(Serialize, Deserialize, Type)]
    struct Wider {
        id: u32,
        next: Option<Box<Wider>>,
        flag: Option<bool>,
    }
    let base = manifest::<Before<u16>>();
    let old = base.canonical_contract();
    let same = manifest::<After<u16>>();
    let report = diff_contracts(&old, &same.canonical_contract()).unwrap();
    assert!(report.findings.is_empty(), "{report:?}");
    assert_eq!(report.base_hash, base.contract_hash());
    assert_eq!(report.head_hash, same.contract_hash());

    let wider = manifest::<Wider>();
    let report = diff_contracts(&old, &wider.canonical_contract()).unwrap();
    assert_eq!(report.head_hash, wider.contract_hash());
    let summary = &report.summary;
    assert_eq!(
        (summary.breaking, summary.warning, summary.safe),
        (1, 0, 3),
        "{report:?}"
    );

    #[derive(Serialize, Deserialize, Type)]
    #[serde(tag = "kind")]
    enum Request {
        Read { id: u32 },
    }
    #[derive(Serialize, Deserialize, Type)]
    #[serde(tag = "type")]
    enum Request2 {
        Read { id: u32 },
    }
    let report = diff_contracts(
        &manifest::<Request>().canonical_contract(),
        &manifest::<Request2>().canonical_contract(),
    )
    .unwrap();
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.code == "EnumRepresentationChanged" && f.severity == Breaking),
        "{report:?}"
    );
}

#[test]
fn nullable_opaque_values_anonymous_branches_and_generic_aliases() {
    let opaque = json!(["opaque", "Codec", "abc"]);
    let nullable = json!(["null", opaque]);
    matrix(&opaque, &nullable, Safe, Breaking, "NullableAdded");

    let union = |ty: &str| json!(["enum", [], [variant("", ty), variant("", "str")]]);
    let old = union("i16");
    matrix(&old, &union("i32"), Safe, Breaking, "PrimitiveChanged");
    let alias = |ty: &str| {
        let mut op = operation();
        op[3] = json!(["ref", 0, [["prim", ty]]]);
        op[9] = json!([[1, ["generic", 0]]]);
        op
    };
    one(&alias("u32"), &alias("u8"), Breaking, "PrimitiveChanged");
    let mut inlined = operation();
    inlined[3] = json!(["prim", "u8"]);
    assert!(compare(&inlined, &alias("u8")).findings.is_empty());

    let tagged = |tag: &str| {
        let attrs = json!({"serde:container:tag":tag}).to_string();
        json!(["enum", attrs, [["Read", false, [], ["unit"]]]])
    };
    let (old, new) = (tagged("kind"), tagged("type"));
    matrix(&old, &new, Breaking, Breaking, "EnumRepresentationChanged");
}

#[test]
fn mutual_recursion_compares_each_direction_without_repeating_the_cycle() {
    let graph = |ty: &str| {
        let mut op = roots(&json!(["ref", 0, []]));
        op[9] = json!([
            [0, object(false, &json!(["ref", 1, []]))],
            [0, ["tuple", [["prim", ty], ["rec", 0, []]]]]
        ]);
        op
    };
    check_recursive_change(&graph("u16"), &graph("u32"), ".field[0]");
}

#[test]
fn real_serde_defaults_strict_inputs_and_output_omission() {
    #[derive(Serialize, Deserialize, Type)]
    #[serde(deny_unknown_fields)]
    struct Old {
        removed: String,
        name: String,
        note: Option<String>,
    }
    #[derive(Serialize, Deserialize, Type)]
    #[serde(deny_unknown_fields)]
    struct New {
        #[serde(default)]
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    }
    let old = manifest::<Old>().canonical_contract();
    let new = manifest::<New>().canonical_contract();
    let diff = diff_contracts(&old, &new).unwrap();
    for (path, code, severity) in [
        ("input.removed", "FieldRemoved", Breaking),
        ("output.removed", "FieldRemoved", Breaking),
        ("input.name", "FieldOptional", Safe),
        ("output.note", "FieldOptional", Breaking),
        ("output.note", "NullableRemoved", Safe),
    ] {
        assert!(
            diff.findings
                .iter()
                .any(|f| (f.path.as_str(), f.code, f.severity) == (path, code, severity)),
            "{diff:?}"
        );
    }
    assert_eq!(diff.summary.warning, 0, "{diff:?}");
}
