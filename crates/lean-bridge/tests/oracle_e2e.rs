use lean_bridge_runtime::audit::{run_lake_audit, AuditVerdict, LakeAuditOutcome};
use lean_bridge_runtime::oracle::{ExitCode, OracleClient, OracleConfig, OracleError};
use lean_bridge_runtime::protocol::{
    WireEnum, WirePayloadEnum, WireResult, WireUnitEnum, MAX_LINE_BYTES,
};
use lean_bridge_runtime::strict_json::{u16_str, u32_str, u64_str, u8_str, StrictJsonError};
use lean_bridge_runtime::test_support::TestTempDir;
use lean_bridge_runtime::value::{
    CanonicalValue, ConformanceComparison, ConformanceFailureCode, ToCanonicalValue,
};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

static LEAN_BUILD_MUTEX: Mutex<()> = Mutex::new(());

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

const LEDGER_RUST_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Flags {
    pub active: bool,
    pub tag_id: u16,
    pub level: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub balance: u64,
    pub seq: u32,
    pub flags: Flags,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Touch,
    FailOverflow,
    FailCode,
    FailDetail,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Overflow,
    Code(u64),
    Detail(Flags),
}

/// @lean_bridge transition
pub fn apply_tx(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Touch => Ok(State {
            balance: s.balance,
            seq: s.seq,
            flags: Flags {
                active: !s.flags.active,
                tag_id: s.flags.tag_id,
                level: s.flags.level,
            },
        }),
        Event::FailOverflow => Err(Error::Overflow),
        Event::FailCode => Err(Error::Code(s.balance)),
        Event::FailDetail => Err(Error::Detail(s.flags)),
    }
}
"#;

fn extract_ir_digest(sync_stdout: &[u8]) -> String {
    let text = String::from_utf8_lossy(sync_stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with("ir_digest="))
        .expect("missing ir_digest= line in sync output");
    line.strip_prefix("ir_digest=").unwrap().trim().to_owned()
}

fn setup_synced_project(
    label: &str,
    crate_name: &str,
    src_rel: &str,
    src_content: &str,
    config_toml: &str,
    target_id: &str,
) -> (TestTempDir, PathBuf, String) {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let tmp = TestTempDir::new(label);

    fs::write(
        tmp.path().join("Cargo.toml"),
        format!(
            "[package]\nname = \"{crate_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"{src_rel}\"\n"
        ),
    )
    .unwrap();
    let src_path = tmp.path().join(src_rel);
    if let Some(parent) = src_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(src_path, src_content).unwrap();

    let init_out = Command::new(bin)
        .args(["init", "--lean-version", "4.34.1", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(init_out.status.code(), Some(0));

    let cfg_path = tmp.path().join("lean-bridge.toml");
    fs::write(&cfg_path, config_toml).unwrap();

    let spec_dir = tmp.path().join("spec");
    if target_id != "Counter" {
        let lakefile = fs::read_to_string(spec_dir.join("lakefile.toml"))
            .unwrap()
            .replace("Counter", target_id);
        fs::write(spec_dir.join("lakefile.toml"), lakefile).unwrap();
    }

    let sync_out = Command::new(bin)
        .args(["sync", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        sync_out.status.code(),
        Some(0),
        "sync stderr: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    let ir_digest = extract_ir_digest(&sync_out.stdout);
    assert!(spec_dir.join("Generated/Oracle.lean").is_file());
    (tmp, spec_dir, ir_digest)
}

fn build_audit_and_oracle(spec_dir: &Path, target_id: &str) -> PathBuf {
    let _guard = LEAN_BUILD_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let status = Command::new("lake")
        .args(["build", "audit", "oracle"])
        .current_dir(spec_dir)
        .status()
        .expect("invoke lake build audit oracle");
    assert!(status.success(), "lake build audit oracle failed");

    let audit_bin = spec_dir.join(".lake/build/bin/audit");
    match run_lake_audit(spec_dir, Some(&audit_bin)) {
        LakeAuditOutcome::Audited(AuditVerdict::Passed(report)) => {
            assert_eq!(report.target, target_id);
            assert!(report.passed);
        }
        other => panic!("expected AuditVerdict::Passed for {target_id}, got {other:?}"),
    }

    let oracle_bin = spec_dir.join(".lake/build/bin/oracle");
    assert!(
        oracle_bin.is_file(),
        "missing built oracle at {oracle_bin:?}"
    );

    // Warm macOS first-exec AMFI/dyld verification on the freshly linked Lean Mach-O binary;
    // with null stdin, oracle exits 0 immediately once `main` starts.
    let warm_status = Command::new(&oracle_bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("warm first oracle execution");
    assert!(
        warm_status.success(),
        "warm oracle execution failed: {warm_status}"
    );

    oracle_bin
}

#[test]
fn e2e_generated_counter_oracle_roundtrip_and_audit() {
    let cfg = r#"schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[generation.ranges]
"State.count" = [0, 3]
"#;
    let (_tmp, spec_dir, ir_digest) = setup_synced_project(
        "p1-4b-counter-e2e",
        "counter-e2e-test",
        "src/counter.rs",
        COUNTER_RUST_SRC,
        cfg,
        "Counter",
    );

    let models = r#"import Generated.Counter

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
    let proofs = r#"import Generated.Goals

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
    fs::write(spec_dir.join("Models/Counter.lean"), models).unwrap();
    fs::write(spec_dir.join("Proofs/Counter.lean"), proofs).unwrap();

    let oracle_bin = build_audit_and_oracle(&spec_dir, "Counter");

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct CounterState {
        #[serde(with = "u8_str")]
        count: u8,
    }
    impl ToCanonicalValue for CounterState {
        fn to_canonical_value(&self) -> CanonicalValue {
            let mut m = BTreeMap::new();
            m.insert("count".to_owned(), CanonicalValue::U8(self.count));
            CanonicalValue::Struct(m)
        }
    }

    let mut client = OracleClient::spawn(OracleConfig::new(&oracle_bin, "Counter", &ir_digest))
        .expect("spawn generated Counter oracle");
    assert!(client.validate(&CounterState { count: 0 }).unwrap());
    assert!(!client.validate(&CounterState { count: 4 }).unwrap());

    let (_, cmp_ok) = client
        .check_canonical(
            &CounterState { count: 2 },
            &WireUnitEnum {
                tag: "Inc".to_owned(),
            },
            &WireResult::<CounterState, WireUnitEnum>::Ok(CounterState { count: 3 }),
        )
        .unwrap();
    assert_eq!(cmp_ok, ConformanceComparison::Match);

    let (_, cmp_err) = client
        .check_canonical(
            &CounterState { count: 3 },
            &WireUnitEnum {
                tag: "Inc".to_owned(),
            },
            &WireResult::<CounterState, WireUnitEnum>::Ok(CounterState { count: 0 }),
        )
        .unwrap();
    assert_eq!(
        cmp_err.failure_code(),
        Some(ConformanceFailureCode::ResultTagMismatch)
    );
    client.shutdown().unwrap();
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WireFlags {
    active: bool,
    #[serde(with = "u16_str")]
    tag_id: u16,
    #[serde(with = "u8_str")]
    level: u8,
}

impl ToCanonicalValue for WireFlags {
    fn to_canonical_value(&self) -> CanonicalValue {
        let mut m = BTreeMap::new();
        m.insert("active".to_owned(), CanonicalValue::Bool(self.active));
        m.insert("tag_id".to_owned(), CanonicalValue::U16(self.tag_id));
        m.insert("level".to_owned(), CanonicalValue::U8(self.level));
        CanonicalValue::Struct(m)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WireLedgerState {
    #[serde(with = "u64_str")]
    balance: u64,
    #[serde(with = "u32_str")]
    seq: u32,
    flags: WireFlags,
}

impl ToCanonicalValue for WireLedgerState {
    fn to_canonical_value(&self) -> CanonicalValue {
        let mut m = BTreeMap::new();
        m.insert("balance".to_owned(), CanonicalValue::U64(self.balance));
        m.insert("seq".to_owned(), CanonicalValue::U32(self.seq));
        m.insert("flags".to_owned(), self.flags.to_canonical_value());
        CanonicalValue::Struct(m)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum WireLedgerError {
    PayloadU64(#[serde(with = "u64_str_enum")] WirePayloadEnum<u64>),
    PayloadFlags(WirePayloadEnum<WireFlags>),
    Unit(WireUnitEnum),
}

mod u64_str_enum {
    use lean_bridge_runtime::protocol::WirePayloadEnum;
    use lean_bridge_runtime::strict_json::u64_str;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Helper {
        tag: String,
        #[serde(with = "u64_str")]
        value: u64,
    }

    pub fn serialize<S: Serializer>(
        v: &WirePayloadEnum<u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Helper {
            tag: v.tag.clone(),
            value: v.value,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<WirePayloadEnum<u64>, D::Error> {
        let h = Helper::deserialize(deserializer)?;
        Ok(WirePayloadEnum {
            tag: h.tag,
            value: h.value,
        })
    }
}

impl ToCanonicalValue for WireLedgerError {
    fn to_canonical_value(&self) -> CanonicalValue {
        match self {
            Self::PayloadU64(v) => v.to_canonical_value(),
            Self::PayloadFlags(v) => v.to_canonical_value(),
            Self::Unit(v) => v.to_canonical_value(),
        }
    }
}

struct DuplicateKeyStateWrapper<'a>(&'a WireLedgerState);

impl Serialize for DuplicateKeyStateWrapper<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(4))?;
        map.serialize_entry("balance", &self.0.balance.to_string())?;
        map.serialize_entry("seq", &self.0.seq.to_string())?;
        map.serialize_entry("flags", &self.0.flags)?;
        // Intentional duplicate nested key inside `state`
        map.serialize_entry("seq", &"0".to_owned())?;
        map.end()
    }
}

fn run_raw_oracle(oracle_bin: &Path, input: impl AsRef<[u8]>) -> (Option<i32>, String, String) {
    let mut child = Command::new(oracle_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn raw oracle");
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(input.as_ref()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn e2e_ledger_u64_a06_boundaries_and_strict_protocol_rejections() {
    let cfg = r#"schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Ledger"
source = "src/ledger.rs"
module = "ledger"
transition = "apply_tx"
cases_file = "lean-bridge/cases.jsonl"
"#;
    let (_tmp, spec_dir, ir_digest) = setup_synced_project(
        "p1-4b-ledger-e2e",
        "ledger-e2e-test",
        "src/ledger.rs",
        LEDGER_RUST_SRC,
        cfg,
        "Ledger",
    );

    let models = r#"import Generated.Ledger

namespace Spec

def initial : State :=
  { balance := 0, seq := 0, flags := { active := false, tag_id := 0, level := 0 } }

def inv (s : State) : Bool :=
  s.seq != 13

def apply_tx : Step
  | s, .Touch => .ok { s with flags := { s.flags with active := !s.flags.active } }
  | _s, .FailOverflow => .error .Overflow
  | s, .FailCode => .error (.Code s.balance)
  | s, .FailDetail => .error (.Detail s.flags)

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  match e with
  | .Touch =>
    match r with
    | .ok t =>
      t.balance == s.balance &&
      t.seq == s.seq &&
      t.flags.active == !s.flags.active &&
      t.flags.tag_id == s.flags.tag_id &&
      t.flags.level == s.flags.level
    | .error _ => false
  | .FailOverflow =>
    match r with
    | .error .Overflow => true
    | _ => false
  | .FailCode =>
    match r with
    | .error (.Code v) => v == s.balance
    | _ => false
  | .FailDetail =>
    match r with
    | .error (.Detail f) =>
      f.active == s.flags.active &&
      f.tag_id == s.flags.tag_id &&
      f.level == s.flags.level
    | _ => false

end Spec
"#;
    let proofs = r#"import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨b, seq, ⟨act, tid, lvl⟩⟩
  cases e <;> simp [inv, validResult, apply_tx, post] at hs ⊢ <;> try exact hs

end Spec
"#;
    fs::write(spec_dir.join("Models/Ledger.lean"), models).unwrap();
    fs::write(spec_dir.join("Proofs/Ledger.lean"), proofs).unwrap();

    let oracle_bin = build_audit_and_oracle(&spec_dir, "Ledger");

    // 1. Bidirectional A06 boundary roundtrips via OracleClient
    let mut client =
        OracleClient::spawn(OracleConfig::new(&oracle_bin, "Ledger", &ir_digest)).unwrap();
    let boundaries = [
        0u64,
        (1u64 << 53) - 1,
        1u64 << 53,
        (1u64 << 53) + 1,
        u64::MAX,
    ];
    for (idx, &balance) in boundaries.iter().enumerate() {
        let active = idx % 2 == 0;
        let state = WireLedgerState {
            balance,
            seq: if idx == 0 { 0 } else { u32::MAX },
            flags: WireFlags {
                active,
                tag_id: if idx == 0 { 0 } else { u16::MAX },
                level: if idx == 0 { 0 } else { u8::MAX },
            },
        };
        assert!(client.validate(&state).unwrap());

        let expected_ok = WireLedgerState {
            balance: state.balance,
            seq: state.seq,
            flags: WireFlags {
                active: !state.flags.active,
                tag_id: state.flags.tag_id,
                level: state.flags.level,
            },
        };
        let (_, cmp_touch) = client
            .check_canonical(
                &state,
                &WireUnitEnum {
                    tag: "Touch".to_owned(),
                },
                &WireResult::<WireLedgerState, WireLedgerError>::Ok(expected_ok),
            )
            .unwrap();
        assert!(cmp_touch.is_match());

        let (_, cmp_code) = client
            .check_canonical(
                &state,
                &WireUnitEnum {
                    tag: "FailCode".to_owned(),
                },
                &WireResult::<WireLedgerState, WireLedgerError>::Err(WireLedgerError::PayloadU64(
                    WirePayloadEnum {
                        tag: "Code".to_owned(),
                        value: balance,
                    },
                )),
            )
            .unwrap();
        assert!(cmp_code.is_match());
    }

    let max_state = WireLedgerState {
        balance: u64::MAX,
        seq: u32::MAX,
        flags: WireFlags {
            active: true,
            tag_id: u16::MAX,
            level: u8::MAX,
        },
    };
    let (_, cmp_overflow) = client
        .check_canonical(
            &max_state,
            &WireUnitEnum {
                tag: "FailOverflow".to_owned(),
            },
            &WireResult::<WireLedgerState, WireLedgerError>::Err(WireLedgerError::Unit(
                WireUnitEnum {
                    tag: "Overflow".to_owned(),
                },
            )),
        )
        .unwrap();
    assert!(cmp_overflow.is_match());

    let (_, cmp_detail) = client
        .check_canonical(
            &max_state,
            &WireUnitEnum {
                tag: "FailDetail".to_owned(),
            },
            &WireResult::<WireLedgerState, WireLedgerError>::Err(WireLedgerError::PayloadFlags(
                WirePayloadEnum {
                    tag: "Detail".to_owned(),
                    value: max_state.flags.clone(),
                },
            )),
        )
        .unwrap();
    assert!(cmp_detail.is_match());
    client.shutdown().unwrap();

    // 2. OracleClient-level Exit 6 cases
    // 2a. Target and digest mismatches -> OracleError::Handshake (Exit 6)
    let bad_target = OracleClient::spawn(OracleConfig::new(&oracle_bin, "Other", &ir_digest))
        .err()
        .expect("target mismatch must fail");
    assert_eq!(bad_target.exit_code(), ExitCode::RuntimeOrIpcError);
    assert!(matches!(bad_target, OracleError::Handshake { .. }));

    let bad_digest = OracleClient::spawn(OracleConfig::new(&oracle_bin, "Ledger", "0".repeat(64)))
        .err()
        .expect("ir_digest mismatch must fail");
    assert_eq!(bad_digest.exit_code(), ExitCode::RuntimeOrIpcError);
    assert!(matches!(bad_digest, OracleError::Handshake { .. }));

    // 2b. Invalid state on check -> InvalidStateOnCheck (Exit 6)
    {
        let mut c =
            OracleClient::spawn(OracleConfig::new(&oracle_bin, "Ledger", &ir_digest)).unwrap();
        let invalid_state = WireLedgerState {
            balance: 1,
            seq: 13,
            flags: max_state.flags.clone(),
        };
        assert!(!c.validate(&invalid_state).unwrap());
        let err = c
            .check(
                &invalid_state,
                &WireUnitEnum {
                    tag: "FailOverflow".to_owned(),
                },
                &WireResult::<WireLedgerState, WireLedgerError>::Err(WireLedgerError::Unit(
                    WireUnitEnum {
                        tag: "Overflow".to_owned(),
                    },
                )),
            )
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
        assert!(matches!(err, OracleError::InvalidStateOnCheck));
    }

    // 2c. Nested duplicate key sent via OracleClient -> Exit 6
    {
        let mut c =
            OracleClient::spawn(OracleConfig::new(&oracle_bin, "Ledger", &ir_digest)).unwrap();
        let err = c
            .validate(&DuplicateKeyStateWrapper(&max_state))
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
    }

    // 2d. Malformed wire values through OracleClient -> Exit 6
    let bad_values: Vec<serde_json::Value> = vec![
        serde_json::json!({"balance":"01","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"00","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"+1","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"-1","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":1,"seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"18446744073709551616","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"0","seq":"4294967296","flags":{"active":false,"tag_id":"0","level":"0"}}),
        serde_json::json!({"balance":"0","seq":"0","flags":{"active":false,"tag_id":"65536","level":"0"}}),
        serde_json::json!({"balance":"0","seq":"0","flags":{"active":false,"tag_id":"0","level":"256"}}),
        serde_json::json!({"balance":"0","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"},"extra":"x"}),
        serde_json::json!({"balance":"0","seq":"0"}),
    ];
    for bad_state in bad_values {
        let mut c =
            OracleClient::spawn(OracleConfig::new(&oracle_bin, "Ledger", &ir_digest)).unwrap();
        let err = c.validate(&bad_state).unwrap_err();
        assert_eq!(
            err.exit_code(),
            ExitCode::RuntimeOrIpcError,
            "expected Exit 6 for bad state {bad_state}"
        );
    }

    // Malformed event & actual envelopes on check via OracleClient -> Exit 6
    let check_bad_pairs: Vec<(serde_json::Value, serde_json::Value)> = vec![
        (
            serde_json::to_value(WireEnum::unit("Nope")).unwrap(),
            serde_json::json!({"err":{"tag":"Overflow"}}),
        ),
        (
            serde_json::json!({"tag":"Touch","value":null}),
            serde_json::json!({"err":{"tag":"Overflow"}}),
        ),
        (
            serde_json::to_value(WireEnum::unit("Touch")).unwrap(),
            serde_json::json!({"err":{"tag":"Overflow","value":null}}),
        ),
        (
            serde_json::to_value(WireEnum::unit("FailCode")).unwrap(),
            serde_json::json!({"err":{"tag":"Code"}}),
        ),
        (
            serde_json::to_value(WireEnum::unit("FailOverflow")).unwrap(),
            serde_json::json!({"ok": max_state, "err":{"tag":"Overflow"}}),
        ),
        (
            serde_json::to_value(WireEnum::unit("FailOverflow")).unwrap(),
            serde_json::json!({}),
        ),
    ];
    for (ev, act) in check_bad_pairs {
        let mut c =
            OracleClient::spawn(OracleConfig::new(&oracle_bin, "Ledger", &ir_digest)).unwrap();
        let err = c
            .check::<_, _, serde_json::Value>(&max_state, &ev, &act)
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
    }

    // 3. Raw stdin protocol violations against built oracle binary -> exit 1, empty stdout, stderr populated
    let ok_handshake =
        format!(r#"{{"v":1,"id":0,"op":"handshake","target":"Ledger","ir_digest":"{ir_digest}"}}"#);
    let over_limit_line = format!("{ok_handshake}\n{}\n", "a".repeat(MAX_LINE_BYTES + 8));
    let too_deep = format!("{}{}{}", "{".repeat(129), "\"a\":0", "}".repeat(129));
    let raw_bad_inputs = [
        format!(r#"{{"v":1,"id":0,"op":"handshake","target":"Ledger","ir_digest":"{ir_digest}","target":"Ledger"}}"#) + "\n",
        format!(r#"{{"v":1,"id":0,"op":"handshake","target":"Ledger","\u0074arget":"Ledger","ir_digest":"{ir_digest}"}}"#) + "\n",
        format!(r#"{{"v":1,"id":1,"op":"handshake","target":"Ledger","ir_digest":"{ir_digest}"}}"#) + "\n",
        r#"{"v":1,"id":1,"op":"validate","state":{"balance":"0","seq":"0","flags":{"active":false,"tag_id":"0","level":"0"}}}"#.to_owned() + "\n",
        format!("{ok_handshake}\n{ok_handshake}\n"),
        format!("{ok_handshake}\n{{\"v\":1,\"id\":0,\"op\":\"validate\",\"state\":{{\"balance\":\"0\",\"seq\":\"0\",\"flags\":{{\"active\":false,\"tag_id\":\"0\",\"level\":\"0\"}}}}}}\n"),
        format!("{ok_handshake}\n\n"),
        format!("{ok_handshake}\n   \n"),
        format!("{ok_handshake}\n{{\"v\":1,\"id\":1,\"op\":\"validate\",\"state\":{{\"balance\":\"0\",\"seq\":\"0\",\"flags\":{{\"active\":false,\"tag_id\":\"0\",\"level\":\"0\"}}}}}} trailing\n"),
        format!("{ok_handshake}\n{too_deep}\n"),
        over_limit_line,
    ];
    for (idx, raw) in raw_bad_inputs.iter().enumerate() {
        let (code, stdout, stderr) = run_raw_oracle(&oracle_bin, raw);
        assert_eq!(
            code,
            Some(1),
            "case {idx} should fail with exit 1; stdout={stdout}, stderr={stderr}"
        );
        if idx >= 4 {
            // After initial handshake line succeeded, only the single handshake response should appear
            assert_eq!(
                stdout.lines().count(),
                1,
                "case {idx} emitted extra stdout: {stdout}"
            );
        } else {
            assert!(
                stdout.is_empty(),
                "case {idx} must emit empty stdout on malformed handshake, got: {stdout}"
            );
        }
        assert!(
            !stderr.is_empty(),
            "case {idx} must log diagnostic to stderr"
        );
    }

    // Confirm WireEnum preserves null when tested alongside strict parsing in oracle E2E context
    assert!(matches!(
        lean_bridge_runtime::strict_json::parse_strict::<WireEnum>(
            r#"{"tag":"Overflow","value":null}"#
        )
        .unwrap()
        .expect_unit(),
        Err(StrictJsonError::Schema(_))
    ));
}

#[test]
fn e2e_signed_and_nested_options_verify_and_reject_invalid_wire_values() {
    let _guard = LEAN_BUILD_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cfg = r#"schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[verification]
proptest_cases = 64
seed = 42
"#;
    let source = r#"/// @lean_bridge model
#[derive(Debug, Clone)]
pub struct State {
    pub small: i8,
    pub medium: i16,
    pub large: i32,
    pub big: i64,
    pub nested: ::core::option::Option<Option<Detail>>,
    pub raw: Option<u64>,
}

/// @lean_bridge model
#[derive(Debug, Clone)]
pub struct Detail {
    pub signed: i64,
}

/// @lean_bridge model
#[derive(Debug, Clone)]
pub enum Event { Stay, Reject }

/// @lean_bridge model
#[derive(Debug, Clone)]
pub enum Error { Code(Option<i64>) }

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Stay => Ok(s),
        Event::Reject => Err(Error::Code(Some(s.big))),
    }
}
"#;
    let (tmp, spec_dir, ir_digest) = setup_synced_project(
        "signed-option-e2e",
        "signed-option-e2e",
        "src/counter.rs",
        source,
        cfg,
        "Counter",
    );

    let models = r#"import Generated.Counter

namespace Spec

def initial : State :=
  { small := 0, medium := 0, large := 0, big := 0, nested := none, raw := none }

def inv (_ : State) : Bool := true

def step : Step
  | s, .Stay => .ok s
  | s, .Reject => .error (.Code (some s.big))

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  match e, r with
  | .Stay, .ok t => decide (t = s)
  | .Reject, .error (.Code code) => decide (code = some s.big)
  | _, _ => false

end Spec
"#;
    let proofs = r#"import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e _hs
  cases e <;> simp [step, inv, validResult, post]

end Spec
"#;
    fs::write(spec_dir.join("Models/Counter.lean"), models).unwrap();
    fs::write(spec_dir.join("Proofs/Counter.lean"), proofs).unwrap();

    let runtime = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("lean-bridge-runtime");
    fs::write(
        tmp.path().join("Cargo.toml"),
        format!(
            r#"[package]
name = "signed-option-e2e"
version = "0.1.0"
edition = "2021"

[workspace]

[dev-dependencies]
lean-bridge-runtime = {{ path = {runtime:?} }}
proptest = "1"
serde = {{ version = "1", features = ["derive"] }}
"#
        ),
    )
    .unwrap();
    fs::write(tmp.path().join("src/lib.rs"), "pub mod counter;\n").unwrap();
    let cfg_path = tmp.path().join("lean-bridge.toml");
    let fixture_min = serde_json::json!({
        "small": "-128", "medium": "-32768", "large": "-2147483648", "big": "-9223372036854775808",
        "nested": {"tag": "Some", "value": {"tag": "None"}}, "raw": {"tag": "None"}
    });
    let fixture_max = serde_json::json!({
        "small": "127", "medium": "32767", "large": "2147483647", "big": "9223372036854775807",
        "nested": {"tag": "Some", "value": {"tag": "Some", "value": {"signed": "-1"}}},
        "raw": {"tag": "Some", "value": "18446744073709551615"}
    });
    let stay = serde_json::json!({
        "name": "stay_min", "state": fixture_min, "event": {"tag": "Stay"}, "expected": {"ok": fixture_min}
    });
    let stay_max = serde_json::json!({
        "name": "stay_max", "state": fixture_max, "event": {"tag": "Stay"}, "expected": {"ok": fixture_max}
    });
    let reject = serde_json::json!({
        "name": "reject_max", "state": fixture_max, "event": {"tag": "Reject"},
        "expected": {"err": {"tag": "Code", "value": {"tag": "Some", "value": fixture_max["big"]}}}
    });
    fs::create_dir_all(tmp.path().join("lean-bridge")).unwrap();
    fs::write(
        tmp.path().join("lean-bridge/cases.jsonl"),
        format!("{stay}\n{stay_max}\n{reject}\n"),
    )
    .unwrap();

    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );
    let bin = env!("CARGO_BIN_EXE_lean-bridge");
    let generated = Command::new(bin)
        .args(["gen-tests", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert!(generated.status.success(), "{generated:?}");
    let verified = Command::new(bin)
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        verified.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&verified.stdout),
        String::from_utf8_lossy(&verified.stderr),
    );

    let oracle_bin = spec_dir.join(".lake/build/bin/oracle");
    let handshake = serde_json::json!({
        "v": 1, "id": 0, "op": "handshake", "target": "Counter", "ir_digest": ir_digest
    });
    for (field, bad) in [
        ("big", serde_json::json!("9223372036854775808")),
        ("big", serde_json::json!("-9223372036854775809")),
        ("big", serde_json::json!("-0")),
        ("big", serde_json::json!("+1")),
        ("big", serde_json::json!("00")),
        ("big", serde_json::json!(0)),
        ("nested", serde_json::json!({"tag": "Some"})),
        ("nested", serde_json::json!({"tag": "Some", "value": null})),
        ("nested", serde_json::json!({"tag": "None", "value": null})),
    ] {
        let mut state = fixture_min.clone();
        state[field] = bad;
        let request = serde_json::json!({"v": 1, "id": 1, "op": "validate", "state": state});
        let (code, stdout, stderr) =
            run_raw_oracle(&oracle_bin, &format!("{handshake}\n{request}\n"));
        assert_eq!(code, Some(1), "{request}: {stdout}\n{stderr}");
        assert_eq!(stdout.lines().count(), 1, "{stdout}\n{stderr}");
        assert!(stderr.contains("oracle protocol error"), "{stderr}");
    }

    let mut positional_record = fixture_max.clone();
    positional_record["nested"]["value"]["value"] = serde_json::json!(["-1"]);
    let request = serde_json::json!({
        "v": 1, "id": 1, "op": "validate", "state": positional_record
    });
    let (code, stdout, stderr) = run_raw_oracle(&oracle_bin, &format!("{handshake}\n{request}\n"));
    assert_eq!(code, Some(1), "{request}: {stdout}\n{stderr}");

    let malformed = serde_json::json!({
        "name": "positional_nested_record", "state": positional_record,
        "event": {"tag": "Stay"}, "expected": {"ok": positional_record}
    });
    fs::write(
        tmp.path().join("lean-bridge/cases.jsonl"),
        format!("{malformed}\n{reject}\n"),
    )
    .unwrap();
    let rejected = Command::new(bin)
        .args(["verify", "--format", "json", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        rejected.status.code(),
        Some(4),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr),
    );
}

#[test]
fn e2e_bounded_collections_verify_and_reject_oversize_payloads() {
    let _guard = LEAN_BUILD_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
    let config = r#"schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[generation.max_lengths]
"State.notes" = 2
"State.notes.item.some" = 4
"Event::Rename" = 4

[verification]
mode = "auto"
proptest_cases = 64
seed = 42
"#;
    let source = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub notes: Vec<Option<String>>,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Stay,
    Rename(String),
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error { Never }

/// @lean_bridge transition
pub fn step(s: State, event: Event) -> Result<State, Error> {
    match event {
        Event::Stay => Ok(s),
        Event::Rename(name) => Ok(State { notes: vec![Some(name)] }),
    }
}
"#;
    let (tmp, spec, ir_digest) = setup_synced_project(
        "collection-e2e",
        "collection-e2e",
        "src/counter.rs",
        source,
        config,
        "Counter",
    );
    let root = tmp.path();
    let runtime_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("lean-bridge-runtime");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "collection-e2e"
version = "0.1.0"
edition = "2021"

[workspace]

[dev-dependencies]
lean-bridge-runtime = {{ path = {runtime_path:?} }}
proptest = "1"
serde = {{ version = "1", features = ["derive"] }}
"#
        ),
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod counter;\n").unwrap();
    fs::write(
        spec.join("Models/Counter.lean"),
        r#"import Generated.Counter
namespace Spec
def initial : State := ⟨[]⟩
def inv (_ : State) : Bool := true
def step : Step
  | s, .Stay => .ok s
  | _, .Rename name => .ok ⟨[some name]⟩
def post (_ : State) (_ : Event) (_ : Except Error State) : Bool := true
end Spec
"#,
    )
    .unwrap();
    fs::write(
        spec.join("Proofs/Counter.lean"),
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
    fs::create_dir_all(root.join("lean-bridge")).unwrap();
    fs::write(root.join("lean-bridge/cases.jsonl"), r#"{"name":"empty","state":{"notes":[]},"event":{"tag":"Stay"},"expected":{"ok":{"notes":[]}}}
{"name":"max","state":{"notes":[{"tag":"None"},{"tag":"Some","value":"éé"}]},"event":{"tag":"Rename","value":"🦀"},"expected":{"ok":{"notes":[{"tag":"Some","value":"🦀"}]}}}
"#).unwrap();
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
            .args(args)
            .arg("--config")
            .arg(root.join("lean-bridge.toml"))
            .env("CARGO_TARGET_DIR", root.join("build"))
            .output()
            .unwrap()
    };
    let generated = cli(&["gen-tests"]);
    assert!(generated.status.success(), "{generated:?}");
    let verified = cli(&["verify", "--format", "json"]);
    assert_eq!(
        verified.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&verified.stdout),
        String::from_utf8_lossy(&verified.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(
        report["conformance"]["coverage"]["domain_scope"]["effective_mode"],
        "random"
    );

    let oracle = spec.join(".lake/build/bin/oracle");
    let handshake = serde_json::json!({
        "v": 1, "id": 0, "op": "handshake", "target": "Counter", "ir_digest": ir_digest,
    });
    for (notes, reason) in [
        (
            serde_json::json!([{"tag":"None"}, {"tag":"None"}, {"tag":"None"}]),
            "array exceeds 2 elements",
        ),
        (
            serde_json::json!([{"tag":"Some", "value":"ééa"}]),
            "string exceeds 4 UTF-8 bytes",
        ),
    ] {
        let request = serde_json::json!({"v":1,"id":1,"op":"validate","state":{"notes":notes}});
        let (code, stdout, stderr) = run_raw_oracle(&oracle, &format!("{handshake}\n{request}\n"));
        assert_eq!(code, Some(1), "{request}: {stdout}\n{stderr}");
        assert_eq!(stdout.lines().count(), 1, "{stdout}\n{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
    }
    let malformed =
        r#"{"v":1,"id":1,"op":"validate","state":{"notes":[{"tag":"Some","value":"\ud800"}]}}"#;
    let (code, stdout, stderr) = run_raw_oracle(&oracle, &format!("{handshake}\n{malformed}\n"));
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    assert!(stderr.contains("unpaired high surrogate"), "{stderr}");
    let mut invalid_utf8 = format!("{handshake}\n").into_bytes();
    let raw = malformed.replace(r"\ud800", "INVALID_BYTE");
    let (before, after) = raw.split_once("INVALID_BYTE").unwrap();
    invalid_utf8.extend_from_slice(before.as_bytes());
    invalid_utf8.push(0xff);
    invalid_utf8.extend_from_slice(after.as_bytes());
    invalid_utf8.push(b'\n');
    let (code, stdout, stderr) = run_raw_oracle(&oracle, invalid_utf8);
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}\n{stderr}");
    assert!(stderr.contains("invalid UTF-8"), "{stderr}");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let model_path = spec.join("Models/Counter.lean");
    let oversize_model = fs::read_to_string(&model_path)
        .unwrap()
        .replace("⟨[some name]⟩", "⟨[some (name ++ \"abcde\")]⟩");
    fs::write(&model_path, oversize_model).unwrap();
    let built = Command::new("lake")
        .args(["build", "audit", "oracle"])
        .current_dir(&spec)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stdout)
    );
    let request = serde_json::json!({
        "v": 1,
        "id": 1,
        "op": "check",
        "state": {"notes":[]},
        "event": {"tag":"Rename", "value":"a"},
        "actual": {"ok":{"notes":[]}},
    });
    let (code, stdout, stderr) = run_raw_oracle(&oracle, format!("{handshake}\n{request}\n"));
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}\n{stderr}");
    assert!(stderr.contains("string exceeds 4 UTF-8 bytes"), "{stderr}");
}
