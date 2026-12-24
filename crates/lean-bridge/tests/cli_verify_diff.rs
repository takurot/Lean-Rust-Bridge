use lean_bridge_runtime::test_support::TestTempDir;
use serde_json::{json, Value};
use std::{fs, process::Command};

fn report(target: &str) -> Value {
    let metric = json!({"covered": 2, "total": "4", "pct_bps": 5000});
    json!({
        "schema_version": 1, "target": target, "passed": true, "exit_code": 0,
        "duration_ms": 42, "seed": "42", "rng_algorithm": "ChaCha", "ir_digest": "ir",
        "stages": {"config":"passed","drift":"passed","audit":"passed",
                   "rust_build":"passed","conformance":"passed"},
        "execution_record": {"hashes": {
            "config":"config","lean_model":"model","lean_proof":"proof","cases_file":"cases",
            "target_source":"rust"
        }},
        "conformance": {"duration_ms": 20, "coverage": {
            "domain_scope": {"requested_mode":"auto","effective_mode":"exhaustive",
                             "configured_ranges":{"State.count":["0","3"]}},
            "states":metric,"events":metric,"transitions":metric,"errors":metric,"boundaries":metric
        }}
    })
}

fn aggregate(targets: &[Value]) -> Value {
    let first_failure = targets.iter().find(|target| target["passed"] == false);
    json!({
        "schema_version":1, "exit_code":first_failure.map_or(json!(0), |t| t["exit_code"].clone()),
        "passed":first_failure.is_none(), "targets":targets
    })
}

fn diff(before: &Value, after: &Value) -> (i32, String) {
    let tmp = TestTempDir::new("verify-diff");
    let baseline = tmp.path().join("baseline.json");
    let current = tmp.path().join("current.json");
    fs::write(&baseline, before.to_string()).unwrap();
    fs::write(&current, after.to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
        .args(["verify", "diff"])
        .args([baseline, current])
        .args(["--format", "json"])
        .output()
        .unwrap();
    let code = result.status.code().unwrap();
    let stream = if code == 4 {
        result.stderr
    } else {
        result.stdout
    };
    (code, String::from_utf8(stream).unwrap())
}

#[test]
fn compares_by_target_id_and_ignores_time_for_regression() {
    let a = report("A");
    let b = report("B");
    let mut slower = a.clone();
    slower["duration_ms"] = json!(200);
    let (code, output) = diff(&aggregate(&[a, b.clone()]), &aggregate(&[b, slower]));
    assert_eq!(code, 0, "{output}");
    let result: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(result["regression"], false);
    assert_eq!(result["targets"][0]["target"], "A");
    assert_eq!(
        result["targets"][0]["duration_ms"],
        json!({"baseline":42,"current":200})
    );
    assert_eq!(
        result["targets"][0]["coverage"]["transitions"]["baseline"]["untested"],
        "2"
    );
    assert_eq!(
        result["targets"][0]["coverage"]["transitions"]["change"],
        "unchanged"
    );
}

#[test]
fn distinguishes_a_new_counterexample_from_changed_preconditions() {
    let before = report("A");
    let mut after = before.clone();
    after["passed"] = json!(false);
    after["exit_code"] = json!(3);
    after["stages"]["conformance"] = json!("failed");
    after["conformance"] = Value::Null;
    after["stage"] = json!("fixtures");
    after["code"] = json!("RESULT_VALUE_MISMATCH");
    after["input"] = json!({"state":{},"event":{}});
    after["actual"] = json!({"ok":{}});
    let (code, output) = diff(&before, &after);
    assert_eq!(code, 3, "{output}");
    let result: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(result["targets"][0]["counterexample"]["change"], "added");
    assert_eq!(
        result["targets"][0]["coverage"]["transitions"]["current"],
        Value::Null
    );

    after["seed"] = json!("43");
    let (code, output) = diff(&before, &after);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("seed changed"), "{output}");
}

#[test]
fn reports_changed_ranges_and_denominators_without_rating_them() {
    let before = report("A");
    let mut after = before.clone();
    let coverage = &mut after["conformance"]["coverage"];
    coverage["domain_scope"]["configured_ranges"]["State.count"] = json!(["0", "5"]);
    coverage["transitions"]["total"] = json!("10");
    let (code, output) = diff(&before, &after);
    assert_eq!(code, 0, "{output}");
    let result: Value = serde_json::from_str(&output).unwrap();
    let comparison = &result["targets"][0]["coverage"]["transitions"];
    assert_eq!(comparison["change"], "incomparable");
    assert_eq!(comparison["current"]["untested"], "8");
    assert!(output.contains("configured ranges changed"), "{output}");
    assert!(output.contains("denominator changed"), "{output}");
}

#[test]
fn handles_legacy_reports_and_rejects_invalid_documents() {
    let mut old = report("Old");
    old.as_object_mut().unwrap().remove("conformance");
    old.as_object_mut().unwrap().remove("execution_record");
    let (code, output) = diff(&old, &old);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("missing"), "{output}");
    let (code, output) = diff(&old, &report("New"));
    assert_eq!(code, 0, "{output}");
    assert!(
        output.contains("\"added\"") && output.contains("\"removed\""),
        "{output}"
    );
    for invalid in [
        json!({"schema_version": 99}),
        json!({"schema_version": 1, "passed":true,"exit_code":0}),
        aggregate(&[old.clone(), old.clone()]),
    ] {
        let (code, output) = diff(&old, &invalid);
        assert_eq!(code, 4, "{output}");
        assert!(output.contains("current.json"), "{output}");
    }
}

#[test]
fn lower_coverage_at_equal_scope_is_a_regression_even_when_both_runs_pass() {
    let before = report("A");
    let mut after = before.clone();
    after["execution_record"]["hashes"]["target_source"] = json!("changed rust");
    after["conformance"]["coverage"]["transitions"]["covered"] = json!(1);
    let (code, output) = diff(&before, &after);
    assert_eq!(code, 3, "{output}");
    let row: Value = serde_json::from_str::<Value>(&output).unwrap()["targets"][0].clone();
    assert_eq!(row["coverage"]["transitions"]["change"], "decreased");
    assert_eq!(row["coverage"]["transitions"]["current"]["pct_bps"], 2500);
    assert_eq!(
        row["hashes_changed"]["target_source"]["current"],
        "changed rust"
    );

    after["conformance"]["coverage"]["domain_scope"]["effective_mode"] = json!("random");
    let (code, output) = diff(&before, &after);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("effective mode changed"), "{output}");

    after["conformance"]["coverage"]["transitions"]["total"] = json!("0");
    let (code, output) = diff(&before, &after);
    assert_eq!(code, 4, "{output}");
    assert!(output.contains("covered exceeds denominator"), "{output}");
}

#[test]
fn rejects_inconsistent_stage_order_and_counterexamples_on_passing_reports() {
    let baseline = report("A");
    let mut broken = baseline.clone();
    broken["stages"]["audit"] = json!("skipped");
    let (code, diagnostic) = diff(&baseline, &broken);
    assert_eq!(code, 4, "{diagnostic}");
    assert!(diagnostic.contains("stage order"), "{diagnostic}");

    let mut broken = baseline.clone();
    broken["stage"] = json!("fixtures");
    let (code, diagnostic) = diff(&baseline, &broken);
    assert_eq!(code, 4, "{diagnostic}");
    assert!(
        diagnostic.contains("unexpected counterexample"),
        "{diagnostic}"
    );
}

#[test]
fn lists_multiple_unidentified_failures_without_pairing_them() {
    let mut failed = report("A");
    failed["passed"] = json!(false);
    failed["exit_code"] = json!(4);
    failed["target"] = Value::Null;
    failed["stages"] = json!({"config":"failed","drift":"skipped","audit":"skipped",
                                   "rust_build":"skipped","conformance":"skipped"});
    let (code, output) = diff(&report("A"), &aggregate(&[failed.clone(), failed]));
    assert_eq!(code, 0, "{output}");
    let value: Value = serde_json::from_str(&output).unwrap();
    let rows = value["targets"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["change"], "removed");
    assert!(rows[1..].iter().all(|row| row["change"] == "unidentified"
        && row["stages"]["baseline"].is_null()
        && row["stages"]["current"]["config"] == "failed"));
}
