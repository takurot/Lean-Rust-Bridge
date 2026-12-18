use lean_bridge_runtime::record::{
    load_counterexample_record, verify_completion_record, HarnessFailureCode,
};
use lean_bridge_runtime::strict_json::parse_strict;
use lean_bridge_runtime::test_support::TestTempDir;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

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

const PROVEN_MODELS_COUNTER_LEAN: &str = r#"import Generated.Counter

namespace Spec

def initial : State :=
  { count := 0 }

def inv (s : State) : Bool :=
  s.count <= 3

def step : Step
  | s, .Inc =>
    if s.count < 3 then
      .ok { count := s.count + 1 }
    else
      .error .Full
  | s, .Dec =>
    if s.count > 0 then
      .ok { count := s.count - 1 }
    else
      .error .Empty

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  let c : Nat := s.count.toNat
  if c > 3 then
    false
  else
    match e with
    | .Inc =>
      if c < 3 then
        match r with
        | .ok t => t.count.toNat == c + 1
        | .error _ => false
      else
        match r with
        | .error .Full => true
        | _ => false
    | .Dec =>
      if c > 0 then
        match r with
        | .ok t => t.count.toNat == c - 1
        | .error _ => false
      else
        match r with
        | .error .Empty => true
        | _ => false

end Spec
"#;

const PROVEN_PROOFS_COUNTER_LEAN: &str = r#"import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨c⟩
  cases e
  all_goals
    have hc : c.toNat ≤ 3 := by
      simpa [inv, UInt8.le_iff_toNat_le] using hs
    have hcases : c.toNat = 0 ∨ c.toNat = 1 ∨ c.toNat = 2 ∨ c.toNat = 3 := by
      omega
    rcases hcases with h | h | h | h
    all_goals
      have hcu : c = UInt8.ofNat (c.toNat) := by
        simp [UInt8.ofNat_toNat]
      rw [hcu, h]
      decide

end Spec
"#;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn write_config(root: &Path, range_min: u64, range_max: u64) {
    let toml = format!(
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
         cases_file = \"cases/counter.jsonl\"\n\n\
         [generation.ranges]\n\
         \"State.count\" = [{range_min}, {range_max}]\n\n\
         [verification]\n\
         oracle_mode = \"bridge\"\n\
         proptest_cases = 24\n\
         max_rejects = 200\n\
         seed = 42\n"
    );
    fs::write(root.join("lean-bridge.toml"), toml).unwrap();
}

#[test]
fn cli_verify_end_to_end_covers_exit_codes_0_to_7_and_json_contract() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let target_cache = TestTempDir::new("p1-6a-shared-cargo-target");
    let tmp = TestTempDir::new("p1-6a-verify-e2e");
    let root = tmp.path();

    let runtime_path = repo_root().join("crates/lean-bridge-runtime");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\n\
             name = \"counter-verify-e2e\"\n\
             version = \"0.1.0\"\n\
             edition = \"2021\"\n\n\
             [workspace]\n\n\
             [lib]\n\
             name = \"counter_verify_e2e\"\n\
             path = \"src/lib.rs\"\n\n\
             [dependencies]\n\
             proptest = \"1\"\n\n\
             [dev-dependencies]\n\
             lean-bridge-runtime = {{ path = {:?} }}\n\
             serde = {{ version = \"1.0\", features = [\"derive\"] }}\n",
            runtime_path.display().to_string()
        ),
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod counter;\n").unwrap();
    fs::write(root.join("src/counter.rs"), COUNTER_RUST_SRC).unwrap();
    // Generate an up-to-date Cargo.lock offline so `verify`'s `--locked` build succeeds cleanly.
    let gen_lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        gen_lock.status.success(),
        "cargo generate-lockfile --offline failed: {}",
        String::from_utf8_lossy(&gen_lock.stderr)
    );

    // `init` + overwrite `lean-bridge.toml` + `cases/counter.jsonl`
    assert_eq!(
        Command::new(bin)
            .args(["init", "--lean-version", "4.34.1", "--dir"])
            .arg(root)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    write_config(root, 0, 3);
    fs::create_dir_all(root.join("cases")).unwrap();
    fs::write(
        root.join("cases/counter.jsonl"),
        "{\"name\":\"inc\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}\n\
         {\"name\":\"dec\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"err\":{\"tag\":\"Empty\"}}}\n",
    )
    .unwrap();

    let cfg_path = root.join("lean-bridge.toml");

    // 1. Exit 4: invalid --seed emits a single valid JSON object on stdout and marks later stages skipped
    let bad_seed = Command::new(bin)
        .args([
            "verify",
            "--format",
            "json",
            "--seed",
            "not-a-u64",
            "--config",
        ])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(bad_seed.status.code(), Some(4));
    let j4: serde_json::Value = parse_strict(&String::from_utf8_lossy(&bad_seed.stdout)).unwrap();
    assert_eq!(j4["exit_code"], 4);
    assert_eq!(j4["stages"]["config"], "failed");
    assert_eq!(j4["stages"]["drift"], "skipped");
    assert_eq!(j4["stages"]["conformance"], "skipped");

    // Generate Lean + Rust managed files, then test Exit 1 drift before full verification
    assert_eq!(
        Command::new(bin)
            .args(["sync", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    // 2. Exit 1: missing `tests/lean_bridge_generated.rs` stops at drift stage without touching files
    let drift_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(drift_out.status.code(), Some(1));
    let j1: serde_json::Value = parse_strict(&String::from_utf8_lossy(&drift_out.stdout)).unwrap();
    assert_eq!(j1["exit_code"], 1);
    assert_eq!(j1["stages"]["config"], "passed");
    assert_eq!(j1["stages"]["drift"], "failed");
    assert_eq!(j1["stages"]["audit"], "skipped");

    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    // Install real proven Lean Counter model & proof
    fs::write(
        root.join("spec/Models/Counter.lean"),
        PROVEN_MODELS_COUNTER_LEAN,
    )
    .unwrap();
    fs::write(
        root.join("spec/Proofs/Counter.lean"),
        PROVEN_PROOFS_COUNTER_LEAN,
    )
    .unwrap();

    // Snapshot hashes of handwritten and generated files before verify
    let tracked_paths = [
        root.join("src/counter.rs"),
        root.join("spec/Models/Counter.lean"),
        root.join("spec/Proofs/Counter.lean"),
        root.join("spec/Generated/Counter.lean"),
        root.join("spec/Generated/Goals.lean"),
        root.join("spec/Generated/Audit.lean"),
        root.join("spec/Generated/Oracle.lean"),
        root.join("tests/lean_bridge_generated.rs"),
    ];
    let before_hashes: BTreeMap<PathBuf, String> = tracked_paths
        .iter()
        .map(|p| (p.clone(), sha256_file(p)))
        .collect();

    // 3. Exit 0: Full 5-stage verify with --format json and --seed 99
    let pass_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--seed", "99", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        pass_out.status.code(),
        Some(0),
        "verify exit 0 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&pass_out.stdout),
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let j0: serde_json::Value = parse_strict(&String::from_utf8_lossy(&pass_out.stdout)).unwrap();
    assert_eq!(j0["schema_version"], 1);
    assert_eq!(j0["target"], "Counter");
    assert_eq!(j0["exit_code"], 0);
    assert_eq!(j0["passed"], true);
    assert_eq!(j0["seed"], "99");
    for stage in ["config", "drift", "audit", "rust_build", "conformance"] {
        assert_eq!(j0["stages"][stage], "passed", "stage={stage}");
    }
    assert_eq!(
        j0["audit"]["proofs"],
        serde_json::json!(["Spec.init_ok", "Spec.step_ok"])
    );
    assert_eq!(j0["conformance"]["fixture_cases_executed"], 2);
    assert_eq!(j0["conformance"]["random_valid_cases_executed"], 24);
    assert!(j0["execution_record"]["hashes"]["ir"].is_string());
    assert!(j0["execution_record"]["hashes"]["lean_model"].is_string());
    assert!(j0["execution_record"]["hashes"]["lean_proof"].is_string());
    assert!(j0["execution_record"]["hashes"]["cargo_lock"].is_string());
    assert!(j0["execution_record"]["hashes"]["lake_manifest"].is_string());
    assert!(
        j0["execution_record"]["hashes"]["generated_files"]["tests/lean_bridge_generated.rs"]
            .is_string()
    );

    // Verify zero mutation of source, handwritten Lean, or generated files (AC #3)
    for (p, before) in &before_hashes {
        assert_eq!(&sha256_file(p), before, "file modified by verify: {p:?}");
    }

    // Default relative `--config lean-bridge.toml` invocation from project directory (ensures relative `lean_dir` works)
    let default_rel_out = Command::new(bin)
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(
        default_rel_out.status.code(),
        Some(0),
        "default relative verify failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&default_rel_out.stdout),
        String::from_utf8_lossy(&default_rel_out.stderr)
    );
    let j_rel: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&default_rel_out.stdout)).unwrap();
    assert_eq!(j_rel["exit_code"], 0);
    assert_eq!(j_rel["passed"], true);

    // Human mode also exits 0
    let human_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(human_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&human_out.stdout).contains("Stages: config=Passed"));

    // 4. Exit 6: Unrunnable `lake` (empty PATH while keeping CARGO explicit)
    let cargo_bin = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let missing_lake = Command::new(bin)
        .env("PATH", "")
        .env("CARGO", &cargo_bin)
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(missing_lake.status.code(), Some(6));
    let j6: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&missing_lake.stdout)).unwrap();
    assert_eq!(j6["exit_code"], 6);
    assert_eq!(j6["stages"]["audit"], "failed");
    assert_eq!(j6["stages"]["rust_build"], "skipped");

    // 5. Exit 3: Mutate Rust transition body only (`count == 3` wraps to `0`)
    thread::sleep(Duration::from_millis(1100));
    let buggy_src = COUNTER_RUST_SRC.replace(
        "Event::Inc => Err(Error::Full)",
        "Event::Inc => Ok(State { count: 0 })",
    );
    fs::write(root.join("src/counter.rs"), &buggy_src).unwrap();
    let fail3_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        fail3_out.status.code(),
        Some(3),
        "stdout={}",
        String::from_utf8_lossy(&fail3_out.stdout)
    );
    let j3: serde_json::Value = parse_strict(&String::from_utf8_lossy(&fail3_out.stdout)).unwrap();
    assert_eq!(j3["exit_code"], 3);
    assert_eq!(j3["code"], "RESULT_TAG_MISMATCH");
    assert_eq!(j3["invariant_passed"], true);
    assert_eq!(j3["postcondition_passed"], false);
    assert!(j3["input"].is_object());
    assert!(j3["expected"].is_object());
    assert!(j3["actual"].is_object());
    let replay_file = j3["replay_file"].as_str().unwrap();
    let replay_cmd = j3["replay_command"].as_str().unwrap();
    assert!(replay_cmd.starts_with("lean-bridge replay "));
    let loaded_case = load_counterexample_record(Path::new(replay_file)).unwrap();
    assert_eq!(
        loaded_case.failure_code,
        HarnessFailureCode::ResultTagMismatch
    );
    let comp3 = verify_completion_record(
        &Path::new(replay_file).with_file_name("completion.json"),
        "Counter",
        j3["run_id"].as_str().unwrap(),
        j3["ir_digest"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(comp3.exit_code, 3);

    // 6. Exit 5: Rust compile failure (no AST/IR change)
    thread::sleep(Duration::from_millis(1100));
    let compile_err_src = COUNTER_RUST_SRC.replace("s.count + 1", "s.missing_field");
    fs::write(root.join("src/counter.rs"), compile_err_src).unwrap();
    let fail5_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(fail5_out.status.code(), Some(5));
    let j5: serde_json::Value = parse_strict(&String::from_utf8_lossy(&fail5_out.stdout)).unwrap();
    assert_eq!(j5["exit_code"], 5);
    assert_eq!(j5["stages"]["rust_build"], "failed");
    assert_eq!(j5["stages"]["conformance"], "skipped");
    assert!(!j5["diagnostics"].as_array().unwrap().is_empty());

    // Restore healthy Rust source
    thread::sleep(Duration::from_millis(1100));
    fs::write(root.join("src/counter.rs"), COUNTER_RUST_SRC).unwrap();

    // 7. Exit 2: `sorry` in Proofs/Counter.lean
    thread::sleep(Duration::from_millis(1100));
    fs::write(
        root.join("spec/Proofs/Counter.lean"),
        "import Generated.Goals\n\nnamespace Spec\n\ntheorem init_ok : InitGoal := by\n  sorry\n\ntheorem step_ok : StepGoal := by\n  sorry\n\nend Spec\n",
    )
    .unwrap();
    let fail2_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(fail2_out.status.code(), Some(2));
    let j2: serde_json::Value = parse_strict(&String::from_utf8_lossy(&fail2_out.stdout)).unwrap();
    assert_eq!(j2["exit_code"], 2);
    assert_eq!(j2["stages"]["audit"], "failed");
    assert_eq!(j2["stages"]["rust_build"], "skipped");

    // Restore the proof. Only 4 of the 256 generated counts satisfy the invariant.
    thread::sleep(Duration::from_millis(1100));
    fs::write(
        root.join("spec/Proofs/Counter.lean"),
        PROVEN_PROOFS_COUNTER_LEAN,
    )
    .unwrap();
    write_config(root, 0, 255);
    let rare_config = fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("max_rejects = 200", "max_rejects = 1")
        .replace("proptest_cases = 24", "proptest_cases = 1000");
    fs::write(&cfg_path, &rare_config).unwrap();
    assert_eq!(
        Command::new(bin)
            .args(["gen-tests", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    let fail7_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(fail7_out.status.code(), Some(7));
    let j7: serde_json::Value = parse_strict(&String::from_utf8_lossy(&fail7_out.stdout)).unwrap();
    assert_eq!(j7["exit_code"], 7);
    assert_eq!(j7["stages"]["conformance"], "failed");

    thread::sleep(Duration::from_millis(1100));
    fs::write(
        root.join("src/counter.rs"),
        format!(
            r#"{COUNTER_RUST_SRC}
pub fn constructive() -> impl proptest::strategy::Strategy<Value = State> {{
    use proptest::strategy::Strategy;
    (0u8..=3).prop_map(|count| State {{ count }})
}}

pub fn invalid() -> proptest::strategy::Just<State> {{
    proptest::strategy::Just(State {{ count: 10 }})
}}

pub fn unused() -> proptest::strategy::Just<State> {{
    panic!("exhaustive verification must bypass the constructive generator")
}}
"#
        ),
    )
    .unwrap();
    for (function, mode, expected_exit) in [
        ("invalid", "random", 7),
        ("constructive", "auto", 0),
        ("unused", "exhaustive", 0),
    ] {
        let mut config = rare_config
            .replace(
                "[generation.ranges]",
                &format!("[generation]\nstate_generator = \"counter::{function}\"\n\n[generation.ranges]"),
            )
            .replace(
                "oracle_mode = \"bridge\"",
                &format!("oracle_mode = \"bridge\"\nmode = \"{mode}\"\nexhaustive_threshold = 8"),
            );
        if mode == "exhaustive" {
            config = config.replace("[0, 255]", "[0, 3]");
        }
        thread::sleep(Duration::from_millis(1100));
        fs::write(&cfg_path, config).unwrap();
        let generated = Command::new(bin)
            .args(["gen-tests", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap();
        assert!(generated.status.success(), "{generated:?}");
        let result = Command::new(bin)
            .env("CARGO_TARGET_DIR", target_cache.path())
            .args(["verify", "--format", "json", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(expected_exit), "{result:?}");
        let report: serde_json::Value =
            parse_strict(&String::from_utf8_lossy(&result.stdout)).unwrap();
        let conformance = &report["conformance"];
        match function {
            "constructive" => {
                assert_eq!(conformance["random_valid_cases_executed"], 1000);
                assert_eq!(conformance["random_rejected_cases"], 0);
            }
            "unused" => assert_eq!(conformance["exhaustive_valid_cases_executed"], 8),
            "invalid" => assert_eq!(conformance["random_valid_cases_executed"], 0),
            _ => unreachable!(),
        }
    }
}
