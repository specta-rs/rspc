#![allow(clippy::unwrap_used)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};

fn run(dir: &Path, args: &[&str], expected: i32) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-rspc"))
        .current_dir(dir)
        .args(["rspc", "diff"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(expected), "{args:?}: {output:?}");
    output
}

fn error(dir: &Path, args: &[&str], message: &str) {
    let output = run(dir, args, 2);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(message), "{args:?}: {stderr}");
    assert!(output.stdout.is_empty());
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write =
        |name: &str, value: Value| fs::write(dir.path().join(name), value.to_string()).unwrap();
    let snapshot = |variants: Value| {
        let path = ["team", "list"];
        let input = json!(["tuple", []]);
        let output = json!(["enum", [], variants]);
        let error = json!(["prim", "str"]);
        let op = json!(["op", path, "query", input, output, error, [], [], null, []]);
        json!(["rspc-contract-v1", [[path, "cached", op]]])
    };
    let variant = |name: &str| json!([name, false, [], ["unit"]]);
    write("base", snapshot(json!([variant("A")])));
    write("wider", snapshot(json!([variant("A"), variant("B")])));
    write("empty", json!(["rspc-contract-v1", []]));
    dir
}

#[test]
fn policy_is_opt_in_and_reports_survive_failure() {
    let tmp = fixture();
    let dir = tmp.path();
    let output = run(dir, &["base", "empty"], 0);
    let text = String::from_utf8(output.stdout).unwrap();
    for token in [
        "team.list",
        "OperationRemoved",
        "1 breaking, 0 warning, 0 safe",
    ] {
        assert!(text.contains(token), "{text}");
    }
    for (mode, breaking, warning) in [("none", 0, 0), ("breaking", 1, 0), ("warning", 1, 1)] {
        run(dir, &["base", "empty", "--fail-on", mode], breaking);
        run(dir, &["empty", "base", "--fail-on", mode], 0);
        let output = run(
            dir,
            &["base", "wider", "--format", "json", "--fail-on", mode],
            warning,
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            report["summary"],
            json!({"breaking":0,"warning":1,"safe":0})
        );
        assert_ne!(report["baseHash"], report["headHash"]);
        assert!(report["baseHash"].as_str().unwrap().starts_with("v1-"));
        let finding = &report["findings"][0];
        assert_eq!(finding["operation"], json!(["team", "list"]));
        assert_eq!(finding["severity"], "warning");
        assert_eq!(finding["code"], "OutputEnumWidened");
        assert_eq!(finding["path"], "output::B");
    }
    run(
        dir,
        &["base", "base", "--format", "text", "--fail-on", "warning"],
        0,
    );
}

#[test]
fn invalid_snapshots_and_usage_are_errors_even_without_a_policy() {
    let tmp = fixture();
    let dir = tmp.path();
    fs::write(dir.join("bad"), "{").unwrap();
    fs::write(dir.join("runtime"), r#"{"operations":[]}"#).unwrap();
    for (args, message) in [
        (&["bad", "base"][..], "invalid base JSON"),
        (&["base", "bad"], "invalid head JSON"),
        (&["base", "runtime"], "invalid head contract"),
        (&["missing", "base"], "reading missing"),
        (&["base"], "HEAD"),
        (&["base", "empty", "--", "unused"], "cannot be used"),
        (&["base", "empty", "--contract", "inner"], "cannot be used"),
    ] {
        error(dir, args, message);
    }
}

#[cfg(unix)]
#[test]
fn generator_is_staged_and_cannot_pollute_json_or_select_external_files() {
    let tmp = fixture();
    let dir = tmp.path();
    let before = fs::read(dir.join("base")).unwrap();
    let generate = r#"
        echo logs
        echo "$RSPC_OUT_DIR" > stage
        mkdir "$RSPC_OUT_DIR/nested"
        cp wider "$RSPC_OUT_DIR/nested/api.json"
    "#;
    let args = ["base", "--format", "json", "--contract", "nested/api.json"];
    let command = ["--", "sh", "-c", generate];
    let output = run(dir, &[args.as_slice(), &command].concat(), 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("logs"));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["warning"], 1);
    let stage = fs::read_to_string(dir.join("stage")).unwrap();
    assert!(!Path::new(stage.trim()).exists());
    let symlink = r#"ln -s "$PWD/base" "$RSPC_OUT_DIR/contract.json""#;
    for (script, message) in [
        ("exit 42", "generator failed"),
        ("true", "contract.json"),
        (symlink, "regular file"),
    ] {
        error(dir, &["base", "--", "sh", "-c", script], message);
    }
    let outside = ["base", "--contract", "../base", "--", "sh", "-c", "true"];
    error(dir, &outside, "relative");
    assert_eq!(fs::read(dir.join("base")).unwrap(), before);
}
