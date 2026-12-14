use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::strict_json::parse_strict;
use lean_bridge_runtime::test_support::TestTempDir;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

/// Ensures heavy Lake / Cargo builds run serially on memory-constrained hosts.
static SERIAL_GUARD: Mutex<()> = Mutex::new(());

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn lean_bridge_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lean-bridge")
}

fn copy_dir_filtered(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "target" || name_str == ".lake" || name_str == ".DS_Store" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ty = entry.file_type().unwrap();
        if ty.is_dir() {
            copy_dir_filtered(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

fn copy_counter_reference(dst: &Path) {
    let src = repo_root().join("examples/counter");
    copy_dir_filtered(&src, dst);

    let runtime_abs = repo_root().join("crates/lean-bridge-runtime");
    let cargo_path = dst.join("Cargo.toml");
    let raw_cargo = fs::read_to_string(&cargo_path).unwrap();
    let needle = "path = \"../../crates/lean-bridge-runtime\"";
    assert!(
        raw_cargo.contains(needle),
        "examples/counter/Cargo.toml missing expected relative runtime path"
    );
    let updated = raw_cargo.replace(
        needle,
        &format!("path = {:?}", runtime_abs.display().to_string()),
    );
    fs::write(cargo_path, updated).unwrap();
}

fn git_ok(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_spec_guard_json(
    cfg_path: &Path,
    base_ref: &str,
    allow_approved: bool,
    cargo_target_dir: &Path,
) -> (i32, serde_json::Value, Output) {
    let mut cmd = Command::new(lean_bridge_bin());
    cmd.env("CARGO_TARGET_DIR", cargo_target_dir)
        .args([
            "spec-guard",
            "--base-ref",
            base_ref,
            "--format",
            "json",
            "--config",
        ])
        .arg(cfg_path);
    if allow_approved {
        cmd.arg("--allow-approved-spec-changes");
    }
    let out = cmd.output().unwrap();
    let code = out.status.code().expect("process terminated by signal");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.trim().is_empty(),
        "spec-guard --format json must keep stderr empty (exit={code}), got stderr={stderr}"
    );
    let parsed: serde_json::Value = parse_strict(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON (exit={code}): {e}\nstdout={stdout}"));
    assert_eq!(parsed["exit_code"].as_i64(), Some(i64::from(code)));
    (code, parsed, out)
}

fn signal_codes(report: &serde_json::Value) -> Vec<String> {
    report["weakening_signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["code"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn cli_spec_guard_e2e_enforces_authority_matrix_with_real_git_and_lean() {
    let _serial = SERIAL_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let temp = TestTempDir::new("cli-spec-guard-e2e");
    let repo = temp.path().join("counter-repo");
    let cargo_target = temp.path().join("cargo-target");
    copy_counter_reference(&repo);

    git_ok(&repo, &["init", "-b", "main"]);
    fs::write(repo.join(".gitignore"), "target/\nspec/.lake/\n").unwrap();
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "chore: baseline approved spec"]);
    git_ok(&repo, &["checkout", "-b", "feat/agent-change"]);

    let cfg = repo.join("lean-bridge.toml");
    let rust_orig = fs::read_to_string(repo.join("src/counter.rs")).unwrap();
    let model_orig = fs::read_to_string(repo.join("spec/Models/Counter.lean")).unwrap();
    let proof_orig = fs::read_to_string(repo.join("spec/Proofs/Counter.lean")).unwrap();
    let gen_orig = fs::read_to_string(repo.join("spec/Generated/Counter.lean")).unwrap();
    let cases_orig = fs::read_to_string(repo.join("lean-bridge/cases.jsonl")).unwrap();
    let cfg_orig = fs::read_to_string(&cfg).unwrap();

    // 1. Pure Rust implementation edit -> ai_editable, audit skipped, Exit 0.
    fs::write(
        repo.join("src/counter.rs"),
        rust_orig.replacen("s.count < 3", "s.count <= 2", 1),
    )
    .unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::Success.as_i32());
    assert_eq!(rep["passed"], true);
    assert_eq!(rep["stages"]["drift"], "passed");
    assert_eq!(rep["stages"]["policy"], "passed");
    assert_eq!(rep["stages"]["audit"], "skipped");
    fs::write(repo.join("src/counter.rs"), &rust_orig).unwrap();

    // 2. Weakening Models/Counter.lean (multi-line `def inv`) -> TAUTOLOGICAL_INV, Exit 8.
    let weakened_model = model_orig.replacen("  s.count <= 3", "  true", 1);
    assert_ne!(weakened_model, model_orig);
    fs::write(repo.join("spec/Models/Counter.lean"), &weakened_model).unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::SpecGuardViolation.as_i32());
    assert_eq!(rep["failed_stage"], "policy");
    assert_eq!(rep["stages"]["audit"], "skipped");
    assert!(
        signal_codes(&rep).iter().any(|c| c == "TAUTOLOGICAL_INV"),
        "expected TAUTOLOGICAL_INV in {:?}",
        rep["weakening_signals"]
    );
    fs::write(repo.join("spec/Models/Counter.lean"), &model_orig).unwrap();

    // 3. Hand-edited Generated file -> Exit 1 (Drift).
    fs::write(
        repo.join("spec/Generated/Counter.lean"),
        format!("{gen_orig}\n-- unauthorized edit\n"),
    )
    .unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::Drift.as_i32());
    assert_eq!(rep["failed_stage"], "drift");
    assert!(!rep["changes"].as_array().unwrap().is_empty());
    fs::write(repo.join("spec/Generated/Counter.lean"), &gen_orig).unwrap();

    // 4a. Proofs/-only valid refactor -> real Lean build + audit passes -> Exit 0.
    fs::write(
        repo.join("spec/Proofs/Counter.lean"),
        format!("{proof_orig}\n-- Valid proof comment refinement by AI\n"),
    )
    .unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::Success.as_i32(), "report={rep}");
    assert_eq!(rep["stages"]["audit"], "passed");
    assert_eq!(rep["audit"]["passed"], true);

    // 4b. Proofs/ with `sorry` -> real Lean audit fails -> Exit 2.
    let sorry_proof = proof_orig.replacen("omega", "sorry", 1);
    assert_ne!(sorry_proof, proof_orig);
    fs::write(repo.join("spec/Proofs/Counter.lean"), &sorry_proof).unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::ProofAuditFailure.as_i32());
    assert_eq!(rep["failed_stage"], "audit");

    // 4c. Proofs/ with `initialize` -> blocked statically in policy BEFORE stage_audit -> Exit 8 even with override!
    fs::write(
        repo.join("spec/Proofs/Counter.lean"),
        format!("{proof_orig}\ninitialize IO.println \"forged\"\n"),
    )
    .unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", true, &cargo_target);
    assert_eq!(code, ExitCode::SpecGuardViolation.as_i32());
    assert_eq!(rep["failed_stage"], "policy");
    assert_eq!(rep["stages"]["audit"], "skipped");
    assert!(signal_codes(&rep)
        .iter()
        .any(|c| c == "UNSOUND_LEAN_INITIALIZER"));
    fs::write(repo.join("spec/Proofs/Counter.lean"), &proof_orig).unwrap();

    // 5a. Deleting a fixture in cases.jsonl -> Exit 8 + FIXTURE_REMOVED_OR_EDITED.
    let truncated_cases: String = cases_orig
        .lines()
        .take(1)
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(repo.join("lean-bridge/cases.jsonl"), &truncated_cases).unwrap();
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::SpecGuardViolation.as_i32());
    assert!(signal_codes(&rep)
        .iter()
        .any(|c| c == "FIXTURE_REMOVED_OR_EDITED"));
    fs::write(repo.join("lean-bridge/cases.jsonl"), &cases_orig).unwrap();

    // 5b. Decreasing proptest_cases in lean-bridge.toml (after re-running gen-tests) -> Exit 8 without override, Exit 0 with approved override + real Lean audit.
    let weakened_cfg = cfg_orig.replacen("proptest_cases = 1000", "proptest_cases = 10", 1);
    assert_ne!(weakened_cfg, cfg_orig);
    fs::write(&cfg, &weakened_cfg).unwrap();
    let gen_out = Command::new(lean_bridge_bin())
        .env("CARGO_TARGET_DIR", &cargo_target)
        .args(["gen-tests", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        gen_out.status.success(),
        "gen-tests failed: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );
    let (code, rep, _) = run_spec_guard_json(&cfg, "main", false, &cargo_target);
    assert_eq!(code, ExitCode::SpecGuardViolation.as_i32(), "report={rep}");
    assert!(signal_codes(&rep)
        .iter()
        .any(|c| c == "CONFIG_VERIFICATION_WEAKENED"));

    let (code, rep, _) = run_spec_guard_json(&cfg, "main", true, &cargo_target);
    assert_eq!(code, ExitCode::Success.as_i32(), "report={rep}");
    assert_eq!(rep["approved_override"], true);
    assert_eq!(rep["stages"]["audit"], "passed");
}
