#![cfg(unix)]

use lean_bridge_runtime::test_support::TestTempDir;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn stub(bin: &Path, name: &str, body: &str) {
    let path = bin.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn broken_project_keeps_independent_host_diagnostics() {
    let temp = TestTempDir::new("doctor-broken-config");
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    stub(&bin, "rustc", "printf 'rustc 1.90.0\n'");
    stub(&bin, "cargo", "printf 'cargo 1.90.0\n'");
    let config = temp.path().join("lean-bridge.toml");
    fs::write(&config, "[").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
        .args(["doctor", "--format", "json"])
        .current_dir(temp.path())
        .env("PATH", bin)
        .env_remove("CARGO")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["passed"], false);
    let checks = report["checks"].as_array().unwrap();
    let status = |name: &str| {
        checks
            .iter()
            .find(|check| check["check"] == name)
            .map(|check| check["status"].as_str().unwrap())
            .unwrap_or_else(|| panic!("missing {name}: {report}"))
    };
    assert_eq!(status("rustc"), "pass");
    assert_eq!(status("cargo"), "pass");
    assert_eq!(status("config"), "fail");
    assert_eq!(status("generated"), "unverified");
    assert_eq!(fs::read_to_string(config).unwrap(), "[");
    assert!(!temp.path().join("target").exists());
}

#[test]
fn checks_the_exact_lean_version_and_preserves_files_on_failure() {
    let temp = TestTempDir::new("doctor-pinned-version");
    let root = temp.path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    stub(&bin, "rustc", "printf 'rustc 1.90.0\n'");
    stub(
        &bin,
        "cargo",
        "case \"$1\" in --version) printf 'cargo 1.90.0\n';; *) exit 1;; esac",
    );
    stub(&bin, "lean", "printf 'Lean (version 4.34.10, stub)\n'");
    stub(
        &bin,
        "lake",
        "printf 'Lake version 5.0.0 (Lean version 4.34.1)\n'",
    );
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/counter");
    fs::copy(
        example.join("lean-bridge.toml"),
        root.join("lean-bridge.toml"),
    )
    .unwrap();
    fs::create_dir(root.join("spec")).unwrap();
    fs::copy(
        example.join("spec/lean-toolchain"),
        root.join("spec/lean-toolchain"),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
            .args(args)
            .current_dir(root)
            .env("PATH", &bin)
            .env_remove("CARGO")
            .output()
            .unwrap()
    };
    let out = run(&["doctor", "--format", "json"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    for (name, status) in [
        ("lean", "fail"),
        ("lake", "pass"),
        ("fixtures", "fail"),
        ("generated", "unverified"),
    ] {
        assert!(
            report["checks"].as_array().unwrap().iter().any(|check| {
                check["target"] == "Counter" && check["check"] == name && check["status"] == status
            }),
            "{name} must have status {status}: {report}"
        );
    }
    fs::remove_file(bin.join("lean")).unwrap();
    let out = run(&["doctor"]);
    assert_eq!(out.status.code(), Some(4));
    let output = String::from_utf8(out.stdout).unwrap();
    assert!(output.contains("[FAIL] Counter/lean: lean is missing from PATH"));

    stub(
        &bin,
        "elan",
        r#"if [ "$#" -ne 4 ] || [ "$1" != run ] ||
            [ "$2" != leanprover/lean4:v4.34.1 ] || [ "$4" != --version ]; then
            printf 'unexpected Elan request' >&2
            exit 9
        fi
        case "$3" in
            lean|lake) printf 'pinned toolchain is not installed' >&2; exit 1;;
            *) exit 9;;
        esac"#,
    );
    fs::remove_file(bin.join("lake")).unwrap();
    for tool in ["lean", "lake"] {
        fs::hard_link(bin.join("elan"), bin.join(tool)).unwrap();
    }
    let out = run(&["doctor", "--format", "json"]);
    assert_eq!(out.status.code(), Some(4));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    for tool in ["lean", "lake"] {
        assert!(
            report["checks"].as_array().unwrap().iter().any(|check| {
                check["target"] == "Counter"
                    && check["check"] == tool
                    && check["status"] == "fail"
                    && check["detail"]
                        .as_str()
                        .unwrap()
                        .contains("pinned toolchain is not installed")
            }),
            "{report}"
        );
    }

    assert!(!root.join("target").exists());
    assert!(!root.join("spec/.lake").exists());
}

#[test]
fn successful_project_checks_lockfile_and_reports_generated_drift() {
    let temp = TestTempDir::new("doctor-counter");
    let root = temp.path();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/counter");
    for relative in [
        "Cargo.toml",
        "Cargo.lock",
        "lean-bridge.toml",
        "src/lib.rs",
        "src/counter.rs",
        "lean-bridge/cases.jsonl",
        "spec/lakefile.toml",
        "spec/lean-toolchain",
        "spec/Models/Counter.lean",
        "spec/Proofs/Counter.lean",
        "spec/Generated/Audit.lean",
        "spec/Generated/Counter.lean",
        "spec/Generated/Goals.lean",
        "spec/Generated/Oracle.lean",
        "tests/lean_bridge_generated.rs",
    ] {
        let dest = root.join(relative);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(example.join(relative), dest).unwrap();
    }
    let runtime = example
        .join("../../crates/lean-bridge-runtime")
        .canonicalize()
        .unwrap();
    let manifest = root.join("Cargo.toml");
    let contents = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        contents.replace(
            "../../crates/lean-bridge-runtime",
            runtime.to_str().unwrap(),
        ),
    )
    .unwrap();

    let execute = || {
        Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
            .args(["doctor", "--format", "json"])
            .current_dir(root)
            .output()
            .unwrap()
    };
    let healthy = execute();
    assert!(healthy.status.success(), "{healthy:?}");
    let data: Value = serde_json::from_slice(&healthy.stdout).unwrap();
    assert_eq!(data["passed"], true);

    let generated = root.join("tests/lean_bridge_generated.rs");
    let drifted = fs::read_to_string(&generated).unwrap() + "\n// drift\n";
    fs::write(&generated, &drifted).unwrap();
    let broken = execute();
    assert_eq!(broken.status.code(), Some(4), "{broken:?}");
    let data: Value = serde_json::from_slice(&broken.stdout).unwrap();
    assert!(data["checks"].as_array().unwrap().iter().any(|check| {
        check["target"] == "Counter" && check["check"] == "generated" && check["status"] == "fail"
    }));
    assert_eq!(fs::read_to_string(generated).unwrap(), drifted);
    assert!(!root.join("spec/.lake").exists());
    assert!(!root.join("target").exists());
}
