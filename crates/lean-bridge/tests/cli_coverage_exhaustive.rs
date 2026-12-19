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

fn run_cli(args: &[&str], cargo_target_dir: &Path) -> Output {
    Command::new(lean_bridge_bin())
        .env("CARGO_TARGET_DIR", cargo_target_dir)
        .env("LEAN_BRIDGE_RECORD_UNCOVERED", "1")
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("lean-bridge {args:?}: {e}"))
}

fn uncovered(root: &Path, target_dir: &Path, verify: &serde_json::Value) -> serde_json::Value {
    let run_id = verify["run_id"].as_str().unwrap();
    let run = root.join(format!("target/lean-bridge/run-{run_id}/verify.json"));
    let out = run_cli(
        &[
            "coverage",
            "--uncovered",
            "--run",
            run.to_str().unwrap(),
            "--target",
            "Counter",
        ],
        target_dir,
    );
    assert!(out.status.success(), "{out:?}");
    parse_strict(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
}

fn run_gen_tests(cfg_path: &Path, cargo_target_dir: &Path) {
    let cfg = cfg_path.to_str().unwrap();
    let out = run_cli(&["gen-tests", "--config", cfg], cargo_target_dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "gen-tests failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_verify_json(cfg_path: &Path, cargo_target_dir: &Path) -> (i32, serde_json::Value, Output) {
    let cfg = cfg_path.to_str().unwrap();
    let out = run_cli(
        &["verify", "--format", "json", "--config", cfg],
        cargo_target_dir,
    );
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(out.stdout.clone()).expect("UTF-8 verify json stdout");
    let json: serde_json::Value = parse_strict(&stdout).unwrap_or_else(|e| {
        panic!(
            "invalid verify json ({e}):\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(json["exit_code"].as_i64(), Some(i64::from(code)));
    (code, json, out)
}

fn run_replay_json(
    case_path: &Path,
    cfg_path: &Path,
    cargo_target_dir: &Path,
) -> (i32, serde_json::Value, Output) {
    let case_s = case_path.to_str().unwrap();
    let cfg = cfg_path.to_str().unwrap();
    let out = run_cli(
        &["replay", case_s, "--format", "json", "--config", cfg],
        cargo_target_dir,
    );
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(out.stdout.clone()).expect("UTF-8 replay json stdout");
    let json: serde_json::Value = parse_strict(&stdout).unwrap_or_else(|e| {
        panic!(
            "invalid replay json ({e}):\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(json["exit_code"].as_i64(), Some(i64::from(code)));
    (code, json, out)
}

fn write_counter_config(cfg_path: &Path, range_min: u8, range_max: u8, verif_extra: &str) {
    let content = format!(
        "schema_version = 1\n\n\
         [project]\n\
         rust_manifest = \"Cargo.toml\"\n\
         lean_dir = \"spec\"\n\
         generated_tests_path = \"tests/lean_bridge_generated.rs\"\n\n\
         [target]\n\
         id = \"Counter\"\n\
         source = \"src/counter.rs\"\n\
         module = \"counter\"\n\
         transition = \"step\"\n\
         cases_file = \"lean-bridge/cases.jsonl\"\n\n\
         [generation.ranges]\n\
         \"State.count\" = [{range_min}, {range_max}]\n\n\
         [verification]\n\
         oracle_mode = \"bridge\"\n\
         proptest_cases = 1000\n\
         max_rejects = 10000\n\
         seed = 42\n\
         oracle_timeout_ms = 5000\n\
         test_timeout_ms = 120000\n\
         {verif_extra}"
    );
    fs::write(cfg_path, content).unwrap();
}

#[test]
fn coverage_telemetry_and_exhaustive_auto_modes_e2e() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TestTempDir::new("cli-coverage-exhaustive");
    let project_dir = tmp.path().join("counter");
    let target_dir = tmp.path().join("target");
    copy_counter_reference(&project_dir);

    let cfg_path = project_dir.join("lean-bridge.toml");
    let orig_toml = fs::read_to_string(&cfg_path).unwrap();
    let orig_counter_rs = fs::read_to_string(project_dir.join("src/counter.rs")).unwrap();
    let orig_cases = fs::read_to_string(project_dir.join("lean-bridge/cases.jsonl")).unwrap();

    // 1. Default `mode = "random"`: full coverage telemetry + unique_inputs + disclaimer in JSON & Human
    run_gen_tests(&cfg_path, &target_dir);
    let (code1, json1, out1) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(
        code1,
        ExitCode::Success.as_i32(),
        "stderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let observations = uncovered(&project_dir, &target_dir, &json1);
    assert_eq!(observations["scan_status"], "complete");
    assert_eq!(observations["missing_pairs"], 0);
    assert_eq!(observations["invariant_excluded_pairs"], 0);
    assert_eq!(observations["scanned_pairs"], 8);
    let first_run = json1["run_id"].as_str().unwrap();
    let first_path = project_dir.join(format!("target/lean-bridge/run-{first_run}/verify.json"));
    let selection = run_cli(
        &[
            "coverage",
            "--uncovered",
            "--run",
            first_path.to_str().unwrap(),
            "--target",
            "Backup",
        ],
        &target_dir,
    );
    assert_eq!(selection.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&selection.stderr).contains("record is for target 'Counter'"));
    fs::remove_file(first_path.with_file_name("uncovered.json")).unwrap();
    let legacy = run_cli(
        &[
            "coverage",
            "--uncovered",
            "--run",
            first_path.to_str().unwrap(),
        ],
        &target_dir,
    );
    assert_eq!(legacy.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("coverage observations unavailable"));

    let conf1 = &json1["conformance"];
    assert_eq!(conf1["random_valid_cases_executed"], 1000);
    assert_eq!(conf1["exhaustive_valid_cases_executed"], 0);
    let cov1 = &conf1["coverage"];
    assert_eq!(cov1["unique_inputs"], 8);
    assert_eq!(cov1["unique_states"], 4);
    assert_eq!(cov1["states"]["covered"], 4);
    assert_eq!(cov1["states"]["total"], "4");
    assert_eq!(cov1["states"]["pct_display"], "100.00%");
    assert_eq!(cov1["events"]["covered"], 2);
    assert_eq!(cov1["events"]["total"], "2");
    assert_eq!(cov1["events"]["pct_display"], "100.00%");
    assert_eq!(cov1["transitions"]["covered"], 8);
    assert_eq!(cov1["transitions"]["total"], "8");
    assert_eq!(cov1["transitions"]["pct_display"], "100.00%");
    assert_eq!(cov1["errors"]["covered"], 2);
    assert_eq!(cov1["errors"]["total"], "2");
    assert_eq!(cov1["errors"]["pct_display"], "100.00%");
    assert_eq!(cov1["boundaries"]["covered"], 4);
    assert_eq!(cov1["boundaries"]["total"], "4");
    assert_eq!(cov1["boundaries"]["pct_display"], "100.00%");
    assert_eq!(
        cov1["domain_scope"]["exhaustive_within_configured_domain"],
        false
    );
    assert!(!cov1["domain_scope"]["scope_disclaimer"]
        .as_str()
        .unwrap()
        .is_empty());

    let human_out = run_cli(
        &[
            "verify",
            "--format",
            "human",
            "--config",
            cfg_path.to_str().unwrap(),
        ],
        &target_dir,
    );
    assert_eq!(human_out.status.code(), Some(0));
    let human_stdout = String::from_utf8(human_out.stdout).unwrap();
    assert!(human_stdout.contains("Coverage: mode=random"));
    assert!(human_stdout.contains("transitions=8/8 (100.00%)"));
    assert!(human_stdout.contains("Scope:"));

    // 2. `mode = "auto"` with `exhaustive_threshold = 100000`: upgrades to exhaustive (8 cases)
    write_counter_config(
        &cfg_path,
        0,
        3,
        "mode = \"auto\"\nexhaustive_threshold = 100000\n",
    );
    run_gen_tests(&cfg_path, &target_dir);
    let (code2, json2, out2) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(
        code2,
        ExitCode::Success.as_i32(),
        "stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let conf2 = &json2["conformance"];
    assert_eq!(conf2["exhaustive_valid_cases_executed"], 8);
    assert_eq!(conf2["random_valid_cases_executed"], 0);
    let ds2 = &conf2["coverage"]["domain_scope"];
    assert_eq!(ds2["requested_mode"], "auto");
    assert_eq!(ds2["effective_mode"], "exhaustive");
    assert_eq!(ds2["exhaustive_within_configured_domain"], true);
    assert!(!ds2["scope_disclaimer"].as_str().unwrap().is_empty());

    // 3. `mode = "auto"` with `exhaustive_threshold = 5`: falls back to random cleanly
    write_counter_config(
        &cfg_path,
        0,
        3,
        "mode = \"auto\"\nexhaustive_threshold = 5\n",
    );
    run_gen_tests(&cfg_path, &target_dir);
    let (code3, json3, out3) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(
        code3,
        ExitCode::Success.as_i32(),
        "stderr={}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let conf3 = &json3["conformance"];
    assert_eq!(conf3["random_valid_cases_executed"], 1000);
    assert_eq!(conf3["exhaustive_valid_cases_executed"], 0);
    let ds3 = &conf3["coverage"]["domain_scope"];
    assert_eq!(ds3["effective_mode"], "random");
    assert!(!ds3["fallback_reason"].as_str().unwrap().is_empty());
    assert_eq!(ds3["exhaustive_within_configured_domain"], false);

    // 4. `mode = "exhaustive"` with `exhaustive_threshold = 5`: Exit 4 EXHAUSTIVE_THRESHOLD_EXCEEDED
    write_counter_config(
        &cfg_path,
        0,
        3,
        "mode = \"exhaustive\"\nexhaustive_threshold = 5\n",
    );
    let (code4, json4, _out4) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(code4, ExitCode::ConfigOrSyntaxError.as_i32());
    assert!(json4["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == "EXHAUSTIVE_THRESHOLD_EXCEEDED"));

    // 5a. `mode = "exhaustive"` with [0, 5] (4 valid states, 2 invalid states -> 8 valid, 4 rejected)
    write_counter_config(
        &cfg_path,
        0,
        5,
        "mode = \"exhaustive\"\nexhaustive_threshold = 100000\n",
    );
    run_gen_tests(&cfg_path, &target_dir);
    let (code5a, json5a, out5a) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(
        code5a,
        ExitCode::Success.as_i32(),
        "stderr={}",
        String::from_utf8_lossy(&out5a.stderr)
    );
    let observations = uncovered(&project_dir, &target_dir, &json5a);
    assert_eq!(observations["scan_status"], "complete");
    assert_eq!(observations["missing_pairs"], 0);
    assert_eq!(observations["invariant_excluded_pairs"], 4);
    assert_eq!(observations["scanned_pairs"], 12);
    let conf5a = &json5a["conformance"];
    assert_eq!(conf5a["exhaustive_valid_cases_executed"], 8);
    assert_eq!(conf5a["exhaustive_rejected_cases"], 4);
    assert_eq!(
        conf5a["coverage"]["domain_scope"]["valid_state_space_in_domain"],
        "4"
    );
    assert_eq!(
        conf5a["coverage"]["domain_scope"]["configured_state_space"],
        "6"
    );

    // 5b. `mode = "exhaustive"` with [4, 5] (all invalid states -> 0 valid cases -> Exit 7)
    write_counter_config(
        &cfg_path,
        4,
        5,
        "mode = \"exhaustive\"\nexhaustive_threshold = 100000\n",
    );
    run_gen_tests(&cfg_path, &target_dir);
    let (code5b, json5b, _out5b) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(
        code5b,
        ExitCode::InsufficientCases.as_i32(),
        "json={json5b}"
    );

    // 6. `mode = "exhaustive"` with injected Rust bug -> Exit 3 (case.json stage == "exhaustive") -> replay
    fs::write(&cfg_path, &orig_toml).unwrap();
    write_counter_config(
        &cfg_path,
        0,
        3,
        "mode = \"exhaustive\"\nexhaustive_threshold = 100000\n",
    );
    // Keep only two fixtures (`0_inc` and `0_dec`) so all Event variants remain covered while
    // the injected `count >= 3` bug triggers in Exhaustive stage rather than Fixtures.
    let minimal_fixtures = orig_cases.lines().take(2).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(
        project_dir.join("lean-bridge/cases.jsonl"),
        minimal_fixtures,
    )
    .unwrap();
    write_counter_config(&cfg_path, 0, 5, "mode = \"random\"\n");
    let sparse_cfg = fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("proptest_cases = 1000", "proptest_cases = 1");
    fs::write(&cfg_path, sparse_cfg).unwrap();
    run_gen_tests(&cfg_path, &target_dir);
    let (sparse_code, sparse, _) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(sparse_code, 0);
    let sparse_observations = uncovered(&project_dir, &target_dir, &sparse);
    let covered = sparse["conformance"]["coverage"]["transitions"]["covered"]
        .as_u64()
        .unwrap();
    assert_eq!(sparse_observations["missing_pairs"], 8 - covered);
    assert_eq!(sparse_observations["invariant_excluded_pairs"], 4);
    assert!(!sparse_observations["missing_examples"]
        .as_array()
        .unwrap()
        .is_empty());

    write_counter_config(&cfg_path, 0, 3, "mode = \"exhaustive\"\n");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    run_gen_tests(&cfg_path, &target_dir);

    let buggy_rs = orig_counter_rs.replacen(
        "else {\n                Err(Error::Full)\n            }",
        "else {\n                Ok(State { count: 0 })\n            }",
        1,
    );
    assert_ne!(buggy_rs, orig_counter_rs);
    fs::write(project_dir.join("src/counter.rs"), buggy_rs).unwrap();

    let (code6, json6, _out6) = run_verify_json(&cfg_path, &target_dir);
    assert_eq!(code6, ExitCode::ConformanceFailure.as_i32(), "json={json6}");

    let run_id6 = json6["run_id"].as_str().unwrap();
    let run_dir6 = project_dir
        .join("target/lean-bridge")
        .join(format!("run-{run_id6}"));
    let case_json: serde_json::Value =
        parse_strict(&fs::read_to_string(run_dir6.join("case.json")).unwrap()).unwrap();
    assert_eq!(case_json["stage"], "exhaustive");

    let comp_json: serde_json::Value =
        parse_strict(&fs::read_to_string(run_dir6.join("completion.json")).unwrap()).unwrap();
    assert_eq!(
        comp_json["coverage"]["domain_scope"]["exhaustive_within_configured_domain"],
        false
    );

    // Replay reproduces failure (Exit 3), then succeeds (Exit 0) after fix
    let case_path = run_dir6.join("case.json");
    let (rcode_fail, rjson_fail, _rout_fail) = run_replay_json(&case_path, &cfg_path, &target_dir);
    assert_eq!(
        rcode_fail,
        ExitCode::ConformanceFailure.as_i32(),
        "rjson={rjson_fail}"
    );
    assert_eq!(rjson_fail["resolved"], false);

    fs::write(project_dir.join("src/counter.rs"), orig_counter_rs).unwrap();
    let (rcode_ok, rjson_ok, _rout_ok) = run_replay_json(&case_path, &cfg_path, &target_dir);
    assert_eq!(rcode_ok, ExitCode::Success.as_i32(), "rjson={rjson_ok}");
    assert_eq!(rjson_ok["resolved"], true);
}

#[test]
fn multi_field_payload_events_verify_shrink_and_replay() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TestTempDir::new("multi-field-payload-events");
    let root = temp.path().join("project");
    let target = temp.path().join("build");
    copy_counter_reference(&root);
    let config = root.join("lean-bridge.toml");
    write_counter_config(&config, 0, 3, "mode = \"exhaustive\"\n");

    let rust = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State { pub count: u8 }

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Idle,
    Tune(u8, bool),
    Check { retry: bool },
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Limit { level: u8, retry: bool },
    Report(bool, u8),
}

/// @lean_bridge transition
pub fn step(s: State, event: Event) -> Result<State, Error> {
    match event {
        Event::Idle => Ok(s),
        Event::Tune(level, retry) => Err(Error::Limit { level, retry }),
        Event::Check { retry } => Err(Error::Report(retry, s.count)),
    }
}
"#;
    let source = root.join("src/counter.rs");
    fs::write(&source, rust).unwrap();
    let sync = run_cli(&["sync", "--config", config.to_str().unwrap()], &target);
    assert!(
        sync.status.success(),
        "{}",
        String::from_utf8_lossy(&sync.stderr)
    );
    run_gen_tests(&config, &target);
    fs::write(
        root.join("spec/Models/Counter.lean"),
        r#"import Generated.Counter
namespace Spec
def initial : State := ⟨0⟩
def inv (_ : State) : Bool := true
def step : Step
  | s, .Idle => .ok s
  | _, .Tune level retry => .error (.Limit level retry)
  | s, .Check retry => .error (.Report retry s.count)
def post (_ : State) (_ : Event) (_ : Except Error State) : Bool := true
end Spec
"#,
    )
    .unwrap();
    fs::write(
        root.join("spec/Proofs/Counter.lean"),
        r#"import Generated.Goals
namespace Spec
theorem init_ok : InitGoal := rfl
theorem step_ok : StepGoal := by
  intro s e hs
  cases e <;> exact ⟨rfl, rfl⟩
end Spec
"#,
    )
    .unwrap();
    fs::write(
        root.join("lean-bridge/cases.jsonl"),
        r#"{"name":"idle","state":{"count":"0"},"event":{"tag":"Idle"},"expected":{"ok":{"count":"0"}}}
{"name":"tune","state":{"count":"0"},"event":{"tag":"Tune","value":{"_0":"1","_1":true}},"expected":{"err":{"tag":"Limit","value":{"level":"1","retry":true}}}}
{"name":"check","state":{"count":"3"},"event":{"tag":"Check","value":{"retry":false}},"expected":{"err":{"tag":"Report","value":{"_0":false,"_1":"3"}}}}
"#,
    )
    .unwrap();

    let lake = Command::new("lake")
        .args(["build", "audit", "oracle"])
        .current_dir(root.join("spec"))
        .output()
        .unwrap();
    assert!(
        lake.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&lake.stdout),
        String::from_utf8_lossy(&lake.stderr)
    );
    let (code, report, out) = run_verify_json(&config, &target);
    assert_eq!(
        code,
        0,
        "{report}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        report["conformance"]["coverage"]["domain_scope"]["configured_input_space"],
        "2060"
    );
    assert_eq!(
        report["conformance"]["coverage"]["domain_scope"]["exhaustive_within_configured_domain"],
        true
    );

    let observed = uncovered(&root, &target, &report);
    assert_eq!(
        observed["unobserved_event_boundaries"],
        serde_json::json!([])
    );

    write_counter_config(&config, 0, 8, "mode = \"random\"\n");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    run_gen_tests(&config, &target);
    let (code, partial, out) = run_verify_json(&config, &target);
    assert_eq!(code, 0, "{partial}: {out:?}");
    let cap = uncovered(&root, &target, &partial);
    assert_eq!(cap["scan_status"], "scan_limit");
    assert_eq!(cap["configured_pairs"], "4635");
    assert_eq!(cap["scanned_pairs"], 3605);
    assert!(cap["missing_pairs"].is_null());
    assert!(cap["invariant_excluded_pairs"].is_null());
    assert_eq!(cap["examples_truncated"], true);
    assert_eq!(cap["missing_examples"].as_array().unwrap().len(), 100);

    write_counter_config(&config, 0, 3, "mode = \"random\"\n");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    run_gen_tests(&config, &target);
    let buggy = rust.replace(
        "Event::Tune(level, retry) => Err(Error::Limit { level, retry }),",
        "Event::Tune(level, _) if level >= 2 => Ok(s),\n        Event::Tune(level, retry) => Err(Error::Limit { level, retry }),",
    );
    fs::write(&source, buggy).unwrap();
    let (code, report, out) = run_verify_json(&config, &target);
    assert_eq!(
        code,
        3,
        "{report}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let case_path = root.join(report["replay_file"].as_str().unwrap());
    let case: serde_json::Value = parse_strict(&fs::read_to_string(&case_path).unwrap()).unwrap();
    assert_eq!(case["stage"], "proptest");
    assert_eq!(case["shrunk_input"]["event"]["tag"], "Tune");
    assert_eq!(case["shrunk_input"]["event"]["value"]["_0"], "2");
    assert!(case["shrink_steps"].as_u64().unwrap() > 0);
    let (code, replay, _) = run_replay_json(&case_path, &config, &target);
    assert_eq!(code, 3, "{replay}");

    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(&source, rust).unwrap();
    let (code, replay, _) = run_replay_json(&case_path, &config, &target);
    assert_eq!(code, 0, "{replay}");
    assert_eq!(replay["resolved"], true);
}

#[test]
fn configured_payload_range_excludes_out_of_domain_fixture_from_coverage() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|err| err.into_inner());
    let temp = TestTempDir::new("payload-event-coverage");
    let root = temp.path().join("project");
    let target = temp.path().join("build");
    copy_counter_reference(&root);
    let config = root.join("lean-bridge.toml");
    write_counter_config(&config, 0, 0, "mode = \"random\"\n");
    let random = fs::read_to_string(&config)
        .unwrap()
        .replace("[verification]", "\"Amount.n\" = [0, 1]\n\n[verification]")
        .replace("proptest_cases = 1000", "proptest_cases = 1");
    fs::write(&config, &random).unwrap();
    fs::write(
        root.join("src/counter.rs"),
        r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State { pub count: u8 }
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Amount { pub n: u8 }
/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event { Set(Amount) }
/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error { Invalid }
/// @lean_bridge transition
pub fn step(s: State, _e: Event) -> Result<State, Error> { Ok(s) }
"#,
    )
    .unwrap();
    let sync = run_cli(&["sync", "--config", config.to_str().unwrap()], &target);
    assert!(sync.status.success(), "{sync:?}");
    run_gen_tests(&config, &target);
    fs::write(
        root.join("spec/Models/Counter.lean"),
        r#"import Generated.Counter
namespace Spec
def initial : State := ⟨0⟩
def inv (_ : State) : Bool := true
def step : Step := fun s _ => .ok s
def post (_ : State) (_ : Event) (_ : Except Error State) : Bool := true
end Spec
"#,
    )
    .unwrap();
    fs::write(
        root.join("spec/Proofs/Counter.lean"),
        r#"import Generated.Goals
namespace Spec
theorem init_ok : InitGoal := rfl
theorem step_ok : StepGoal := by
  intro s e hs
  exact ⟨rfl, rfl⟩
end Spec
"#,
    )
    .unwrap();
    fs::write(
        root.join("lean-bridge/cases.jsonl"),
        "{\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Set\",\"value\":{\"n\":\"2\"}},\"expected\":{\"ok\":{\"count\":\"0\"}}}\n",
    )
    .unwrap();

    let (code, report, output) = run_verify_json(&config, &target);
    assert_eq!(
        code,
        0,
        "{report}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conformance = &report["conformance"];
    assert_eq!(conformance["fixture_cases_executed"], 1);
    assert_eq!(conformance["random_valid_cases_executed"], 1);
    assert_eq!(conformance["coverage"]["unique_inputs"], 2);
    assert_eq!(conformance["coverage"]["transitions"]["covered"], 1);
    assert_eq!(conformance["coverage"]["transitions"]["total"], "2");

    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(
        &config,
        random.replace("mode = \"random\"", "mode = \"exhaustive\""),
    )
    .unwrap();
    run_gen_tests(&config, &target);
    let (code, report, output) = run_verify_json(&config, &target);
    assert_eq!(
        code,
        0,
        "{report}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conformance = &report["conformance"];
    assert_eq!(conformance["fixture_cases_executed"], 1);
    assert_eq!(conformance["exhaustive_valid_cases_executed"], 2);
    assert_eq!(conformance["coverage"]["unique_inputs"], 3);
    assert_eq!(conformance["coverage"]["transitions"]["covered"], 2);
    assert_eq!(conformance["coverage"]["transitions"]["total"], "2");
}
