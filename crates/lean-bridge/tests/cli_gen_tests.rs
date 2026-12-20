use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::{
    completion_json_path, verify_completion_record, HarnessFailureCode,
};
use lean_bridge_runtime::test_support::TestTempDir;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const COUNTER_RUST_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub count: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Inc,
    Dec,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Full,
    Empty,
}

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}
"#;

const BUGGY_COUNTER_RUST_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub count: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Inc,
    Dec,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Full,
    Empty,
}

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Inc => Ok(State { count: 0 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Dec => Err(Error::Empty),
    }
}
"#;

// Exercises >10 struct fields (12 fields), field-name shadowing (u8/bool/map/wire),
// nested composite types, u64/u16 payloads, and nested module paths (`src/nested/core.rs`).
const ADVERSARIAL_RUST_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Inner {
    pub flag: bool,
    pub val: u64,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
#[allow(non_snake_case)]
pub struct State {
    pub u8: u8,
    pub bool: bool,
    pub map: u16,
    pub wire: u32,
    pub Ok: u64,
    pub Err: Inner,
    pub f6: u8,
    pub f7: u8,
    pub f8: u8,
    pub f9: u8,
    pub f10: bool,
    pub f11: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Tick,
    Reset,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    BadU16(u16),
    BadInner(Inner),
    Stopped,
}

/// @lean_bridge transition
pub fn advance(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Tick if s.u8 > 200 => Err(Error::BadU16(s.map)),
        Event::Tick => Ok(s),
        Event::Reset if !s.bool => Err(Error::BadInner(s.Err)),
        Event::Reset => Err(Error::Stopped),
    }
}
"#;

const MOCK_COUNTER_ORACLE_SRC: &str = r#"use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let fail_handshake = args.iter().any(|a| a == "--fail-handshake");

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = serde_json::from_str(&line).expect("valid request JSON");
        let id = req["id"].as_u64().unwrap_or(0);
        let op = req["op"].as_str().unwrap_or("");

        let resp = match op {
            "handshake" => json!({
                "v": 1,
                "id": id,
                "ok": !fail_handshake,
                "target": req["target"],
                "ir_digest": req["ir_digest"],
            }),
            "validate" => {
                let count: u8 = req["state"]["count"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(255);
                json!({
                    "v": 1,
                    "id": id,
                    "valid": count <= 3,
                })
            }
            "check" => {
                let count: u8 = req["state"]["count"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(255);
                let event = req["event"]["tag"].as_str().unwrap_or("");
                let expected = match event {
                    "Inc" if count < 3 => json!({"ok": {"count": (count + 1).to_string()}}),
                    "Dec" if count > 0 => json!({"ok": {"count": (count - 1).to_string()}}),
                    "Inc" => json!({"err": {"tag": "Full"}}),
                    "Dec" => json!({"err": {"tag": "Empty"}}),
                    _ => panic!("unexpected event tag {event}"),
                };
                let actual_valid = match req.get("actual").and_then(|a| a.get("ok")) {
                    Some(st) => st["count"]
                        .as_str()
                        .and_then(|s| s.parse::<u8>().ok())
                        .is_some_and(|c| c <= 3),
                    None => true,
                };
                let actual_matches = req["actual"] == expected;
                json!({
                    "v": 1,
                    "id": id,
                    "valid": count <= 3,
                    "expected": expected,
                    "expectedValid": true,
                    "expectedPost": true,
                    "actualValid": actual_valid,
                    "post": actual_matches,
                })
            }
            other => panic!("unexpected op {other}"),
        };

        writeln!(out, "{resp}").unwrap();
        out.flush().unwrap();
    }
}
"#;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn runtime_crate_path() -> PathBuf {
    repo_root().join("crates/lean-bridge-runtime")
}

fn write_counter_cargo_and_src(root: &Path, pkg_name: &str, lib_name: &str, src: &str) {
    let runtime_path = runtime_crate_path();
    let cargo_toml = format!(
        "[package]\n\
         name = \"{pkg_name}\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\n\
         [workspace]\n\n\
         [lib]\n\
         name = \"{lib_name}\"\n\
         path = \"src/lib.rs\"\n\n\
         [[bin]]\n\
         name = \"mock_oracle\"\n\
         path = \"src/bin/mock_oracle.rs\"\n\n\
         [dependencies]\n\
         serde_json = \"1.0\"\n\n\
         [dev-dependencies]\n\
         lean-bridge-runtime = {{ path = {:?} }}\n\
         proptest = \"1\"\n\
         serde = {{ version = \"1.0\", features = [\"derive\"] }}\n",
        runtime_path.display().to_string()
    );
    fs::write(root.join("Cargo.toml"), cargo_toml).unwrap();
    fs::copy(repo_root().join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    fs::create_dir_all(root.join("src/bin")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod counter;\n").unwrap();
    fs::write(root.join("src/counter.rs"), src).unwrap();
    fs::write(root.join("src/bin/mock_oracle.rs"), MOCK_COUNTER_ORACLE_SRC).unwrap();
}

fn write_counter_bridge_toml(root: &Path, gen_tests_path: &str, count_max: u64) {
    let toml = format!(
        "schema_version = 1\n\n\
         [project]\n\
         rust_manifest = \"Cargo.toml\"\n\
         lean_dir = \"spec\"\n\
         generated_tests_path = \"{gen_tests_path}\"\n\n\
         [target]\n\
         id = \"Counter\"\n\
         source = \"src/counter.rs\"\n\
         module = \"counter\"\n\
         transition = \"step\"\n\
         cases_file = \"cases/counter.jsonl\"\n\n\
         [generation.ranges]\n\
         \"State.count\" = [0, {count_max}]\n\n\
         [verification]\n\
         oracle_mode = \"bridge\"\n\
         proptest_cases = 32\n\
         max_rejects = 1000\n\
         seed = 42\n"
    );
    fs::write(root.join("lean-bridge.toml"), toml).unwrap();
}

fn extract_ir_digest(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("ir_digest="))
        .expect("ir_digest line in gen-tests output")
        .trim()
        .to_owned()
}

#[test]
fn cli_gen_tests_reports_the_field_type_for_unsupported_ranges() {
    let tmp = TestTempDir::new("gen-tests-range-types");
    let root = tmp.path();
    let cfg_path = root.join("lean-bridge.toml");
    write_counter_cargo_and_src(root, "counter", "counter", COUNTER_RUST_SRC);
    write_counter_bridge_toml(root, "tests/lean_bridge_generated.rs", 3);
    let cfg_with_range = fs::read_to_string(&cfg_path).unwrap();
    let cfg_without_range = cfg_with_range.replace("\"State.count\" = [0, 3]\n", "");
    let gen_tests = || {
        Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
            .args(["gen-tests", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap()
    };

    assert!(gen_tests().status.success(), "u8 accepts an integer range");
    for rust_type in ["i8", "i16", "i32", "i64", "bool"] {
        fs::write(
            root.join("src/counter.rs"),
            COUNTER_RUST_SRC.replace("count: u8", &format!("count: {rust_type}")),
        )
        .unwrap();
        fs::write(&cfg_path, &cfg_with_range).unwrap();
        let result = gen_tests();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(4), "{rust_type}: {stderr}");
        assert!(stderr.contains("RANGE_NON_INTEGER_FIELD"), "{stderr}");
        assert!(
            stderr.contains(&format!("'State.count' has type `{rust_type}`")),
            "{stderr}"
        );
        assert!(stderr.contains("`u8`, `u16`, `u32`, or `u64`"), "{stderr}");
        assert!(stderr.contains("remove `State.count`"), "{stderr}");

        fs::write(&cfg_path, &cfg_without_range).unwrap();
        let result = gen_tests();
        assert!(
            result.status.success(),
            "{rust_type}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn cli_gen_tests_lifecycle_drift_safety_and_root_non_crawling() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let tmp = TestTempDir::new("p1-5b-cli-lifecycle");
    write_counter_cargo_and_src(
        tmp.path(),
        "counter-gen-test",
        "counter_gen_test",
        COUNTER_RUST_SRC,
    );
    write_counter_bridge_toml(tmp.path(), "tests/lean_bridge_generated.rs", 3);

    // 1. `--check` before generation exits 1 without creating files
    let check_missing = Command::new(bin)
        .args(["gen-tests", "--check", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(check_missing.status.code(), Some(1));
    assert!(!tmp.path().join("tests/lean_bridge_generated.rs").exists());

    // 2. Unrelated user test in `tests/` must be left untouched
    fs::create_dir_all(tmp.path().join("tests")).unwrap();
    let user_test = tmp.path().join("tests/custom_user_test.rs");
    fs::write(&user_test, "// user custom test\n#[test]\nfn ok() {}\n").unwrap();

    // 3. Initial generation exits 0 and writes marker-managed Rust test
    let first = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&first.stderr)
    );
    let gen_path = tmp.path().join("tests/lean_bridge_generated.rs");
    assert!(gen_path.exists());
    let content = fs::read_to_string(&gen_path).unwrap();
    assert!(
        content.starts_with("// @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=")
    );

    // 4. Re-running preserves file mtime (A05)
    let past = SystemTime::now() - Duration::from_secs(60);
    OpenOptions::new()
        .write(true)
        .open(&gen_path)
        .unwrap()
        .set_modified(past)
        .unwrap();
    let mtime_before = fs::metadata(&gen_path).unwrap().modified().unwrap();
    let second = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(0));
    let mtime_after = fs::metadata(&gen_path).unwrap().modified().unwrap();
    assert_eq!(mtime_after, mtime_before);

    // 5. `--check` passes cleanly (user test file ignored because it has no marker)
    let check_ok = Command::new(bin)
        .args(["gen-tests", "--check", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(check_ok.status.code(), Some(0));
    assert!(user_test.exists());

    // 6. Config range drift -> `--check` exits 1, `gen-tests` updates cleanly
    write_counter_bridge_toml(tmp.path(), "tests/lean_bridge_generated.rs", 2);
    let check_range_drift = Command::new(bin)
        .args(["gen-tests", "--check", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(check_range_drift.status.code(), Some(1));
    let repair_range = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(repair_range.status.code(), Some(0));
    assert!(fs::read_to_string(&gen_path).unwrap().contains("0u8..=2u8"));

    // 7. Hand-editing managed file -> `--check` exits 1, `gen-tests` restores
    fs::write(&gen_path, format!("{content}\n// local tweak\n")).unwrap();
    let check_edit = Command::new(bin)
        .args(["gen-tests", "--check", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(check_edit.status.code(), Some(1));
    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--config"])
            .arg(tmp.path().join("lean-bridge.toml"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    // 8. Extra generated file in `tests/` -> reported by `--check` (Exit 1) and `gen-tests` (Exit 0) without silent deletion
    let extra_managed = tmp.path().join("tests/stale_generated.rs");
    fs::write(
        &extra_managed,
        "// @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=0000)\n",
    )
    .unwrap();
    let check_extra = Command::new(bin)
        .args(["gen-tests", "--check", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(check_extra.status.code(), Some(1));
    let warn_extra = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(warn_extra.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&warn_extra.stdout).contains("tests/stale_generated.rs"));
    assert!(extra_managed.exists());
    fs::remove_file(&extra_managed).unwrap();
    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--check", "--config"])
            .arg(tmp.path().join("lean-bridge.toml"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    // 9. Collision with unmanaged file at generated_tests_path -> Exit 4
    fs::write(&gen_path, "// hand-owned file without marker\n").unwrap();
    let collision = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(collision.status.code(), Some(4));

    // 10. Root-level generated_tests_path must NOT crawl `.` or `target/`
    let root_tmp = TestTempDir::new("p1-5b-root-gen-path");
    write_counter_cargo_and_src(
        root_tmp.path(),
        "counter-root-path",
        "counter_root_path",
        COUNTER_RUST_SRC,
    );
    write_counter_bridge_toml(root_tmp.path(), "lean_bridge_generated.rs", 3);
    fs::create_dir_all(root_tmp.path().join("target")).unwrap();
    fs::write(
        root_tmp.path().join("target/unrelated_generated.rs"),
        "// @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=0000)\n",
    )
    .unwrap();
    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--config"])
            .arg(root_tmp.path().join("lean-bridge.toml"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--check", "--config"])
            .arg(root_tmp.path().join("lean-bridge.toml"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    assert!(root_tmp
        .path()
        .join("target/unrelated_generated.rs")
        .exists());
}

#[test]
fn generated_test_compiles_offline_enforces_api_contracts_and_executes_harness_runs() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let target_cache = TestTempDir::new("p1-5b-shared-cargo-target");
    let tmp = TestTempDir::new("p1-5b-offline-cargo");
    write_counter_cargo_and_src(
        tmp.path(),
        "counter-offline-e2e",
        "counter_offline_e2e",
        COUNTER_RUST_SRC,
    );
    write_counter_bridge_toml(tmp.path(), "tests/lean_bridge_generated.rs", 3);
    fs::create_dir_all(tmp.path().join("cases")).unwrap();
    fs::write(
        tmp.path().join("cases/counter.jsonl"),
        "{\"name\":\"fx-inc\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}\n\
         {\"name\":\"fx-dec\",\"state\":{\"count\":\"1\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"ok\":{\"count\":\"0\"}}}\n",
    )
    .unwrap();

    let gen_out = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(
        gen_out.status.code(),
        Some(0),
        "gen-tests stderr={}",
        String::from_utf8_lossy(&gen_out.stderr)
    );
    let ir_digest = extract_ir_digest(&String::from_utf8_lossy(&gen_out.stdout));

    // 1. Plain `cargo test --offline` without LEAN_BRIDGE_ORACLE_BIN fails with explicit guidance
    let plain_test = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!plain_test.status.success());
    let plain_stdout = String::from_utf8_lossy(&plain_test.stdout);
    let plain_stderr = String::from_utf8_lossy(&plain_test.stderr);
    assert!(
        plain_stdout.contains("[lean-bridge exit=6]")
            && plain_stdout.contains("LEAN_BRIDGE_ORACLE_BIN")
            && plain_stdout.contains("lean-bridge verify"),
        "unexpected plain cargo test stdout={plain_stdout}\nstderr={plain_stderr}"
    );

    // Build mock_oracle binary once inside the shared CARGO_TARGET_DIR
    let build_oracle = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["build", "--offline", "--bin", "mock_oracle"])
        .output()
        .unwrap();
    assert!(
        build_oracle.status.success(),
        "mock_oracle build failed: {}",
        String::from_utf8_lossy(&build_oracle.stderr)
    );
    let oracle_bin = target_cache.path().join("debug/mock_oracle");
    let artifact_dir = tmp.path().join("target/lean-bridge");

    // 2. Passing run with mock oracle writes valid Exit 0 completion.json
    let pass_run = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_RUN_ID", "pass-run")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(
        pass_run.status.success(),
        "pass run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&pass_run.stdout),
        String::from_utf8_lossy(&pass_run.stderr)
    );
    let pass_comp = verify_completion_record(
        &completion_json_path(&artifact_dir, "pass-run").unwrap(),
        "Counter",
        "pass-run",
        &ir_digest,
    )
    .unwrap();
    assert_eq!(pass_comp.exit_code, ExitCode::Success.as_i32());
    assert!(pass_comp.passed);
    assert_eq!(pass_comp.fixture_cases_executed, 2);
    assert_eq!(pass_comp.random_valid_cases_executed, 32);

    // 3. Invalid LEAN_BRIDGE_RUN_ID and non-canonical/empty env overrides rejected upfront with exit=4
    let bad_run_id = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_RUN_ID", "../escape")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!bad_run_id.status.success());
    assert!(String::from_utf8_lossy(&bad_run_id.stdout).contains("[lean-bridge exit=4]"));

    let bad_u32_env = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_PROPTEST_CASES", "+1")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!bad_u32_env.status.success());
    assert!(String::from_utf8_lossy(&bad_u32_env.stdout).contains("[lean-bridge exit=4]"));

    let empty_cwd_env = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_ORACLE_CWD", "")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!empty_cwd_env.status.success());
    assert!(String::from_utf8_lossy(&empty_cwd_env.stdout).contains("[lean-bridge exit=4]"));

    // 4. Oracle spawn failure writes Exit 6 completion.json before panicking
    let missing_oracle = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env(
            "LEAN_BRIDGE_ORACLE_BIN",
            tmp.path().join("definitely-missing-oracle"),
        )
        .env("LEAN_BRIDGE_RUN_ID", "missing-oracle")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!missing_oracle.status.success());
    assert!(String::from_utf8_lossy(&missing_oracle.stdout).contains("[lean-bridge exit=6]"));
    let missing_comp = verify_completion_record(
        &completion_json_path(&artifact_dir, "missing-oracle").unwrap(),
        "Counter",
        "missing-oracle",
        &ir_digest,
    )
    .unwrap();
    assert_eq!(missing_comp.exit_code, ExitCode::RuntimeOrIpcError.as_i32());
    assert!(!missing_comp.passed);

    // 5. `LEAN_BRIDGE_PROPTEST_CASES=0` propagates Exit 7 cleanly
    let zero_cases = Command::new("cargo")
        .current_dir(tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_RUN_ID", "zero-cases")
        .env("LEAN_BRIDGE_PROPTEST_CASES", "0")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!zero_cases.status.success());
    assert!(String::from_utf8_lossy(&zero_cases.stdout).contains("[lean-bridge exit=7]"));
    let zero_comp = verify_completion_record(
        &completion_json_path(&artifact_dir, "zero-cases").unwrap(),
        "Counter",
        "zero-cases",
        &ir_digest,
    )
    .unwrap();
    assert_eq!(zero_comp.exit_code, ExitCode::InsufficientCases.as_i32());
    assert!(!zero_comp.passed);

    // 6. Buggy Rust transition (`count == 3` wraps to `0`) fails with Exit 3 and shrunk case.json
    let bug_tmp = TestTempDir::new("p1-5b-buggy-cargo");
    write_counter_cargo_and_src(
        bug_tmp.path(),
        "counter-buggy-e2e",
        "counter_offline_e2e",
        BUGGY_COUNTER_RUST_SRC,
    );
    write_counter_bridge_toml(bug_tmp.path(), "tests/lean_bridge_generated.rs", 3);
    fs::create_dir_all(bug_tmp.path().join("cases")).unwrap();
    fs::write(
        bug_tmp.path().join("cases/counter.jsonl"),
        "{\"name\":\"fx-inc\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}\n\
         {\"name\":\"fx-dec\",\"state\":{\"count\":\"1\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"ok\":{\"count\":\"0\"}}}\n",
    )
    .unwrap();
    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--config"])
            .arg(bug_tmp.path().join("lean-bridge.toml"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    let bug_artifact_dir = bug_tmp.path().join("target/lean-bridge");
    let bug_run = Command::new("cargo")
        .current_dir(bug_tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_RUN_ID", "bug-run")
        .args(["test", "--offline", "--test", "lean_bridge_generated"])
        .output()
        .unwrap();
    assert!(!bug_run.status.success());
    assert!(String::from_utf8_lossy(&bug_run.stdout).contains("[lean-bridge exit=3]"));
    let bug_comp = verify_completion_record(
        &completion_json_path(&bug_artifact_dir, "bug-run").unwrap(),
        "Counter",
        "bug-run",
        &ir_digest,
    )
    .unwrap();
    assert_eq!(bug_comp.exit_code, ExitCode::ConformanceFailure.as_i32());
    assert!(!bug_comp.passed);
    assert_eq!(
        bug_comp.failure_code,
        Some(HarnessFailureCode::ResultTagMismatch)
    );
    assert!(bug_artifact_dir.join("run-bug-run/case.json").exists());

    // 7. Compile-time API contract checks fail compilation when privacy, `Clone`, or signature is broken
    // Use separate TempDirs sharing CARGO_TARGET_DIR so 1s mtime coarse filesystems cannot skip rebuilds.
    let gen_rs_valid =
        fs::read_to_string(tmp.path().join("tests/lean_bridge_generated.rs")).unwrap();
    for (label, mutated_src) in [
        (
            "priv-state",
            COUNTER_RUST_SRC.replacen("pub struct State", "struct State", 1),
        ),
        (
            "no-clone",
            COUNTER_RUST_SRC.replacen("#[derive(Clone, Debug)]", "#[derive(Debug)]", 1),
        ),
        (
            "bad-sig",
            COUNTER_RUST_SRC.replacen("pub fn step(s: State,", "pub fn step(s: &State,", 1),
        ),
    ] {
        let mut_tmp = TestTempDir::new(&format!("p1-5b-{label}"));
        write_counter_cargo_and_src(
            mut_tmp.path(),
            &format!("counter-{label}"),
            "counter_offline_e2e",
            &mutated_src,
        );
        fs::create_dir_all(mut_tmp.path().join("tests")).unwrap();
        fs::write(
            mut_tmp.path().join("tests/lean_bridge_generated.rs"),
            &gen_rs_valid,
        )
        .unwrap();
        let compile_fail = Command::new("cargo")
            .current_dir(mut_tmp.path())
            .env("CARGO_TARGET_DIR", target_cache.path())
            .args([
                "test",
                "--offline",
                "--no-run",
                "--test",
                "lean_bridge_generated",
            ])
            .output()
            .unwrap();
        assert!(
            !compile_fail.status.success(),
            "expected compile-time contract failure for {label}"
        );
    }

    // 8. Adversarial >10 fields, field-name shadowing, payload enums, and nested modules compile cleanly
    let adv_tmp = TestTempDir::new("p1-5b-adv-cargo");
    write_counter_cargo_and_src(
        adv_tmp.path(),
        "counter-adv-e2e",
        "counter_adv_e2e",
        COUNTER_RUST_SRC,
    );
    fs::create_dir_all(adv_tmp.path().join("src/nested")).unwrap();
    fs::write(
        adv_tmp.path().join("src/lib.rs"),
        "pub mod nested { pub mod core; }\n",
    )
    .unwrap();
    fs::write(
        adv_tmp.path().join("src/nested/core.rs"),
        ADVERSARIAL_RUST_SRC,
    )
    .unwrap();
    fs::write(
        adv_tmp.path().join("lean-bridge.toml"),
        "schema_version = 1\n\n\
         [project]\n\
         rust_manifest = \"Cargo.toml\"\n\
         lean_dir = \"spec\"\n\
         generated_tests_path = \"tests/lean_bridge_generated.rs\"\n\n\
         [target]\n\
         id = \"Adversarial\"\n\
         source = \"src/nested/core.rs\"\n\
         module = \"nested::core\"\n\
         transition = \"advance\"\n\
         cases_file = \"cases/adv.jsonl\"\n",
    )
    .unwrap();
    let gen_adv = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(adv_tmp.path().join("lean-bridge.toml"))
        .output()
        .unwrap();
    assert_eq!(
        gen_adv.status.code(),
        Some(0),
        "adv gen-tests stderr={}",
        String::from_utf8_lossy(&gen_adv.stderr)
    );
    let adv_compile = Command::new("cargo")
        .current_dir(adv_tmp.path())
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args([
            "test",
            "--offline",
            "--no-run",
            "--test",
            "lean_bridge_generated",
        ])
        .output()
        .unwrap();
    assert!(
        adv_compile.status.success(),
        "adversarial generated test failed to compile:\nstderr={}",
        String::from_utf8_lossy(&adv_compile.stderr)
    );
}
