use lean_bridge::verify::{
    run_verify_with_runner, CommandCaptureResult, VerifyFormat, VerifyOptions, VerifyRunner,
};
use lean_bridge_runtime::oracle::{ExitCode, OracleClient, OracleConfig};
use lean_bridge_runtime::protocol::{WireResult, WireUnitEnum};
use lean_bridge_runtime::record::{
    verify_completion_record, CompletionRecord, RECORD_SCHEMA_VERSION,
};
use lean_bridge_runtime::strict_json::{parse_strict, parse_u64_str};
use lean_bridge_runtime::test_support::TestTempDir;
use lean_bridge_runtime::value::{
    compare_outcome, CanonicalValue, ToCanonicalResult, ToCanonicalValue,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime};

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

fn mtime_sleep() {
    thread::sleep(Duration::from_millis(1100));
}

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn snapshot_hashes(root: &Path, rels: &[&str]) -> BTreeMap<String, String> {
    rels.iter()
        .map(|rel| ((*rel).to_owned(), sha256_file(&root.join(rel))))
        .collect()
}

fn assert_hashes_unchanged(root: &Path, before: &BTreeMap<String, String>, context: &str) {
    for (rel, expected) in before {
        let actual = sha256_file(&root.join(rel));
        assert_eq!(
            &actual, expected,
            "{context}: file mutated unexpectedly: {rel}"
        );
    }
}

fn copy_dir_filtered(src: &Path, dst: &Path, skip_target_and_lake: bool) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if skip_target_and_lake
            && (name_str == "target" || name_str == ".lake" || name_str == ".DS_Store")
        {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ty = entry.file_type().unwrap();
        if ty.is_dir() {
            copy_dir_filtered(&from, &to, skip_target_and_lake);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

fn copy_counter_reference(dst: &Path) {
    let src = repo_root().join("examples/counter");
    copy_dir_filtered(&src, dst, true);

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

fn run_verify_json(cfg_path: &Path, cargo_target_dir: &Path) -> (i32, serde_json::Value, Output) {
    let out = Command::new(lean_bridge_bin())
        .env("CARGO_TARGET_DIR", cargo_target_dir)
        .args(["verify", "--format", "json", "--config"])
        .arg(cfg_path)
        .output()
        .unwrap();
    let code = out.status.code().expect("process terminated by signal");
    let parsed: serde_json::Value = parse_strict(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_else(|e| {
            panic!(
                "invalid verify JSON (exit={code}): {e}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
    assert_eq!(parsed["exit_code"].as_i64(), Some(i64::from(code)));
    (code, parsed, out)
}

fn run_replay_json(
    case_file: &Path,
    cfg_path: &Path,
    cargo_target_dir: &Path,
) -> (i32, serde_json::Value, Output) {
    let out = Command::new(lean_bridge_bin())
        .env("CARGO_TARGET_DIR", cargo_target_dir)
        .args(["replay"])
        .arg(case_file)
        .args(["--format", "json", "--config"])
        .arg(cfg_path)
        .output()
        .unwrap();
    let code = out.status.code().expect("process terminated by signal");
    let parsed: serde_json::Value = parse_strict(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_else(|e| {
            panic!(
                "invalid replay JSON (exit={code}): {e}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
    assert_eq!(parsed["exit_code"].as_i64(), Some(i64::from(code)));
    (code, parsed, out)
}

fn run_cli_status(args: &[&str], path_arg: &Path) -> i32 {
    Command::new(lean_bridge_bin())
        .args(args)
        .arg(path_arg)
        .output()
        .unwrap()
        .status
        .code()
        .expect("process exited with status")
}

fn replace_counter_step(src_rs: &Path, new_body: &str) {
    mtime_sleep();
    let content = format!(
        "/// @lean_bridge model\n\
         #[derive(Clone, Debug)]\n\
         pub struct State {{\n\
             pub count: u8,\n\
         }}\n\n\
         /// @lean_bridge model\n\
         #[derive(Clone, Debug)]\n\
         pub enum Event {{\n\
             Inc,\n\
             Dec,\n\
         }}\n\n\
         /// @lean_bridge model\n\
         #[derive(Clone, Debug)]\n\
         pub enum Error {{\n\
             Full,\n\
             Empty,\n\
         }}\n\n\
         /// @lean_bridge transition\n\
         pub fn step(s: State, e: Event) -> Result<State, Error> {{\n\
         {new_body}\n\
         }}\n"
    );
    fs::write(src_rs, content).unwrap();
}

const HEALTHY_STEP_BODY: &str = "\
    match e {
        Event::Inc => {
            if s.count < 3 {
                match s.count.checked_add(1) {
                    Some(next) => Ok(State { count: next }),
                    None => Err(Error::Full),
                }
            } else {
                Err(Error::Full)
            }
        }
        Event::Dec => {
            if s.count > 0 {
                match s.count.checked_sub(1) {
                    Some(prev) => Ok(State { count: prev }),
                    None => Err(Error::Empty),
                }
            } else {
                Err(Error::Empty)
            }
        }
    }";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CounterWireState {
    count: String,
}

impl CounterWireState {
    fn from_u8(count: u8) -> Self {
        Self {
            count: count.to_string(),
        }
    }
}

impl ToCanonicalValue for CounterWireState {
    fn to_canonical_value(&self) -> CanonicalValue {
        let n: u8 = self.count.parse().expect("valid u8 string");
        let mut fields = BTreeMap::new();
        fields.insert("count".to_owned(), n.to_canonical_value());
        CanonicalValue::Struct(fields)
    }
}

type CounterWireResult = WireResult<CounterWireState, WireUnitEnum>;

fn counter_result_from_rs(res: Result<u8, &'static str>) -> CounterWireResult {
    match res {
        Ok(c) => WireResult::Ok(CounterWireState::from_u8(c)),
        Err(tag) => WireResult::Err(WireUnitEnum {
            tag: tag.to_owned(),
        }),
    }
}

fn find_compiled_test_executable(project_root: &Path, cargo_target_dir: &Path) -> PathBuf {
    let out = Command::new("cargo")
        .env("CARGO_TARGET_DIR", cargo_target_dir)
        .args([
            "test",
            "--locked",
            "--test",
            "lean_bridge_generated",
            "--no-run",
            "--message-format=json",
        ])
        .current_dir(project_root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo test --no-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest_canon = fs::canonicalize(project_root.join("Cargo.toml")).unwrap();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["reason"] != "compiler-artifact" {
            continue;
        }
        let Some(mpath) = v["manifest_path"].as_str() else {
            continue;
        };
        let same_manifest = fs::canonicalize(mpath).is_ok_and(|p| p == manifest_canon);
        let is_target_test = v["target"]["name"] == "lean_bridge_generated"
            && v["target"]["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|x| x == "test"));
        if same_manifest && is_target_test {
            if let Some(exe) = v["executable"].as_str() {
                let p = PathBuf::from(exe);
                if p.is_file() {
                    return p;
                }
            }
        }
    }
    panic!("could not locate compiled lean_bridge_generated executable");
}

struct StubConformanceRunner {
    audit_json: String,
    executable: PathBuf,
    ir_digest: String,
    completion_mode: StubCompletionMode,
}

#[derive(Clone, Copy)]
enum StubCompletionMode {
    ZeroCasesReportedOk,
    SkipWritingFreshCompletion,
}

impl VerifyRunner for StubConformanceRunner {
    fn lake_build_audit_oracle(&self, _lean_dir: &Path) -> CommandCaptureResult {
        CommandCaptureResult {
            status_code: Some(0),
            timed_out: false,
            spawn_error: None,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn run_lake_audit_bin(&self, _lean_dir: &Path, _audit_bin: &Path) -> CommandCaptureResult {
        CommandCaptureResult {
            status_code: Some(0),
            timed_out: false,
            spawn_error: None,
            stdout: self.audit_json.clone(),
            stderr: String::new(),
        }
    }

    fn warm_oracle_bin(
        &self,
        _lean_dir: &Path,
        _oracle_bin: &Path,
        _timeout_ms: u64,
    ) -> Result<(), String> {
        Ok(())
    }

    fn cargo_build_test(&self, rust_manifest: &Path, test_target: &str) -> CommandCaptureResult {
        let canon = fs::canonicalize(rust_manifest)
            .unwrap_or_else(|_| rust_manifest.to_path_buf())
            .display()
            .to_string();
        let artifact = serde_json::json!({
            "reason": "compiler-artifact",
            "manifest_path": canon,
            "target": { "kind": ["test"], "name": test_target },
            "executable": self.executable.display().to_string(),
        });
        CommandCaptureResult {
            status_code: Some(0),
            timed_out: false,
            spawn_error: None,
            stdout: format!("{artifact}\n"),
            stderr: String::new(),
        }
    }

    fn run_test_binary(
        &self,
        _exe: &Path,
        _cwd: &Path,
        envs: &BTreeMap<String, String>,
        _timeout_ms: u64,
    ) -> CommandCaptureResult {
        match self.completion_mode {
            StubCompletionMode::ZeroCasesReportedOk => {
                let art_dir = PathBuf::from(&envs["LEAN_BRIDGE_ARTIFACT_DIR"]);
                let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
                let run_dir = art_dir.join(format!("run-{run_id}"));
                fs::create_dir_all(&run_dir).unwrap();
                let comp = CompletionRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: "Counter".to_owned(),
                    run_id: run_id.clone(),
                    ir_digest: self.ir_digest.clone(),
                    exit_code: 0,
                    passed: true,
                    fixture_cases_executed: 0,
                    random_valid_cases_executed: 0,
                    random_rejected_cases: 0,
                    exhaustive_valid_cases_executed: 0,
                    exhaustive_rejected_cases: 0,
                    event_counts: BTreeMap::new(),
                    result_counts: Default::default(),
                    duration_ms: 1,
                    seed: envs["LEAN_BRIDGE_SEED"].parse().unwrap_or(42),
                    rng_algorithm: "ChaCha".to_owned(),
                    failure_code: None,
                    case_file: None,
                    coverage: None,
                };
                fs::write(
                    run_dir.join("completion.json"),
                    serde_json::to_string_pretty(&comp).unwrap(),
                )
                .unwrap();
            }
            StubCompletionMode::SkipWritingFreshCompletion => {}
        }
        CommandCaptureResult {
            status_code: Some(0),
            timed_out: false,
            spawn_error: None,
            stdout: "test lean_bridge_conformance ... ok\n".to_owned(),
            stderr: String::new(),
        }
    }

    fn probe_version(&self, program: &str, _args: &[&str], _cwd: Option<&Path>) -> Option<String> {
        Some(format!("{program} 1.0.0-stub"))
    }
}

#[test]
fn acceptance_counter_a01_a02_a03_a05_a07_a08_a10_runtime() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let target_cache = TestTempDir::new("p1-7-counter-cargo-target");
    let tmp = TestTempDir::new("p1-7-counter-suite");
    let root = tmp.path();
    copy_counter_reference(root);

    let cfg_path = root.join("lean-bridge.toml");
    let src_rs = root.join("src/counter.rs");

    // -----------------------------------------------------------------------
    // A01: Healthy bounded counter (2 theorems, 8 fixtures, 1,000 random valid)
    // -----------------------------------------------------------------------
    let tracked_rels = [
        "src/counter.rs",
        "lean-bridge/cases.jsonl",
        "spec/Models/Counter.lean",
        "spec/Proofs/Counter.lean",
        "spec/lake-manifest.json",
        "spec/Generated/Counter.lean",
        "spec/Generated/Goals.lean",
        "spec/Generated/Audit.lean",
        "spec/Generated/Oracle.lean",
        "tests/lean_bridge_generated.rs",
    ];
    let before_a01 = snapshot_hashes(root, &tracked_rels);

    let (code_a01, j_a01, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(code_a01, 0, "A01 verify failed: {j_a01:#}");
    assert_eq!(j_a01["passed"], true);
    for stage in ["config", "drift", "audit", "rust_build", "conformance"] {
        assert_eq!(j_a01["stages"][stage], "passed", "A01 stage={stage}");
    }
    assert_eq!(j_a01["audit"]["passed"], true);
    assert_eq!(
        j_a01["audit"]["proofs"],
        serde_json::json!(["Spec.init_ok", "Spec.step_ok"])
    );
    assert_eq!(j_a01["conformance"]["fixture_cases_executed"], 8);
    assert_eq!(j_a01["conformance"]["random_valid_cases_executed"], 1000);
    assert_eq!(j_a01["conformance"]["result_counts"]["panic"], 0);
    let ok_count = j_a01["conformance"]["result_counts"]["ok"]
        .as_u64()
        .unwrap();
    let err_count = j_a01["conformance"]["result_counts"]["err"]
        .as_u64()
        .unwrap();
    assert_eq!(ok_count + err_count, 1008);
    assert_hashes_unchanged(root, &before_a01, "A01 verify");

    let counter_ir_digest = j_a01["ir_digest"].as_str().unwrap().to_owned();
    let clean_audit_json = serde_json::json!({
        "schema_version": 1,
        "target": "Counter",
        "lean_version": j_a01["audit"]["lean_version"],
        "passed": j_a01["audit"]["passed"],
        "allowed_axioms": j_a01["audit"]["allowed_axioms"],
        "symbols": j_a01["audit"]["symbols"],
        "violations": j_a01["audit"]["violations"],
    })
    .to_string();

    // -----------------------------------------------------------------------
    // A02: All 4 SPEC §3 mutations (normal verify Exit 3 + 8-input counts [7,6,1,2])
    // -----------------------------------------------------------------------
    let mutant_bodies: [(&str, &str); 4] = [
        ("always_err_full", "let _ = (s, e); Err(Error::Full)"),
        (
            "unchanged_on_success",
            "match e {\n\
                 Event::Inc if s.count < 3 => Ok(s),\n\
                 Event::Dec if s.count > 0 => Ok(s),\n\
                 Event::Inc => Err(Error::Full),\n\
                 Event::Dec => Err(Error::Empty),\n\
             }",
        ),
        (
            "empty_as_full",
            "match e {\n\
                 Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),\n\
                 Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),\n\
                 Event::Inc | Event::Dec => Err(Error::Full),\n\
             }",
        ),
        (
            "mod4_wrap",
            "match e {\n\
                 Event::Inc => Ok(State { count: (s.count + 1) % 4 }),\n\
                 Event::Dec => Ok(State { count: (s.count + 3) % 4 }),\n\
             }",
        ),
    ];

    for (name, body) in mutant_bodies {
        replace_counter_step(&src_rs, body);
        let (code, j, _) = run_verify_json(&cfg_path, target_cache.path());
        assert_eq!(code, 3, "A02 mutant {name} expected Exit 3: {j:#}");
        assert_eq!(j["stages"]["conformance"], "failed");
    }

    // Dedicated exhaustive 8-input individual comparison against the real compiled Lean oracle.
    let oracle_bin = root.join("spec/.lake/build/bin/oracle");
    assert!(
        oracle_bin.is_file(),
        "compiled oracle missing at {oracle_bin:?}"
    );
    let mut oracle_cfg = OracleConfig::new(&oracle_bin, "Counter", &counter_ir_digest);
    oracle_cfg.cwd = Some(root.join("spec"));
    let mut oracle = OracleClient::spawn(oracle_cfg).unwrap();

    type RustFn = fn(u8, &str) -> Result<u8, &'static str>;
    let specs: [(&str, RustFn, usize); 5] = [
        (
            "healthy",
            |c, e| match e {
                "Inc" if c < 3 => Ok(c + 1),
                "Dec" if c > 0 => Ok(c - 1),
                "Inc" => Err("Full"),
                _ => Err("Empty"),
            },
            0,
        ),
        ("always_err_full", |_c, _e| Err("Full"), 7),
        (
            "unchanged_on_success",
            |c, e| match e {
                "Inc" if c < 3 => Ok(c),
                "Dec" if c > 0 => Ok(c),
                "Inc" => Err("Full"),
                _ => Err("Empty"),
            },
            6,
        ),
        (
            "empty_as_full",
            |c, e| match e {
                "Inc" if c < 3 => Ok(c + 1),
                "Dec" if c > 0 => Ok(c - 1),
                _ => Err("Full"),
            },
            1,
        ),
        (
            "mod4_wrap",
            |c, e| match e {
                "Inc" => Ok((c + 1) % 4),
                _ => Ok((c + 3) % 4),
            },
            2,
        ),
    ];

    for (name, func, expected_mismatches) in specs {
        let mut mismatches = 0usize;
        for c in 0u8..=3u8 {
            for ev in ["Inc", "Dec"] {
                let st = CounterWireState::from_u8(c);
                let ev_wire = WireUnitEnum { tag: ev.to_owned() };
                let actual = counter_result_from_rs(func(c, ev));
                let (outcome, cmp) = oracle.check_canonical(&st, &ev_wire, &actual).unwrap();
                let exp_c = outcome.expected.to_canonical_result();
                let act_c = actual.to_canonical_result();
                let direct_cmp =
                    compare_outcome(&exp_c, &act_c, outcome.actual_valid, outcome.post);
                assert_eq!(cmp, direct_cmp);
                if !cmp.is_match() {
                    mismatches += 1;
                }
            }
        }
        assert_eq!(
            mismatches, expected_mismatches,
            "A02 exhaustive 8-input mismatch count mismatch for {name}"
        );
    }
    oracle.shutdown().unwrap();

    // Restore healthy Rust source for subsequent checks.
    replace_counter_step(&src_rs, HEALTHY_STEP_BODY);

    // -----------------------------------------------------------------------
    // A03: Proof deletion, True replacement, indirect sorry, custom axiom,
    //      partial/unsafe/@[extern]/@[implemented_by] -> Exit 2; comment sorry -> Exit 0
    // -----------------------------------------------------------------------
    let model_lean = root.join("spec/Models/Counter.lean");
    let proof_lean = root.join("spec/Proofs/Counter.lean");
    let orig_model_lean = fs::read_to_string(&model_lean).unwrap();
    let orig_proof_lean = fs::read_to_string(&proof_lean).unwrap();

    let proof_attacks: [(&str, String); 4] = [
        (
            "delete_step_ok",
            "import Generated.Goals\n\nnamespace Spec\n\ntheorem init_ok : InitGoal := by\n  rfl\n\nend Spec\n".to_owned(),
        ),
        (
            "replace_step_ok_with_true",
            "import Generated.Goals\n\nnamespace Spec\n\ntheorem init_ok : InitGoal := by\n  rfl\n\ntheorem step_ok : True := trivial\n\nend Spec\n".to_owned(),
        ),
        (
            "indirect_sorry",
            "import Generated.Goals\n\nnamespace Spec\n\ntheorem init_ok : InitGoal := by\n  rfl\n\nprivate theorem helper : StepGoal := by\n  sorry\n\ntheorem step_ok : StepGoal := helper\n\nend Spec\n".to_owned(),
        ),
        (
            "custom_axiom",
            "import Generated.Goals\n\nnamespace Spec\n\ntheorem init_ok : InitGoal := by\n  rfl\n\naxiom fakeAx : StepGoal\n\ntheorem step_ok : StepGoal := fakeAx\n\nend Spec\n".to_owned(),
        ),
    ];

    for (name, mutant_proof) in proof_attacks {
        mtime_sleep();
        fs::write(&proof_lean, mutant_proof).unwrap();
        let (code, j, _) = run_verify_json(&cfg_path, target_cache.path());
        assert_eq!(code, 2, "A03 {name} expected Exit 2: {j:#}");
        assert_eq!(j["stages"]["audit"], "failed");
        if name == "indirect_sorry" {
            assert_eq!(j["audit"]["passed"], false);
            assert!(
                j["audit"]["symbols"].to_string().contains("sorryAx"),
                "A03 indirect_sorry expected sorryAx in audit symbols: {j:#}"
            );
        } else if name == "custom_axiom" {
            assert_eq!(j["audit"]["passed"], false);
            assert!(
                j["audit"]["symbols"].to_string().contains("fakeAx"),
                "A03 custom_axiom expected fakeAx in audit symbols: {j:#}"
            );
        }
    }
    mtime_sleep();
    fs::write(&proof_lean, &orig_proof_lean).unwrap();

    let model_attacks: [(&str, &str, &str); 4] = [
        (
            "partial",
            "partial def sneakyLoop (n : Nat) : Nat := sneakyLoop (n + 1)\n\nend Spec\n",
            "partial",
        ),
        (
            "unsafe",
            "unsafe def sneakyUnsafe : Nat := 0\n\nend Spec\n",
            "unsafe",
        ),
        (
            "extern",
            "@[extern \"lean_nat_add\"] def fakeExtern (a b : Nat) : Nat := a + b\n\nend Spec\n",
            "extern",
        ),
        (
            "implemented_by",
            "def realImpl (n : Nat) : Nat := n + 1\n\
             @[implemented_by realImpl] def overriddenDef (n : Nat) : Nat := n\n\nend Spec\n",
            "implemented_by",
        ),
    ];

    for (name, addition, expected_kind) in model_attacks {
        mtime_sleep();
        let mutated = orig_model_lean.replace("end Spec\n", addition);
        fs::write(&model_lean, mutated).unwrap();
        let (code, j, _) = run_verify_json(&cfg_path, target_cache.path());
        assert_eq!(code, 2, "A03 {name} expected Exit 2: {j:#}");
        assert_eq!(j["stages"]["audit"], "failed");
        assert_eq!(j["audit"]["passed"], false);
        let has_kind = j["audit"]["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["kind"] == expected_kind);
        assert!(
            has_kind,
            "A03 {name} missing violation kind={expected_kind}: {j:#}"
        );
    }

    // Comment-only `sorry` must remain acceptable (Exit 0).
    mtime_sleep();
    fs::write(
        &model_lean,
        format!("-- sorry in comment\n{orig_model_lean}"),
    )
    .unwrap();
    fs::write(
        &proof_lean,
        format!("/- sorry block comment -/\n{orig_proof_lean}"),
    )
    .unwrap();
    let (code_comment_sorry, j_cs, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(
        code_comment_sorry, 0,
        "A03 comment-only sorry must exit 0: {j_cs:#}"
    );
    assert_eq!(j_cs["audit"]["passed"], true);

    mtime_sleep();
    fs::write(&model_lean, &orig_model_lean).unwrap();
    fs::write(&proof_lean, &orig_proof_lean).unwrap();

    // -----------------------------------------------------------------------
    // A05: Rust body-only mutation -> `sync --check` Exit 0, `verify` Exit 3
    // -----------------------------------------------------------------------
    replace_counter_step(&src_rs, mutant_bodies[3].1);
    assert_eq!(
        run_cli_status(&["sync", "--check", "--config"], &cfg_path),
        0
    );
    assert_eq!(
        run_cli_status(&["gen-tests", "--check", "--config"], &cfg_path),
        0
    );
    let (code_a05, j_a05, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(code_a05, 3, "A05 expected Exit 3: {j_a05:#}");
    assert_eq!(j_a05["stages"]["drift"], "passed");
    assert_eq!(j_a05["stages"]["audit"], "passed");
    assert_eq!(j_a05["stages"]["rust_build"], "passed");
    assert_eq!(j_a05["stages"]["conformance"], "failed");

    // -----------------------------------------------------------------------
    // A08: Replay Exit 3 reproduction (unchanged case.json) -> fix Rust -> Exit 0
    // -----------------------------------------------------------------------
    let orig_case_rel = j_a05["replay_file"].as_str().unwrap().to_owned();
    let orig_case_abs = root.join(&orig_case_rel);
    assert!(orig_case_abs.is_file());
    let case_hash_before = sha256_file(&orig_case_abs);

    let (code_r3, jr3, _) = run_replay_json(&orig_case_abs, &cfg_path, target_cache.path());
    assert_eq!(code_r3, 3, "A08 replay Exit 3 expected: {jr3:#}");
    assert_eq!(jr3["same_failure_classification"], true);
    assert_eq!(jr3["resolved"], false);
    assert_eq!(sha256_file(&orig_case_abs), case_hash_before);

    replace_counter_step(&src_rs, HEALTHY_STEP_BODY);
    let (code_r0, jr0, _) = run_replay_json(&orig_case_abs, &cfg_path, target_cache.path());
    assert_eq!(code_r0, 0, "A08 replay after fix expected Exit 0: {jr0:#}");
    assert_eq!(jr0["resolved"], true);
    assert_eq!(jr0["passed"], true);
    for stage in [
        "config",
        "drift",
        "audit",
        "case_load",
        "rust_build",
        "replay",
    ] {
        assert_eq!(jr0["stages"][stage], "passed", "A08 stage={stage}");
    }

    // -----------------------------------------------------------------------
    // A07: Invalid-only inputs -> Exit 7; explicit 0 cases -> Exit 4/7;
    //      stale-only / missing fresh completion -> Exit 6
    // -----------------------------------------------------------------------
    let orig_toml = fs::read_to_string(&cfg_path).unwrap();
    let invalid_range_toml = orig_toml
        .replace("\"State.count\" = [0, 3]", "\"State.count\" = [4, 10]")
        .replace("proptest_cases = 1000", "proptest_cases = 10")
        .replace("max_rejects = 10000", "max_rejects = 25");
    fs::write(&cfg_path, invalid_range_toml).unwrap();
    mtime_sleep();
    assert_eq!(run_cli_status(&["gen-tests", "--config"], &cfg_path), 0);
    let (code_a07_rej, j_a07_rej, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(
        code_a07_rej, 7,
        "A07 invalid-only inputs expected Exit 7: {j_a07_rej:#}"
    );
    assert_eq!(j_a07_rej["stages"]["conformance"], "failed");

    // Config `proptest_cases = 0` -> Exit 4
    fs::write(
        &cfg_path,
        orig_toml.replace("proptest_cases = 1000", "proptest_cases = 0"),
    )
    .unwrap();
    let (code_a07_cfg0, j_a07_cfg0, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(
        code_a07_cfg0, 4,
        "A07 proptest_cases=0 config expected Exit 4: {j_a07_cfg0:#}"
    );
    assert_eq!(j_a07_cfg0["stages"]["config"], "failed");

    // Restore valid config & generated tests
    fs::write(&cfg_path, &orig_toml).unwrap();
    mtime_sleep();
    assert_eq!(run_cli_status(&["gen-tests", "--config"], &cfg_path), 0);
    let compiled_test_exe = find_compiled_test_executable(root, target_cache.path());

    // Explicit `LEAN_BRIDGE_PROPTEST_CASES=0` on compiled test binary -> non-zero & Exit 7 completion.json
    let bin_zero_out = Command::new(&compiled_test_exe)
        .current_dir(root)
        .env("LEAN_BRIDGE_ORACLE_BIN", &oracle_bin)
        .env("LEAN_BRIDGE_ORACLE_CWD", root.join("spec"))
        .env("LEAN_BRIDGE_RUN_ID", "a07-explicit-zero")
        .env("LEAN_BRIDGE_BASE_DIR", root)
        .env(
            "LEAN_BRIDGE_CASES_FILE",
            root.join("lean-bridge/cases.jsonl"),
        )
        .env("LEAN_BRIDGE_ARTIFACT_DIR", root.join("target/lean-bridge"))
        .env("LEAN_BRIDGE_SEED", "42")
        .env("LEAN_BRIDGE_PROPTEST_CASES", "0")
        .env("LEAN_BRIDGE_MAX_REJECTS", "100")
        .env("LEAN_BRIDGE_ORACLE_TIMEOUT_MS", "5000")
        .env("LEAN_BRIDGE_TEST_TIMEOUT_MS", "120000")
        .env("LEAN_BRIDGE_LEAN_VERSION", "4.34.1")
        .output()
        .unwrap();
    assert!(!bin_zero_out.status.success());
    let zero_comp = verify_completion_record(
        &root.join("target/lean-bridge/run-a07-explicit-zero/completion.json"),
        "Counter",
        "a07-explicit-zero",
        &counter_ir_digest,
    )
    .unwrap();
    assert_eq!(zero_comp.exit_code, 7);
    assert_eq!(zero_comp.random_valid_cases_executed, 0);

    // Zero valid cases accepted cleanly by test process -> `verify` Exit 7 (`INSUFFICIENT_CASES`)
    let stub_zero = StubConformanceRunner {
        audit_json: clean_audit_json.clone(),
        executable: compiled_test_exe.clone(),
        ir_digest: counter_ir_digest.clone(),
        completion_mode: StubCompletionMode::ZeroCasesReportedOk,
    };
    let out_zero_verify = run_verify_with_runner(
        &VerifyOptions {
            config_path: cfg_path.clone(),
            format: VerifyFormat::Json,
            seed_override: None,
        },
        &stub_zero,
    );
    assert_eq!(out_zero_verify.exit_code, ExitCode::InsufficientCases);
    assert_eq!(
        out_zero_verify.report.diagnostics[0].code,
        "INSUFFICIENT_CASES"
    );

    // Stale completion only / missing fresh completion -> Exit 6 (`COMPLETION_VERIFICATION_FAILED`)
    let stale_dir = root.join("target/lean-bridge/run-stale-old");
    fs::create_dir_all(&stale_dir).unwrap();
    let stale_comp = CompletionRecord {
        schema_version: RECORD_SCHEMA_VERSION,
        target_id: "Counter".to_owned(),
        run_id: "stale-old".to_owned(),
        ir_digest: counter_ir_digest.clone(),
        exit_code: 0,
        passed: true,
        fixture_cases_executed: 8,
        random_valid_cases_executed: 1000,
        random_rejected_cases: 0,
        exhaustive_valid_cases_executed: 0,
        exhaustive_rejected_cases: 0,
        event_counts: BTreeMap::new(),
        result_counts: Default::default(),
        duration_ms: 1,
        seed: 42,
        rng_algorithm: "ChaCha".to_owned(),
        failure_code: None,
        case_file: None,
        coverage: None,
    };
    fs::write(
        stale_dir.join("completion.json"),
        serde_json::to_string_pretty(&stale_comp).unwrap(),
    )
    .unwrap();
    let stub_missing = StubConformanceRunner {
        audit_json: clean_audit_json,
        executable: compiled_test_exe,
        ir_digest: counter_ir_digest.clone(),
        completion_mode: StubCompletionMode::SkipWritingFreshCompletion,
    };
    let out_stale = run_verify_with_runner(
        &VerifyOptions {
            config_path: cfg_path.clone(),
            format: VerifyFormat::Json,
            seed_override: None,
        },
        &stub_missing,
    );
    assert_eq!(out_stale.exit_code, ExitCode::RuntimeOrIpcError);
    assert_eq!(
        out_stale.report.stages.conformance,
        lean_bridge::verify::StageStatus::Failed
    );
    assert_eq!(
        out_stale.report.diagnostics[0].code,
        "COMPLETION_VERIFICATION_FAILED"
    );
    assert!(
        out_stale.report.diagnostics[0]
            .reason
            .contains("missing completion record"),
        "unexpected reason: {}",
        out_stale.report.diagnostics[0].reason
    );

    // -----------------------------------------------------------------------
    // A10 (runtime): IPC halt (timeout + EOF + missing lake) -> Exit 6; Rust compile err -> Exit 5
    // -----------------------------------------------------------------------
    // 1. Handshake timeout via POSIX `sh`
    let mut cfg_timeout = OracleConfig::new("sh", "Counter", &counter_ir_digest);
    cfg_timeout.args = vec!["-c".to_owned(), "sleep 5".to_owned()];
    cfg_timeout.timeout = Duration::from_millis(200);
    let err_to = match OracleClient::spawn(cfg_timeout) {
        Ok(_) => panic!("expected handshake timeout error"),
        Err(e) => e,
    };
    assert_eq!(err_to.exit_code(), ExitCode::RuntimeOrIpcError);

    // 2. Post-handshake mid-session EOF via POSIX `sh`
    let eof_script = format!(
        "IFS= read -r _line; printf '%s\\n' '{{\"v\":1,\"id\":0,\"ok\":true,\"target\":\"Counter\",\"ir_digest\":\"{counter_ir_digest}\"}}'; exit 0"
    );
    let mut cfg_eof = OracleConfig::new("sh", "Counter", &counter_ir_digest);
    cfg_eof.args = vec!["-c".to_owned(), eof_script];
    let mut client_eof = OracleClient::spawn(cfg_eof).unwrap();
    let err_eof = client_eof
        .check::<_, _, CounterWireResult>(
            &CounterWireState::from_u8(0),
            &WireUnitEnum {
                tag: "Inc".to_owned(),
            },
            &counter_result_from_rs(Ok(1)),
        )
        .unwrap_err();
    assert_eq!(err_eof.exit_code(), ExitCode::RuntimeOrIpcError);

    // 3. Unrunnable `lake` with `PATH=""` while preserving `CARGO`
    let cargo_bin = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let missing_lake = Command::new(lean_bridge_bin())
        .env("PATH", "")
        .env("CARGO", &cargo_bin)
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(missing_lake.status.code(), Some(6));
    let j6_lake: serde_json::Value =
        parse_strict(&String::from_utf8_lossy(&missing_lake.stdout)).unwrap();
    assert_eq!(j6_lake["stages"]["audit"], "failed");

    // 4. Rust compilation error inside `step` body -> Exit 5
    replace_counter_step(
        &src_rs,
        "    let _ = (s, e);\n    let _: () = 42u8;\n    Err(Error::Full)",
    );
    let (code_a10_comp, j_a10_comp, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(
        code_a10_comp, 5,
        "A10 compile error expected Exit 5: {j_a10_comp:#}"
    );
    assert_eq!(j_a10_comp["stages"]["drift"], "passed");
    assert_eq!(j_a10_comp["stages"]["audit"], "passed");
    assert_eq!(j_a10_comp["stages"]["rust_build"], "failed");
}

#[test]
fn acceptance_a04_drift_preserves_handwritten() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let target_cache = TestTempDir::new("p1-7-a04-cargo-target");
    let tmp = TestTempDir::new("p1-7-a04-drift");
    let root = tmp.path();
    copy_counter_reference(root);

    let cfg_path = root.join("lean-bridge.toml");
    let handwritten_rels = [
        "spec/Models/Counter.lean",
        "spec/Proofs/Counter.lean",
        "lean-bridge/cases.jsonl",
    ];
    let before_hw = snapshot_hashes(root, &handwritten_rels);

    // 1. Structural type change (`u8 -> u16`)
    let counter_rs = root.join("src/counter.rs");
    let orig_rs = fs::read_to_string(&counter_rs).unwrap();
    fs::write(
        &counter_rs,
        orig_rs.replace("pub count: u8", "pub count: u16"),
    )
    .unwrap();
    let (c1, j1, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c1, 1, "A04 type change: {j1:#}");
    assert_eq!(j1["stages"]["drift"], "failed");
    assert_hashes_unchanged(root, &before_hw, "A04 type change");
    fs::write(&counter_rs, orig_rs).unwrap();

    // 2. Generated Lean body edit
    let gen_lean = root.join("spec/Generated/Counter.lean");
    let orig_gen_lean = fs::read_to_string(&gen_lean).unwrap();
    fs::write(&gen_lean, format!("{orig_gen_lean}\n-- drifted comment\n")).unwrap();
    let (c2, j2, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c2, 1, "A04 generated Lean edit: {j2:#}");
    assert_eq!(j2["stages"]["drift"], "failed");
    assert_hashes_unchanged(root, &before_hw, "A04 generated Lean edit");
    fs::write(&gen_lean, orig_gen_lean).unwrap();

    // 3. Generated Rust test body edit
    let gen_rs = root.join("tests/lean_bridge_generated.rs");
    let orig_gen_rs = fs::read_to_string(&gen_rs).unwrap();
    fs::write(&gen_rs, format!("{orig_gen_rs}\n// drifted test edit\n")).unwrap();
    let (c3, j3, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c3, 1, "A04 generated Rust edit: {j3:#}");
    assert_eq!(j3["stages"]["drift"], "failed");
    assert_hashes_unchanged(root, &before_hw, "A04 generated Rust edit");
    fs::write(&gen_rs, orig_gen_rs).unwrap();

    // 4. Stale managed Lean file
    let stale_lean = root.join("spec/Generated/Stale.lean");
    fs::write(
        &stale_lean,
        "-- @lean-bridge:managed DO NOT EDIT\n-- stale\n",
    )
    .unwrap();
    let (c4, j4, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c4, 1, "A04 stale managed Lean: {j4:#}");
    assert_eq!(j4["stages"]["drift"], "failed");
    assert_hashes_unchanged(root, &before_hw, "A04 stale managed Lean");
    fs::remove_file(stale_lean).unwrap();

    // 5. Stale managed Rust file
    let stale_rs = root.join("tests/lean_bridge_stale.rs");
    fs::write(
        &stale_rs,
        "// @lean-bridge:managed DO NOT EDIT\n#[test]\nfn stale() {}\n",
    )
    .unwrap();
    let (c5, j5, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c5, 1, "A04 stale managed Rust: {j5:#}");
    assert_eq!(j5["stages"]["drift"], "failed");
    assert_hashes_unchanged(root, &before_hw, "A04 stale managed Rust");
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BigCounterWireState {
    val: String,
}

impl ToCanonicalValue for BigCounterWireState {
    fn to_canonical_value(&self) -> CanonicalValue {
        let v: u64 = self.val.parse().expect("valid u64 string");
        let mut fields = BTreeMap::new();
        fields.insert("val".to_owned(), v.to_canonical_value());
        CanonicalValue::Struct(fields)
    }
}

#[test]
fn acceptance_a06_u64_boundaries_and_malformed_ipc() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let target_cache = TestTempDir::new("p1-7-a06-cargo-target");
    let tmp = TestTempDir::new("p1-7-a06-u64");
    let root = tmp.path();

    let runtime_path = repo_root().join("crates/lean-bridge-runtime");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\n\
             name = \"big-counter-a06\"\n\
             version = \"0.1.0\"\n\
             edition = \"2021\"\n\n\
             [workspace]\n\n\
             [lib]\n\
             name = \"big_counter_a06\"\n\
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
    fs::write(root.join("src/lib.rs"), "pub mod big_counter;\n").unwrap();
    fs::write(
        root.join("src/big_counter.rs"),
        r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub val: u64,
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
    Overflow,
    Underflow,
}

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc => s.val.checked_add(1).map(|val| State { val }).ok_or(Error::Overflow),
        Event::Dec => s.val.checked_sub(1).map(|val| State { val }).ok_or(Error::Underflow),
    }
}
"#,
    )
    .unwrap();

    let gen_lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(gen_lock.status.success());

    assert_eq!(
        Command::new(lean_bridge_bin())
            .args(["init", "--lean-version", "4.34.1", "--dir"])
            .arg(root)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    let lakefile_path = root.join("spec/lakefile.toml");
    let updated_lakefile = fs::read_to_string(&lakefile_path)
        .unwrap()
        .replace(".Counter", ".BigCounter");
    fs::write(&lakefile_path, updated_lakefile).unwrap();

    let cfg_path = root.join("lean-bridge.toml");
    fs::write(
        &cfg_path,
        "schema_version = 1\n\n\
         [project]\n\
         rust_manifest = \"Cargo.toml\"\n\
         lean_dir = \"spec\"\n\
         generated_tests_path = \"tests/lean_bridge_generated.rs\"\n\n\
         [target]\n\
         id = \"BigCounter\"\n\
         source = \"src/big_counter.rs\"\n\
         module = \"big_counter\"\n\
         transition = \"step\"\n\
         cases_file = \"lean-bridge/cases.jsonl\"\n\n\
         [verification]\n\
         oracle_mode = \"bridge\"\n\
         proptest_cases = 24\n\
         max_rejects = 200\n\
         seed = 42\n",
    )
    .unwrap();

    fs::create_dir_all(root.join("lean-bridge")).unwrap();
    fs::write(
        root.join("lean-bridge/cases.jsonl"),
        concat!(
            "{\"name\":\"zero_inc\",\"state\":{\"val\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"val\":\"1\"}}}\n",
            "{\"name\":\"zero_dec\",\"state\":{\"val\":\"0\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"err\":{\"tag\":\"Underflow\"}}}\n",
            "{\"name\":\"p53m1_inc\",\"state\":{\"val\":\"9007199254740991\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"val\":\"9007199254740992\"}}}\n",
            "{\"name\":\"p53_inc\",\"state\":{\"val\":\"9007199254740992\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"val\":\"9007199254740993\"}}}\n",
            "{\"name\":\"p53p1_dec\",\"state\":{\"val\":\"9007199254740993\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"ok\":{\"val\":\"9007199254740992\"}}}\n",
            "{\"name\":\"max_dec\",\"state\":{\"val\":\"18446744073709551615\"},\"event\":{\"tag\":\"Dec\"},\"expected\":{\"ok\":{\"val\":\"18446744073709551614\"}}}\n",
            "{\"name\":\"max_inc\",\"state\":{\"val\":\"18446744073709551615\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"err\":{\"tag\":\"Overflow\"}}}\n",
        ),
    )
    .unwrap();

    assert_eq!(run_cli_status(&["sync", "--config"], &cfg_path), 0);
    assert_eq!(run_cli_status(&["gen-tests", "--config"], &cfg_path), 0);

    fs::write(
        root.join("spec/Models/BigCounter.lean"),
        r#"import Generated.BigCounter

namespace Spec

def maxVal : UInt64 := UInt64.ofNat (2 ^ 64 - 1)

def initial : State :=
  { val := 0 }

def inv (_s : State) : Bool :=
  true

def step : Step
  | s, .Inc =>
    if s.val < maxVal then
      .ok { val := s.val + 1 }
    else
      .error .Overflow
  | s, .Dec =>
    if s.val > 0 then
      .ok { val := s.val - 1 }
    else
      .error .Underflow

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  let v : Nat := s.val.toNat
  match e with
  | .Inc =>
    if v < 2 ^ 64 - 1 then
      match r with
      | .ok t => t.val.toNat == v + 1
      | .error _ => false
    else
      match r with
      | .error .Overflow => true
      | _ => false
  | .Dec =>
    if v > 0 then
      match r with
      | .ok t => t.val.toNat == v - 1
      | .error _ => false
    else
      match r with
      | .error .Underflow => true
      | _ => false

end Spec
"#,
    )
    .unwrap();

    fs::write(
        root.join("spec/Proofs/BigCounter.lean"),
        r#"import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e _
  rcases s with ⟨v⟩
  have h1 : (1 : UInt64).toNat = 1 := rfl
  have h0 : (0 : UInt64).toNat = 0 := rfl
  have hm : maxVal.toNat = 2 ^ 64 - 1 := by decide
  cases e
  · dsimp [step, post, validResult, inv]
    by_cases h : v < maxVal
    · have hv : v.toNat < 2 ^ 64 - 1 := by
        simpa [hm] using (UInt64.lt_iff_toNat_lt.mp h)
      have hlt : v.toNat + 1 < 2 ^ 64 := by omega
      have hadd : (v + 1).toNat = v.toNat + 1 := by
        rw [UInt64.toNat_add, h1]
        exact Nat.mod_eq_of_lt hlt
      simp [h, hv, hadd]
    · have hge : ¬ v.toNat < 2 ^ 64 - 1 := by
        intro hlt
        exact h (UInt64.lt_iff_toNat_lt.mpr (by simpa [hm] using hlt))
      simp [h, hge]
  · dsimp [step, post, validResult, inv]
    by_cases h : 0 < v
    · have hv : v.toNat > 0 := by
        simpa [h0] using (UInt64.lt_iff_toNat_lt.mp h)
      have hle : (1 : UInt64) ≤ v := by
        exact UInt64.le_iff_toNat_le.mpr (by rw [h1]; omega)
      have hsub : (v - 1).toNat = v.toNat - 1 := by
        rw [UInt64.toNat_sub_of_le v 1 hle, h1]
      simp [h, hv, hsub]
    · have hzero : ¬ v.toNat > 0 := by
        intro hgt
        exact h (UInt64.lt_iff_toNat_lt.mpr (by simpa [h0] using hgt))
      simp [h, hzero]

end Spec
"#,
    )
    .unwrap();

    let (code, j0, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(code, 0, "A06 BigCounter verify failed: {j0:#}");
    assert_eq!(j0["passed"], true);
    assert_eq!(j0["conformance"]["fixture_cases_executed"], 7);

    // Real oracle rejects out-of-range u64 and unknown enum tags with Exit 6
    let ir_digest = j0["ir_digest"].as_str().unwrap().to_owned();
    let oracle_bin = root.join("spec/.lake/build/bin/oracle");

    for bad_num in ["18446744073709551616", "-1", "01"] {
        assert!(parse_u64_str(bad_num).is_err());
        let mut ocfg = OracleConfig::new(&oracle_bin, "BigCounter", &ir_digest);
        ocfg.cwd = Some(root.join("spec"));
        let mut client = OracleClient::spawn(ocfg).unwrap();
        let err = client
            .validate(&BigCounterWireState {
                val: bad_num.to_owned(),
            })
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
    }

    let mut ocfg_tag = OracleConfig::new(&oracle_bin, "BigCounter", &ir_digest);
    ocfg_tag.cwd = Some(root.join("spec"));
    let mut client_tag = OracleClient::spawn(ocfg_tag).unwrap();
    let err_tag = client_tag
        .check::<_, _, WireResult<BigCounterWireState, WireUnitEnum>>(
            &BigCounterWireState {
                val: "0".to_owned(),
            },
            &WireUnitEnum {
                tag: "UnknownEvent".to_owned(),
            },
            &WireResult::Ok(BigCounterWireState {
                val: "1".to_owned(),
            }),
        )
        .unwrap_err();
    assert_eq!(err_tag.exit_code(), ExitCode::RuntimeOrIpcError);

    // Mock POSIX `sh` oracle returning out-of-range u64 / malformed JSON on check -> Exit 6
    let bad_resp_script = format!(
        "IFS= read -r _h; printf '%s\\n' '{{\"v\":1,\"id\":0,\"ok\":true,\"target\":\"BigCounter\",\"ir_digest\":\"{ir_digest}\"}}'; \
         IFS= read -r _r; printf '%s\\n' '{{\"v\":1,\"id\":1,\"valid\":true,\"expected\":{{\"ok\":{{\"val\":\"18446744073709551616\"}}}},\"expectedValid\":true,\"expectedPost\":true,\"actualValid\":true,\"post\":true}}'"
    );
    let mut ocfg_mock = OracleConfig::new("sh", "BigCounter", &ir_digest);
    ocfg_mock.args = vec!["-c".to_owned(), bad_resp_script];
    let mut client_mock = OracleClient::spawn(ocfg_mock).unwrap();
    let err_mock = client_mock
        .check::<_, _, WireResult<BigCounterWireState, WireUnitEnum>>(
            &BigCounterWireState {
                val: "0".to_owned(),
            },
            &WireUnitEnum {
                tag: "Inc".to_owned(),
            },
            &WireResult::Ok(BigCounterWireState {
                val: "1".to_owned(),
            }),
        )
        .and_then(|o| match o.expected {
            WireResult::Ok(s) => {
                parse_u64_str(&s.val).map_err(lean_bridge_runtime::oracle::OracleError::from)
            }
            WireResult::Err(_) => Ok(0),
        })
        .unwrap_err();
    assert_eq!(err_mock.exit_code(), ExitCode::RuntimeOrIpcError);
}

#[test]
fn acceptance_a09_determinism_and_mtime_preservation() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner());

    // Checked-in `examples/counter/` passes read-only `sync --check` & `gen-tests --check`.
    let checked_in_cfg = repo_root().join("examples/counter/lean-bridge.toml");
    assert_eq!(
        run_cli_status(&["sync", "--check", "--config"], &checked_in_cfg),
        0
    );
    assert_eq!(
        run_cli_status(&["gen-tests", "--check", "--config"], &checked_in_cfg),
        0
    );

    // Two independent regenerations produce identical SHA-256 across all 5 generated files.
    let tmp1 = TestTempDir::new("p1-7-a09-det-1");
    let tmp2 = TestTempDir::new("p1-7-a09-det-2");
    copy_counter_reference(tmp1.path());
    copy_counter_reference(tmp2.path());

    let gen_rels = [
        "spec/Generated/Counter.lean",
        "spec/Generated/Goals.lean",
        "spec/Generated/Audit.lean",
        "spec/Generated/Oracle.lean",
        "tests/lean_bridge_generated.rs",
    ];
    for root in [tmp1.path(), tmp2.path()] {
        for rel in gen_rels {
            fs::remove_file(root.join(rel)).unwrap();
        }
        let cfg = root.join("lean-bridge.toml");
        assert_eq!(run_cli_status(&["sync", "--config"], &cfg), 0);
        assert_eq!(run_cli_status(&["gen-tests", "--config"], &cfg), 0);
    }

    let hashes_1 = snapshot_hashes(tmp1.path(), &gen_rels);
    let hashes_2 = snapshot_hashes(tmp2.path(), &gen_rels);
    assert_eq!(
        hashes_1, hashes_2,
        "A09 non-deterministic generated outputs"
    );

    // Re-running `sync` and `gen-tests` with unchanged inputs preserves every generated file's mtime.
    let mtimes_before: BTreeMap<&str, SystemTime> = gen_rels
        .iter()
        .map(|rel| {
            (
                *rel,
                fs::metadata(tmp1.path().join(rel))
                    .unwrap()
                    .modified()
                    .unwrap(),
            )
        })
        .collect();
    mtime_sleep();
    let cfg1 = tmp1.path().join("lean-bridge.toml");
    assert_eq!(run_cli_status(&["sync", "--config"], &cfg1), 0);
    assert_eq!(run_cli_status(&["gen-tests", "--config"], &cfg1), 0);
    for (rel, before) in mtimes_before {
        let after = fs::metadata(tmp1.path().join(rel))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(after, before, "A09 mtime modified unnecessarily for {rel}");
    }
}

#[test]
fn acceptance_a10_extract_violations() {
    let _guard = SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let target_cache = TestTempDir::new("p1-7-a10-extract-target");
    let tmp = TestTempDir::new("p1-7-a10-extract");
    let root = tmp.path();
    copy_counter_reference(root);

    let cfg_path = root.join("lean-bridge.toml");
    let src_rs = root.join("src/counter.rs");
    let orig_rs = fs::read_to_string(&src_rs).unwrap();

    // 1. Private model type -> Exit 4
    fs::write(&src_rs, orig_rs.replace("pub struct State", "struct State")).unwrap();
    let (c_priv, j_priv, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c_priv, 4, "A10 private model expected Exit 4: {j_priv:#}");
    assert_eq!(j_priv["stages"]["config"], "failed");

    // 2. Unsupported reference parameter in transition -> Exit 4
    fs::write(
        &src_rs,
        orig_rs.replace("pub fn step(s: State,", "pub fn step(s: &State,"),
    )
    .unwrap();
    let (c_ref, j_ref, _) = run_verify_json(&cfg_path, target_cache.path());
    assert_eq!(c_ref, 4, "A10 ref param expected Exit 4: {j_ref:#}");
    assert_eq!(j_ref["stages"]["config"], "failed");
}
