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

const FIXED_COUNTER_RUST_SRC: &str = r#"/// @lean_bridge model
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

const U16_COUNTER_RUST_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub count: u16,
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

const PROVEN_PROOFS_U8_LEAN: &str = r#"import Generated.Goals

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

const PROVEN_PROOFS_U16_LEAN: &str = r#"import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨c⟩
  cases e
  all_goals
    have hc : c.toNat ≤ 3 := by
      simpa [inv, UInt16.le_iff_toNat_le] using hs
    have hcases : c.toNat = 0 ∨ c.toNat = 1 ∨ c.toNat = 2 ∨ c.toNat = 3 := by
      omega
    rcases hcases with h | h | h | h
    all_goals
      have hcu : c = UInt16.ofNat (c.toNat) := by
        simp [UInt16.ofNat_toNat]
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

fn write_config(root: &Path) {
    let toml = "schema_version = 1\n\n\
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
         \"State.count\" = [0, 3]\n\n\
         [verification]\n\
         oracle_mode = \"bridge\"\n\
         proptest_cases = 24\n\
         max_rejects = 200\n\
         seed = 42\n";
    fs::write(root.join("lean-bridge.toml"), toml).unwrap();
}

fn assert_promoted_fixture(bin: &str, root: &Path, case: &Path, target: &Path) {
    let fixtures = root.join("cases/counter.jsonl");
    let original = fs::read(&fixtures).unwrap();
    let case_bytes = fs::read(case).unwrap();
    let promote = |args: &[&str]| {
        Command::new(bin)
            .env("CARGO_TARGET_DIR", target)
            .current_dir(root)
            .arg("promote")
            .arg(case)
            .args(args)
            .output()
            .unwrap()
    };

    let preview = promote(&["--dry-run"]);
    assert!(preview.status.success(), "{preview:?}");
    assert!(
        String::from_utf8_lossy(&preview.stdout).contains("Candidate would append one fixture.")
    );
    assert_eq!(fs::read(&fixtures).unwrap(), original);

    fs::write(root.join("expected.json"), r#"{"err":{"tag":"Full"}}"#).unwrap();
    let approved = ["--approve", "--expected-file", "expected.json"];
    let applied = promote(&approved);
    assert!(applied.status.success(), "{applied:?}");
    let updated = fs::read(&fixtures).unwrap();
    assert!(updated.starts_with(&original));
    assert_eq!(updated.iter().filter(|b| **b == b'\n').count(), 3);
    assert_eq!(fs::read(case).unwrap(), case_bytes);
    let repeated = promote(&approved);
    assert!(repeated.status.success(), "{repeated:?}");
    assert!(String::from_utf8_lossy(&repeated.stdout).contains("already present"));
    assert_eq!(fs::read(&fixtures).unwrap(), updated);

    let verified = Command::new(bin)
        .env("CARGO_TARGET_DIR", target)
        .current_dir(root)
        .args(["verify", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(verified.status.code(), Some(3), "{verified:?}");
    let report: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["stage"], "fixtures");
    assert_eq!(report["code"], "RESULT_TAG_MISMATCH");
}

#[test]
fn cli_replay_end_to_end_reproduces_verifies_fix_and_detects_ir_drift_and_mismatch() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let target_cache = TestTempDir::new("p1-6b-shared-cargo-target");
    let tmp = TestTempDir::new("p1-6b-replay-e2e");
    let root = tmp.path();

    let runtime_path = repo_root().join("crates/lean-bridge-runtime");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\n\
             name = \"counter-replay-e2e\"\n\
             version = \"0.1.0\"\n\
             edition = \"2021\"\n\n\
             [workspace]\n\n\
             [lib]\n\
             name = \"counter_replay_e2e\"\n\
             path = \"src/lib.rs\"\n\n\
             [dev-dependencies]\n\
             lean-bridge-runtime = {{ path = {:?} }}\n\
             proptest = \"1\"\n\
             serde = {{ version = \"1.0\", features = [\"derive\"] }}\n",
            runtime_path.display().to_string()
        ),
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod counter;\n").unwrap();
    fs::write(root.join("src/counter.rs"), BUGGY_COUNTER_RUST_SRC).unwrap();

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
    write_config(root);
    fs::create_dir_all(root.join("cases")).unwrap();
    fs::write(
        root.join("cases/counter.jsonl"),
        "{\"name\":\"inc\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}\n\
         {\"name\":\"dec\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"err\":{\"tag\":\"Empty\"}}}\n",
    )
    .unwrap();

    let cfg_path = root.join("lean-bridge.toml");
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
    fs::write(
        root.join("spec/Models/Counter.lean"),
        PROVEN_MODELS_COUNTER_LEAN,
    )
    .unwrap();
    fs::write(root.join("spec/Proofs/Counter.lean"), PROVEN_PROOFS_U8_LEAN).unwrap();

    // 1. Run `verify --format json` on buggy Rust code -> Exit 3 counterexample
    let verify_out = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["verify", "--format", "json", "--seed", "77", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        verify_out.status.code(),
        Some(3),
        "expected verify Exit 3:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_json: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&verify_out.stdout)).unwrap();
    assert_eq!(verify_json["exit_code"], 3);
    assert_eq!(verify_json["code"], "RESULT_TAG_MISMATCH");
    let orig_run_id = verify_json["run_id"].as_str().unwrap().to_owned();
    let orig_case_rel = verify_json["replay_file"].as_str().unwrap().to_owned();
    let orig_case_abs = if Path::new(&orig_case_rel).is_absolute() {
        PathBuf::from(&orig_case_rel)
    } else {
        root.join(&orig_case_rel)
    };
    assert!(
        orig_case_abs.is_file(),
        "missing case file {orig_case_abs:?}"
    );

    let snippet = |case: &Path| {
        Command::new(bin)
            .arg("lean-repro")
            .arg(case)
            .arg("--config")
            .arg(&cfg_path)
            .output()
            .unwrap()
    };
    let lean_path = root.join("spec/Counterexample.lean");
    let evaluate = |case: &Path| -> serde_json::Value {
        let lean = snippet(case);
        assert!(lean.status.success(), "{lean:?}");
        fs::write(&lean_path, lean.stdout).unwrap();
        let eval = Command::new("lake")
            .args(["env", "lean"])
            .arg(&lean_path)
            .current_dir(root.join("spec"))
            .output()
            .unwrap();
        assert!(eval.status.success(), "{eval:?}");
        parse_strict(&String::from_utf8_lossy(&eval.stdout)).unwrap()
    };
    let evaluated = evaluate(&orig_case_abs);
    assert_eq!(evaluated["expected"], verify_json["expected"]);
    assert_eq!(evaluated["savedExpected"], verify_json["expected"]);
    assert_eq!(evaluated["savedActual"], verify_json["actual"]);
    assert_eq!(evaluated["valid"], true);
    assert_eq!(evaluated["expectedPost"], true);

    let mut panic_case: serde_json::Value =
        parse_strict(&fs::read_to_string(&orig_case_abs).unwrap()).unwrap();
    let message = "braces {expr} quote \" backslash \\ LF\n NUL\0 \u{5165}";
    panic_case["expected"] = serde_json::Value::Null;
    panic_case["actual"] = serde_json::json!({"panic": {"message": message}});
    panic_case["failure_code"] = serde_json::json!("RUST_PANIC");
    let synthetic_case = root.join("panic-case.json");
    fs::write(&synthetic_case, serde_json::to_vec(&panic_case).unwrap()).unwrap();
    let evaluated = evaluate(&synthetic_case);
    assert_eq!(evaluated["savedActual"]["panic"]["message"], message);
    assert!(evaluated["actualPost"].is_null());

    panic_case["ir_digest"] = serde_json::json!("different-digest");
    fs::write(&synthetic_case, serde_json::to_vec(&panic_case).unwrap()).unwrap();
    let mismatch = snippet(&synthetic_case);
    assert_eq!(mismatch.status.code(), Some(4));
    assert!(mismatch.stdout.is_empty());

    // Snapshot hashes before replay
    let tracked = [
        orig_case_abs.clone(),
        root.join("src/counter.rs"),
        root.join("spec/Models/Counter.lean"),
        root.join("spec/Proofs/Counter.lean"),
        root.join("spec/Generated/Counter.lean"),
        root.join("spec/Generated/Goals.lean"),
        root.join("spec/Generated/Audit.lean"),
        root.join("spec/Generated/Oracle.lean"),
        root.join("tests/lean_bridge_generated.rs"),
    ];
    let before_hashes: BTreeMap<PathBuf, String> = tracked
        .iter()
        .map(|p| (p.clone(), sha256_file(p)))
        .collect();

    // 2. `replay <case.json> --format json` -> Exit 3 reproduction & untouched source `case.json`
    let replay_repro = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["replay"])
        .arg(&orig_case_abs)
        .args(["--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        replay_repro.status.code(),
        Some(3),
        "expected replay Exit 3:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&replay_repro.stdout),
        String::from_utf8_lossy(&replay_repro.stderr)
    );
    let r3: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&replay_repro.stdout)).unwrap();
    assert_eq!(r3["schema_version"], 1);
    assert_eq!(r3["exit_code"], 3);
    assert_eq!(r3["passed"], false);
    assert_eq!(r3["resolved"], false);
    assert_eq!(r3["source_run_id"], orig_run_id);
    assert_eq!(r3["source_failure_code"], "RESULT_TAG_MISMATCH");
    assert_eq!(r3["same_failure_classification"], true);
    assert_eq!(r3["code"], "RESULT_TAG_MISMATCH");
    assert_eq!(r3["seed"], "77");
    for stage in ["config", "drift", "audit", "case_load", "rust_build"] {
        assert_eq!(r3["stages"][stage], "passed", "stage={stage}");
    }
    assert_eq!(r3["stages"]["replay"], "failed");
    assert_eq!(r3["failed_stage"], "replay");
    let new_run_id = r3["run_id"].as_str().unwrap();
    assert_ne!(new_run_id, orig_run_id);
    assert!(root
        .join("target/lean-bridge")
        .join(format!("run-{new_run_id}/replay.json"))
        .is_file());
    assert!(root
        .join("target/lean-bridge")
        .join(format!("run-{new_run_id}/case.json"))
        .is_file());

    // Original case.json and all tracked source/spec/generated files must be untouched.
    for (p, before) in &before_hashes {
        assert_eq!(&sha256_file(p), before, "file mutated during replay: {p:?}");
    }

    // Also test default relative `--config` via current_dir + `--format human`
    let replay_human = Command::new(bin)
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["replay", &orig_case_rel])
        .output()
        .unwrap();
    assert_eq!(replay_human.status.code(), Some(3));
    let human_err = String::from_utf8_lossy(&replay_human.stderr);
    assert!(human_err.contains("resolved=false"), "stderr={human_err}");
    assert!(
        human_err.contains("RESULT_TAG_MISMATCH"),
        "stderr={human_err}"
    );

    assert_promoted_fixture(bin, root, &orig_case_abs, target_cache.path());

    // 3. Fix Rust transition body (sleep 1.1s for 1s filesystem mtime granularity) -> `replay` Exit 0
    thread::sleep(Duration::from_millis(1100));
    fs::write(root.join("src/counter.rs"), FIXED_COUNTER_RUST_SRC).unwrap();

    let replay_fixed = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["replay"])
        .arg(&orig_case_abs)
        .args(["--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        replay_fixed.status.code(),
        Some(0),
        "expected replay Exit 0 after fix:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&replay_fixed.stdout),
        String::from_utf8_lossy(&replay_fixed.stderr)
    );
    let r0: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&replay_fixed.stdout)).unwrap();
    assert_eq!(r0["exit_code"], 0);
    assert_eq!(r0["passed"], true);
    assert_eq!(r0["resolved"], true);
    assert_eq!(r0["same_failure_classification"], serde_json::Value::Null);
    for stage in [
        "config",
        "drift",
        "audit",
        "case_load",
        "rust_build",
        "replay",
    ] {
        assert_eq!(r0["stages"][stage], "passed", "stage={stage}");
    }
    assert_eq!(r0["conformance"]["random_valid_cases_executed"], 1);
    assert_eq!(r0["conformance"]["fixture_cases_executed"], 0);

    // 4. Mutate `State.count` `u8` -> `u16`:
    // 4a. Before sync/gen-tests -> Exit 1 (`drift == "failed"`)
    thread::sleep(Duration::from_millis(1100));
    fs::write(root.join("src/counter.rs"), U16_COUNTER_RUST_SRC).unwrap();

    let replay_drift = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["replay"])
        .arg(&orig_case_abs)
        .args(["--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(replay_drift.status.code(), Some(1));
    let r1: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&replay_drift.stdout)).unwrap();
    assert_eq!(r1["exit_code"], 1);
    assert_eq!(r1["stages"]["drift"], "failed");
    assert_eq!(r1["stages"]["audit"], "skipped");

    // 4b. After sync + gen-tests + updating Lean proofs to UInt16 -> Exit 4 (`REPLAY_IR_DIGEST_MISMATCH`)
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
    thread::sleep(Duration::from_millis(1100));
    fs::write(
        root.join("spec/Proofs/Counter.lean"),
        PROVEN_PROOFS_U16_LEAN,
    )
    .unwrap();

    let replay_ir_mismatch = Command::new(bin)
        .env("CARGO_TARGET_DIR", target_cache.path())
        .args(["replay"])
        .arg(&orig_case_abs)
        .args(["--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        replay_ir_mismatch.status.code(),
        Some(4),
        "expected replay Exit 4 on stale ir_digest:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&replay_ir_mismatch.stdout),
        String::from_utf8_lossy(&replay_ir_mismatch.stderr)
    );
    let r4: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&replay_ir_mismatch.stdout)).unwrap();
    assert_eq!(r4["exit_code"], 4);
    assert_eq!(r4["stages"]["audit"], "passed");
    assert_eq!(r4["stages"]["case_load"], "failed");
    assert_eq!(r4["diagnostics"][0]["code"], "REPLAY_IR_DIGEST_MISMATCH");
}
