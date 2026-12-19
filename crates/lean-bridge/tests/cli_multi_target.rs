use lean_bridge_runtime::test_support::TestTempDir;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

const CONFIG: &str = r#"
schema_version = 1

[project]
rust_manifest = "Cargo.toml"

[generation.ranges]
"State.count" = [0, 3]

[verification]
mode = "exhaustive"

[[targets]]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "cases/counter.jsonl"
lean_dir = "spec/counter"
generated_tests_path = "tests/bridge_counter.rs"

[[targets]]
id = "Backup"
source = "src/backup.rs"
module = "backup"
transition = "step"
cases_file = "cases/backup.jsonl"
lean_dir = "spec/backup"
generated_tests_path = "tests/bridge_backup.rs"
"#;

fn cli(root: &Path, args: &[&str], code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{args:?}\n{stdout}\n{stderr}"
    );
    if stdout.is_empty() {
        stderr
    } else {
        stdout
    }
}

fn setup(root: &Path) {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let reference = repo.join("examples/counter");
    let runtime = repo
        .join("crates/lean-bridge-runtime")
        .canonicalize()
        .unwrap();
    let manifest = fs::read_to_string(reference.join("Cargo.toml"))
        .unwrap()
        .replace(
            "../../crates/lean-bridge-runtime",
            runtime.to_str().unwrap(),
        );
    fs::write(root.join("Cargo.toml"), manifest).unwrap();
    fs::copy(reference.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    fs::write(root.join("lean-bridge.toml"), CONFIG).unwrap();

    for directory in ["src", "cases", "spec/counter", "spec/backup"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::write(
        root.join("src/lib.rs"),
        "pub mod counter;\npub mod backup;\n",
    )
    .unwrap();

    for (module, id) in [("counter", "Counter"), ("backup", "Backup")] {
        fs::copy(
            reference.join("src/counter.rs"),
            root.join(format!("src/{module}.rs")),
        )
        .unwrap();
        fs::copy(
            reference.join("lean-bridge/cases.jsonl"),
            root.join(format!("cases/{module}.jsonl")),
        )
        .unwrap();
        let lean_dir = root.join("spec").join(module);
        for path in [
            "lakefile.toml",
            "lean-toolchain",
            "Models/Counter.lean",
            "Proofs/Counter.lean",
        ] {
            let source = fs::read_to_string(reference.join("spec").join(path)).unwrap();
            let dest = lean_dir.join(path.replace("Counter", id));
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(dest, source.replace("Counter", id)).unwrap();
        }
    }
}

#[test]
fn rejects_multi_target_output_collisions_before_writing() {
    let tmp = TestTempDir::new("multi-target-collision");
    setup(tmp.path());
    fs::write(
        tmp.path().join("lean-bridge.toml"),
        CONFIG.replace("tests/bridge_backup.rs", "tests/BRIDGE_COUNTER.rs"),
    )
    .unwrap();
    let error = cli(tmp.path(), &["sync"], 4);
    assert!(error.contains("generated_tests_path"), "{error}");
    assert!(!tmp.path().join("spec/counter/Generated").exists());

    let selected = ["verify", "--target", "Counter", "--format", "json"];
    let report: Value = serde_json::from_str(&cli(tmp.path(), &selected, 4)).unwrap();
    assert_eq!(report["targets"][0]["failed_stage"], "config");
    assert!(report["targets"][0]["diagnostics"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("unique Cargo integration test filename"));
    assert!(!tmp.path().join("target/lean-bridge").exists());

    let guard = ["spec-guard", "--base-ref", "HEAD", "--format", "json"];
    let report: Value = serde_json::from_str(&cli(tmp.path(), &guard, 4)).unwrap();
    assert_eq!(report["exit_code"], 4);
    assert_eq!(report["targets"][0]["failed_stage"], "config");
    assert!(report["targets"][0]["diagnostics"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("unique Cargo integration test filename"));
}

#[cfg(unix)]
#[test]
fn rejects_a_source_symlink_to_another_targets_output() {
    let tmp = TestTempDir::new("multi-target-source-link");
    setup(tmp.path());
    fs::remove_file(tmp.path().join("src/backup.rs")).unwrap();
    std::os::unix::fs::symlink(
        "../tests/bridge_counter.rs",
        tmp.path().join("src/backup.rs"),
    )
    .unwrap();
    let error = cli(tmp.path(), &["gen-tests"], 4);
    assert!(error.contains("symbolic link"), "{error}");
    assert!(!tmp.path().join("tests/bridge_counter.rs").exists());
}

#[test]
fn verifies_both_targets_and_keeps_drift_and_replay_local_to_one_target() {
    let tmp = TestTempDir::new("multi-target-e2e");
    let root = tmp.path();
    setup(root);
    for args in [
        &["sync"][..],
        &["gen-tests"],
        &["sync", "--check"],
        &["gen-tests", "--check"],
    ] {
        cli(root, args, 0);
    }
    let unknown = cli(
        root,
        &["verify", "--target", "Missing", "--format", "json"],
        4,
    );
    assert!(
        unknown.contains("unknown verify target 'Missing'"),
        "{unknown}"
    );
    assert!(!root.join("target/lean-bridge").exists());
    let verify = ["verify", "--format", "json"];
    let report: Value = serde_json::from_str(&cli(root, &verify, 0)).unwrap();
    assert_eq!(report["passed"], true);
    assert_eq!(report["targets"].as_array().unwrap().len(), 2);
    for (i, id) in ["Counter", "Backup"].into_iter().enumerate() {
        let target = &report["targets"][i];
        assert_eq!(target["target"], id);
        assert_eq!(target["conformance"]["exhaustive_valid_cases_executed"], 8);
        let run_id = target["run_id"].as_str().unwrap();
        assert!(root
            .join(format!(
                "target/lean-bridge/{id}/run-{run_id}/completion.json"
            ))
            .is_file());
    }

    let backup_test = root.join("tests/bridge_backup.rs");
    let original_test = fs::read(&backup_test).unwrap();
    fs::write(
        &backup_test,
        [original_test.as_slice(), b"// drift\n"].concat(),
    )
    .unwrap();
    let report: Value = serde_json::from_str(&cli(root, &verify, 1)).unwrap();
    assert_eq!(report["targets"][0]["passed"], true);
    assert_eq!(report["targets"][1]["failed_stage"], "drift");
    assert_eq!(report["targets"][1]["target"], "Backup");
    let junit = cli(root, &["verify", "--format", "junit"], 1);
    assert!(junit.contains(r#"<testsuite name="Counter" tests="5" failures="0""#));
    assert!(junit.contains(r#"<testsuite name="Backup" tests="5" failures="1""#));
    assert!(junit.contains(r#"<failure type="exit_1""#));
    let backup_runs = root.join("target/lean-bridge/Backup");
    let before = fs::read_dir(&backup_runs).unwrap().count();
    let selected = ["verify", "--target", "Counter"];
    let report: Value = serde_json::from_str(&cli(
        root,
        &[&selected[..], &["--format", "json"]].concat(),
        0,
    ))
    .unwrap();
    let targets = report["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0]["target"], "Counter");
    assert_eq!(targets[0]["passed"], true);
    let junit = cli(root, &[&selected[..], &["--format", "junit"]].concat(), 0);
    assert!(junit.contains(r#"<testsuite name="Counter""#));
    assert!(!junit.contains("Backup"));
    let human = cli(root, &selected, 0);
    assert!(human.contains("Counter"));
    assert!(!human.contains("Backup"));
    assert_eq!(fs::read_dir(backup_runs).unwrap().count(), before);
    fs::write(&backup_test, original_test).unwrap();

    let backup_src = root.join("src/backup.rs");
    let original_src = fs::read_to_string(&backup_src).unwrap();
    let faulty_src = original_src.replace("checked_add(1)", "checked_add(0)");
    assert_ne!(original_src, faulty_src);
    thread::sleep(Duration::from_millis(1100));
    fs::write(&backup_src, faulty_src).unwrap();
    let report: Value = serde_json::from_str(&cli(root, &verify, 3)).unwrap();
    assert_eq!(report["targets"][0]["passed"], true);
    let case = report["targets"][1]["replay_file"].as_str().unwrap();
    assert!(case.starts_with("target/lean-bridge/Backup/"), "{case}");
    let backup_lean = root.join("spec/backup");
    let snippet = cli(root, &["lean-repro", case], 0);
    fs::write(backup_lean.join("Counterexample.lean"), snippet).unwrap();
    let eval = Command::new("lake")
        .args(["env", "lean", "Counterexample.lean"])
        .current_dir(backup_lean)
        .output()
        .unwrap();
    assert!(eval.status.success(), "{eval:?}");
    let evaluated: Value = serde_json::from_slice(&eval.stdout).unwrap();
    assert_eq!(evaluated["savedExpected"], report["targets"][1]["expected"]);
    let replay = ["replay", case, "--format", "json"];
    let report: Value = serde_json::from_str(&cli(root, &replay, 3)).unwrap();
    assert_eq!(report["target"], "Backup");
    assert_eq!(report["same_failure_classification"], true);
    thread::sleep(Duration::from_millis(1100));
    fs::write(backup_src, original_src).unwrap();
    let report: Value = serde_json::from_str(&cli(root, &replay, 0)).unwrap();
    assert_eq!(report["target"], "Backup");
    assert_eq!(report["resolved"], true);

    let mut unknown_case: Value =
        serde_json::from_slice(&fs::read(root.join(case)).unwrap()).unwrap();
    unknown_case["target_id"] = "Unconfigured".into();
    fs::write(
        root.join("unknown.json"),
        serde_json::to_vec(&unknown_case).unwrap(),
    )
    .unwrap();
    let report: Value = serde_json::from_str(&cli(
        root,
        &["replay", "unknown.json", "--format", "json"],
        4,
    ))
    .unwrap();
    assert!(report["diagnostics"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("unknown target 'Unconfigured'"));
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-c")
        .arg("user.name=lean-bridge test")
        .arg("-c")
        .arg("user.email=lean-bridge@example.invalid")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn spec_guard_protects_paths_from_removed_targets() {
    let tmp = TestTempDir::new("multi-target-guard");
    let root = tmp.path();
    setup(root);
    cli(root, &["sync"], 0);
    cli(root, &["gen-tests"], 0);
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let guard = ["spec-guard", "--base-ref", "HEAD", "--format", "json"];
    let baseline: Value = serde_json::from_str(&cli(root, &guard, 0)).unwrap();
    assert_eq!(baseline["targets"].as_array().unwrap().len(), 2);

    let (remaining, _) = CONFIG.rsplit_once("[[targets]]").unwrap();
    fs::write(root.join("lean-bridge.toml"), remaining).unwrap();
    fs::remove_file(root.join("tests/bridge_backup.rs")).unwrap();
    fs::remove_file(root.join("spec/backup/Models/Backup.lean")).unwrap();
    let rejected: Value = serde_json::from_str(&cli(root, &guard, 8)).unwrap();
    let changes = rejected["targets"][0]["changes"].as_array().unwrap();
    assert!(changes.iter().any(|change| {
        change["path"] == "spec/backup/Models/Backup.lean"
            && change["authority"] == "protected_spec"
    }));
}
