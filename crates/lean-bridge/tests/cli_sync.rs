use lean_bridge_runtime::audit::{run_lake_audit, AuditVerdict, LakeAuditOutcome};
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

static SEQ: AtomicUsize = AtomicUsize::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let root = PathBuf::from("/Volumes/Storage/private/lean-rust-bridge-tmp");
        fs::create_dir_all(&root).unwrap();
        let dir = root.join(format!(
            "p1-3-cli-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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

const VAULT_RUST_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub core: Inner,
    pub UInt8: u8,
    pub extra_byte: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Inner {
    pub armed: bool,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Arm,
    Disarm,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Locked(u16),
    InnerErr(Inner),
}

/// @lean_bridge transition
pub fn apply_event(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Arm if s.core.armed => Err(Error::Locked(1)),
        Event::Arm => Ok(State {
            core: Inner { armed: true },
            UInt8: s.UInt8,
            extra_byte: s.extra_byte,
        }),
        Event::Disarm if s.core.armed => Ok(State {
            core: Inner { armed: false },
            UInt8: s.UInt8,
            extra_byte: s.extra_byte,
        }),
        Event::Disarm => Err(Error::InnerErr(s.core)),
    }
}
"#;

#[test]
fn cli_sync_counter_lifecycle_drift_safety_and_real_lean_audit() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let tmp = TempDir::new("counter");

    // Seed Cargo project + lean-bridge init
    fs::write(
        tmp.0.join("Cargo.toml"),
        "[package]\nname = \"counter-sync-test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/counter.rs\"\n",
    )
    .unwrap();
    fs::create_dir_all(tmp.0.join("src")).unwrap();
    fs::write(tmp.0.join("src/counter.rs"), COUNTER_RUST_SRC).unwrap();

    let init_out = Command::new(bin)
        .args(["init", "--lean-version", "4.34.1", "--dir"])
        .arg(&tmp.0)
        .output()
        .unwrap();
    assert_eq!(init_out.status.code(), Some(0));

    let cfg_path = tmp.0.join("lean-bridge.toml");
    // Before first sync, `sync --check` detects missing files -> Exit 1 and writes nothing.
    let pre_check = Command::new(bin)
        .args(["sync", "--check", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(pre_check.status.code(), Some(1));
    assert!(!tmp.0.join("spec/Generated").exists());

    // First `sync` -> Exit 0, creates Generated + starter Models/Proofs.
    let sync1 = Command::new(bin)
        .args(["sync", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        sync1.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&sync1.stderr)
    );
    assert!(tmp.0.join("spec/Generated/Counter.lean").is_file());
    assert!(tmp.0.join("spec/Generated/Goals.lean").is_file());
    assert!(tmp.0.join("spec/Generated/Audit.lean").is_file());
    assert!(tmp.0.join("spec/Models/Counter.lean").is_file());
    assert!(tmp.0.join("spec/Proofs/Counter.lean").is_file());

    // `sync --check` -> Exit 0.
    let check_ok = Command::new(bin)
        .args(["sync", "--check", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(check_ok.status.code(), Some(0));

    // Backdate mtime on generated file, edit Rust function body only (A05) -> `sync` skips rewrite (mtime unchanged).
    let gen_counter = tmp.0.join("spec/Generated/Counter.lean");
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    OpenOptions::new()
        .write(true)
        .open(&gen_counter)
        .unwrap()
        .set_modified(past)
        .unwrap();
    let mtime_before = fs::metadata(&gen_counter).unwrap().modified().unwrap();

    fs::write(
        tmp.0.join("src/counter.rs"),
        COUNTER_RUST_SRC.replace("s.count + 1", "s.count + 2"),
    )
    .unwrap();
    let sync_body_only = Command::new(bin)
        .args(["sync", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(sync_body_only.status.code(), Some(0));
    let mtime_after = fs::metadata(&gen_counter).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after);

    // Build + audit starter scaffolds in real Lean 4.34.1 -> compiles cleanly, fails Audit (Exit 2 via sorryAx).
    let spec_dir = tmp.0.join("spec");
    match run_lake_audit(&spec_dir, None) {
        LakeAuditOutcome::Audited(AuditVerdict::Failed(report)) => {
            assert_eq!(report.target, "Counter");
            assert!(!report.passed);
            assert!(report
                .symbols
                .iter()
                .any(|s| s.disallowed_axioms.iter().any(|ax| ax == "sorryAx")));
        }
        other => panic!("expected AuditVerdict::Failed with sorryAx, got {other:?}"),
    }

    // Complete hand-written Models/Counter.lean and Proofs/Counter.lean -> `sync --check` stays 0 & audit passes!
    let completed_models = r#"import Generated.Counter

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
  if c > 3 then false
  else
    match e with
    | .Inc =>
      if c < 3 then match r with | .ok t => t.count.toNat == c + 1 | .error _ => false
      else match r with | .error .Full => true | _ => false
    | .Dec =>
      if c > 0 then match r with | .ok t => t.count.toNat == c - 1 | .error _ => false
      else match r with | .error .Empty => true | _ => false

end Spec
"#;
    let completed_proofs = r#"import Generated.Goals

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
    fs::write(spec_dir.join("Models/Counter.lean"), completed_models).unwrap();
    fs::write(spec_dir.join("Proofs/Counter.lean"), completed_proofs).unwrap();

    // `sync --check` still passes and never overwrites user Models/Proofs!
    let check_after_user_edit = Command::new(bin)
        .args(["sync", "--check", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(check_after_user_edit.status.code(), Some(0));

    let audit_bin = spec_dir.join(".lake/build/bin/audit");
    match run_lake_audit(&spec_dir, Some(&audit_bin)) {
        LakeAuditOutcome::Audited(AuditVerdict::Passed(report)) => {
            assert_eq!(report.target, "Counter");
            assert!(report.passed);
        }
        other => panic!("expected AuditVerdict::Passed, got {other:?}"),
    }

    // Drift: hand-edit Generated file -> `sync --check` exits 1; user Models/Proofs stay untouched.
    let saved_gen = fs::read_to_string(&gen_counter).unwrap();
    fs::write(&gen_counter, format!("{saved_gen}-- drifted\n")).unwrap();
    let drifted = Command::new(bin)
        .args(["sync", "--check", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(drifted.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(spec_dir.join("Models/Counter.lean")).unwrap(),
        completed_models
    );
    assert_eq!(
        fs::read_to_string(spec_dir.join("Proofs/Counter.lean")).unwrap(),
        completed_proofs
    );

    // Extra managed file -> `sync --check` Exit 1; `sync` does NOT delete it & prints rm hint.
    let extra = spec_dir.join("Generated/OldTarget.lean");
    fs::write(
        &extra,
        "-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=0)\nnamespace Old\nend Old\n",
    )
    .unwrap();
    assert_eq!(
        Command::new(bin)
            .args(["sync", "--check", "--config"])
            .arg(&cfg_path)
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
    let sync_extra = Command::new(bin)
        .args(["sync", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(sync_extra.status.code(), Some(0));
    assert!(extra.exists());
    assert!(String::from_utf8_lossy(&sync_extra.stdout).contains("OldTarget.lean"));

    // Unmanaged collision (file without managed marker) -> Exit 4 in both `sync --check` and `sync`.
    fs::write(&gen_counter, "-- unmanaged file\n").unwrap();
    for check_args in [
        vec!["sync", "--check", "--config"],
        vec!["sync", "--config"],
    ] {
        let mut cmd = Command::new(bin);
        cmd.args(&check_args).arg(&cfg_path);
        let res = cmd.output().unwrap();
        assert_eq!(res.status.code(), Some(4), "args={check_args:?}");
    }
}

#[test]
fn cli_sync_non_counter_target_builds_and_audits_in_lean() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let tmp = TempDir::new("vault");

    fs::write(
        tmp.0.join("Cargo.toml"),
        "[package]\nname = \"vault-sync-test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/vault.rs\"\n",
    )
    .unwrap();
    fs::create_dir_all(tmp.0.join("src")).unwrap();
    fs::write(tmp.0.join("src/vault.rs"), VAULT_RUST_SRC).unwrap();

    assert_eq!(
        Command::new(bin)
            .args(["init", "--lean-version", "4.34.1", "--dir"])
            .arg(&tmp.0)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    let cfg_toml = r#"schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Vault"
source = "src/vault.rs"
module = "vault"
transition = "apply_event"
cases_file = "lean-bridge/cases.jsonl"

[generation.ranges]
"State.UInt8" = [0, 1]
"#;
    let cfg_path = tmp.0.join("lean-bridge.toml");
    fs::write(&cfg_path, cfg_toml).unwrap();

    // Update Lake roots for non-Counter target `Vault`.
    let spec_dir = tmp.0.join("spec");
    let lakefile = fs::read_to_string(spec_dir.join("lakefile.toml"))
        .unwrap()
        .replace("Counter", "Vault");
    fs::write(spec_dir.join("lakefile.toml"), lakefile).unwrap();

    let sync_out = Command::new(bin)
        .args(["sync", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        sync_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );

    // Starter scaffolds must compile cleanly and fail Audit (Exit 2 via sorryAx).
    match run_lake_audit(&spec_dir, None) {
        LakeAuditOutcome::Audited(AuditVerdict::Failed(report)) => {
            assert_eq!(report.target, "Vault");
            assert!(!report.passed);
        }
        other => panic!("expected AuditVerdict::Failed on Vault starter, got {other:?}"),
    }

    // Complete Vault model & proof -> must typecheck & pass Audit (Exit 0).
    let vault_models = r#"import Generated.Vault

namespace Spec

def initial : State :=
  { core := { armed := false }, UInt8 := 0, extra_byte := 1 }

def inv (s : State) : Bool :=
  s.UInt8 <= 1

def apply_event : Step
  | s, .Arm =>
    if s.core.armed then
      .error (.Locked 1)
    else
      .ok { s with core := { armed := true } }
  | s, .Disarm =>
    if s.core.armed then
      .ok { s with core := { armed := false } }
    else
      .error (.InnerErr s.core)

def post (_s : State) (e : Event) (r : Except Error State) : Bool :=
  match e, r with
  | .Arm, .ok t => t.core.armed
  | .Arm, .error (.Locked code) => code == 1
  | .Arm, .error _ => false
  | .Disarm, .ok t => !t.core.armed
  | .Disarm, .error (.InnerErr inner) => !inner.armed
  | .Disarm, .error _ => false

end Spec
"#;
    let vault_proofs = r#"import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨⟨armed⟩, u, eb⟩
  cases e <;> cases armed <;> simp [inv, validResult, apply_event, post] at hs ⊢ <;> try exact hs

end Spec
"#;
    fs::write(spec_dir.join("Models/Vault.lean"), vault_models).unwrap();
    fs::write(spec_dir.join("Proofs/Vault.lean"), vault_proofs).unwrap();

    let audit_bin = spec_dir.join(".lake/build/bin/audit");
    match run_lake_audit(&spec_dir, Some(&audit_bin)) {
        LakeAuditOutcome::Audited(AuditVerdict::Passed(report)) => {
            assert_eq!(report.target, "Vault");
            assert!(report.passed);
        }
        other => panic!("expected AuditVerdict::Passed on Vault, got {other:?}"),
    }
}
