mod common;

use common::{
    ensure_lean_binaries, spawn_counter_oracle, to_wire_event, to_wire_result, to_wire_state,
    TempSpecDir, WireCounterResult, IR_DIGEST,
};
use counter_poc::{
    step, step_always_full, step_identity_ok, step_swapped_empty, step_wrap_mod4, Event, State,
};
use lean_bridge_runtime::audit::{run_lake_audit, AuditVerdict, LakeAuditOutcome};
use lean_bridge_runtime::oracle::{ExitCode, OracleClient, OracleConfig, OracleError};
use proptest::prelude::*;
use proptest::test_runner::{
    Config as ProptestConfig, FileFailurePersistence, TestCaseError, TestRunner,
};
use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn event_strategy() -> impl Strategy<Value = Event> {
    prop_oneof![Just(Event::Inc), Just(Event::Dec)]
}

fn state_strategy() -> impl Strategy<Value = State> {
    prop_oneof![
        3 => (0u8..=3u8).prop_map(|count| State { count }),
        1 => prop_oneof![Just(0u8), Just(1u8), Just(3u8), Just(4u8), Just(255u8)]
            .prop_map(|count| State { count }),
        1 => any::<u8>().prop_map(|count| State { count }),
    ]
}

type StepFn = fn(State, Event) -> Result<State, counter_poc::Error>;

fn evaluate_step(
    oracle: &mut OracleClient,
    s: &State,
    e: &Event,
    step_fn: StepFn,
) -> Result<bool, OracleError> {
    let ws = to_wire_state(s);
    if !oracle.validate(&ws)? {
        return Ok(true); // rejected invalid state
    }
    let we = to_wire_event(e);
    let actual_rust = step_fn(s.clone(), e.clone());
    let actual_wire = to_wire_result(&actual_rust);
    let outcome = oracle.check(&ws, &we, &actual_wire)?;
    let matches = outcome.expected == actual_wire && outcome.actual_valid && outcome.post;
    Ok(matches)
}

#[test]
fn single_roundtrip_counter() {
    let mut oracle = spawn_counter_oracle();
    let s = State { count: 0 };
    let e = Event::Inc;
    assert!(oracle.validate(&to_wire_state(&s)).unwrap());
    let actual = to_wire_result(&step(s.clone(), e.clone()));
    let outcome: lean_bridge_runtime::oracle::CheckOutcome<WireCounterResult> = oracle
        .check(&to_wire_state(&s), &to_wire_event(&e), &actual)
        .unwrap();
    assert_eq!(outcome.expected, actual);
    assert!(outcome.actual_valid);
    assert!(outcome.post);
    oracle.shutdown().unwrap();
}

#[test]
fn exhaustive_8_inputs_and_4_fault_mutations() {
    let mut oracle = spawn_counter_oracle();
    let all_inputs: Vec<(State, Event)> = (0u8..=3u8)
        .flat_map(|c| {
            [Event::Inc, Event::Dec]
                .into_iter()
                .map(move |e| (State { count: c }, e))
        })
        .collect();
    assert_eq!(all_inputs.len(), 8);

    // Healthy implementation: 0 mismatches
    let healthy_mismatches = all_inputs
        .iter()
        .filter(|(s, e)| !evaluate_step(&mut oracle, s, e, step).unwrap())
        .count();
    assert_eq!(healthy_mismatches, 0);

    // SPEC.md §3 fault mutation mismatch table: 7, 6, 1, 2
    let cases: [(&str, StepFn, usize); 4] = [
        ("step_always_full", step_always_full, 7),
        ("step_identity_ok", step_identity_ok, 6),
        ("step_swapped_empty", step_swapped_empty, 1),
        ("step_wrap_mod4", step_wrap_mod4, 2),
    ];

    for (name, f, expected_mismatches) in cases {
        let mismatches = all_inputs
            .iter()
            .filter(|(s, e)| !evaluate_step(&mut oracle, s, e, f).unwrap())
            .count();
        assert_eq!(
            mismatches, expected_mismatches,
            "unexpected mismatch count for {name}"
        );
    }
    oracle.shutdown().unwrap();
}

#[test]
fn proptest_1000_valid_cases_against_real_lean_oracle() {
    let oracle = RefCell::new(spawn_counter_oracle());
    let valid_count = RefCell::new(0usize);
    let fatal_ipc: RefCell<Option<OracleError>> = RefCell::new(None);

    let cfg = ProptestConfig {
        cases: 1000,
        max_local_rejects: 10_000,
        max_global_rejects: 10_000,
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(cfg);

    let result = runner.run(&(state_strategy(), event_strategy()), |(s, e)| {
        // Never shrink or call oracle again once a fatal IPC error occurred.
        if fatal_ipc.borrow().is_some() {
            return Ok(());
        }
        let mut client = oracle.borrow_mut();
        let ws = to_wire_state(&s);
        match client.validate(&ws) {
            Ok(false) => return Err(TestCaseError::reject("inv false")),
            Ok(true) => {}
            Err(err) => {
                *fatal_ipc.borrow_mut() = Some(err);
                return Err(TestCaseError::fail("oracle IPC error"));
            }
        }
        *valid_count.borrow_mut() += 1;
        let we = to_wire_event(&e);
        let actual = to_wire_result(&step(s, e));
        match client.check(&ws, &we, &actual) {
            Ok(out) => {
                if out.expected == actual && out.actual_valid && out.post {
                    Ok(())
                } else {
                    Err(TestCaseError::fail("conformance mismatch"))
                }
            }
            Err(err) => {
                *fatal_ipc.borrow_mut() = Some(err);
                Err(TestCaseError::fail("oracle IPC error"))
            }
        }
    });

    assert!(fatal_ipc.into_inner().is_none());
    assert!(result.is_ok(), "proptest failed: {result:?}");
    assert_eq!(valid_count.into_inner(), 1000);
    oracle.into_inner().shutdown().unwrap();
}

#[test]
fn proptest_shrinks_fault_preserving_validity() {
    let oracle = RefCell::new(spawn_counter_oracle());
    let cfg = ProptestConfig {
        cases: 200,
        max_local_rejects: 10_000,
        max_global_rejects: 10_000,
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(cfg);

    let fatal_ipc: RefCell<Option<OracleError>> = RefCell::new(None);
    let res = runner.run(&(state_strategy(), event_strategy()), |(s, e)| {
        if fatal_ipc.borrow().is_some() {
            return Ok(());
        }
        let mut client = oracle.borrow_mut();
        let ws = to_wire_state(&s);
        match client.validate(&ws) {
            Ok(false) => return Err(TestCaseError::reject("inv false")),
            Ok(true) => {}
            Err(err) => {
                *fatal_ipc.borrow_mut() = Some(err);
                return Err(TestCaseError::fail("oracle IPC error"));
            }
        }
        let we = to_wire_event(&e);
        let actual = to_wire_result(&step_wrap_mod4(s, e));
        let out = match client.check(&ws, &we, &actual) {
            Ok(out) => out,
            Err(err) => {
                *fatal_ipc.borrow_mut() = Some(err);
                return Err(TestCaseError::fail("oracle IPC error"));
            }
        };
        if out.expected == actual && out.actual_valid && out.post {
            Ok(())
        } else {
            Err(TestCaseError::fail("wrap_mod4 mismatch"))
        }
    });
    assert!(fatal_ipc.into_inner().is_none());

    match res {
        Err(proptest::test_runner::TestError::Fail(_, (s, e))) => {
            // Shrunk counterexample must still satisfy inv (count <= 3) and be a boundary input
            assert!(s.count <= 3);
            assert!(
                (s.count == 3 && matches!(e, Event::Inc))
                    || (s.count == 0 && matches!(e, Event::Dec))
            );
        }
        other => panic!("expected shrunk Fail, got {other:?}"),
    }
    oracle.into_inner().shutdown().unwrap();
}

#[test]
fn oracle_strict_json_rejects_malformed_inputs() {
    let (oracle_bin, _) = ensure_lean_binaries();
    let bad_lines = [
        r#"{"v":1,"id":0,"op":"handshake","target":"Counter","ir_digest":"phase0-counter-v1","target":"Counter"}"#,
        r#"{"v":1,"id":0,"op":"handshake","target":"Counter","ir_digest":"phase0-counter-v1","extra":1}"#,
        r#"{"v":1,"id":0,"op":"validate","state":{"count":"0"}}"#,
        r#"{"v":1,"id":1,"op":"validate","state":{"count":"01"}}"#,
        r#"{"v":1,"id":1,"op":"validate","state":{"count":"256"}}"#,
        r#"{"v":1,"id":1,"op":"check","state":{"count":"0"},"event":{"tag":"Nope"},"actual":{"ok":{"count":"1"}}}"#,
        r#"{"v":1,"id":1,"op":"check","state":{"count":"0"},"event":{"tag":"Inc"},"actual":{"ok":{"count":"1"},"err":{"tag":"Full"}}}"#,
    ];

    for (idx, bad_line) in bad_lines.iter().enumerate() {
        let mut child = Command::new("lake")
            .arg("env")
            .arg(oracle_bin)
            .current_dir(common::spec_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn oracle");
        {
            let stdin = child.stdin.as_mut().unwrap();
            if idx >= 3 {
                // valid handshake first
                writeln!(
                    stdin,
                    r#"{{"v":1,"id":0,"op":"handshake","target":"Counter","ir_digest":"{IR_DIGEST}"}}"#
                )
                .unwrap();
                let mut reader = BufReader::new(child.stdout.take().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.contains(r#""ok":true"#));
            }
            writeln!(stdin, "{bad_line}").unwrap();
        }
        let status = child.wait().unwrap();
        assert!(
            !status.success(),
            "expected oracle to reject malformed line #{idx}: {bad_line}"
        );
    }

    // Also verify OracleClient maps handshake rejection cleanly to Exit 6
    let mut cfg = OracleConfig::new(oracle_bin, "Counter", "wrong-digest");
    cfg.cwd = Some(common::spec_dir());
    let err = OracleClient::spawn(cfg).err().unwrap();
    assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
    assert!(matches!(err, OracleError::Handshake { .. }));
}

#[test]
fn audit_positive_and_negative_matrix() {
    let (_, audit_bin) = ensure_lean_binaries();

    // 1. Healthy baseline -> Exit 0 with 9 audited symbols
    {
        let dir = TempSpecDir::new("healthy");
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::Success);
        if let LakeAuditOutcome::Audited(AuditVerdict::Passed(rep)) = outcome {
            assert_eq!(rep.symbols.len(), 9);
            assert!(rep.violations.is_empty());
        } else {
            panic!("expected Passed verdict");
        }
    }

    // 2. Comment containing `sorry` -> Exit 0 (allowed)
    {
        let dir = TempSpecDir::new("comment-sorry");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let mut src = fs::read_to_string(&proofs).unwrap();
        src.push_str("\n-- sorry in a comment is allowed\n");
        fs::write(&proofs, src).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::Success);
    }

    // 3. Deleted `step_ok` -> build fails -> Exit 2
    {
        let dir = TempSpecDir::new("deleted-proof");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let src = fs::read_to_string(&proofs).unwrap();
        let mutated = src.split("theorem step_ok").next().unwrap().to_owned() + "\nend Spec\n";
        fs::write(&proofs, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
    }

    // 4. Weakened `step_ok` replaced with `True` -> build fails -> Exit 2
    {
        let dir = TempSpecDir::new("weakened-true");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let src = fs::read_to_string(&proofs).unwrap();
        let head = src.split("theorem step_ok").next().unwrap();
        let mutated = format!("{head}theorem step_ok : True := trivial\n\nend Spec\n");
        fs::write(&proofs, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
    }

    // 5. Helper lemma with `sorry` -> sorryAx caught -> Exit 2
    {
        let dir = TempSpecDir::new("helper-sorry");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let mutated = r#"import Generated.Goals

namespace Spec

theorem helper_sorry : InitGoal ∧ StepGoal := by
  sorry

theorem init_ok : InitGoal := helper_sorry.1

theorem step_ok : StepGoal := helper_sorry.2

end Spec
"#;
        fs::write(&proofs, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep
                .symbols
                .iter()
                .any(|s| s.disallowed_axioms.iter().any(|a| a == "sorryAx")));
        } else {
            panic!("expected Audited Failed verdict, got {outcome:?}");
        }
    }

    // 6. Custom axiom -> caught -> Exit 2
    {
        let dir = TempSpecDir::new("custom-axiom");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let mutated = r#"import Generated.Goals

namespace Spec

axiom magic_axiom : StepGoal

theorem init_ok : InitGoal := by rfl

theorem step_ok : StepGoal := magic_axiom

end Spec
"#;
        fs::write(&proofs, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep.symbols.iter().any(|s| s
                .disallowed_axioms
                .iter()
                .any(|a| a.contains("magic_axiom"))));
        } else {
            panic!("expected Audited Failed verdict, got {outcome:?}");
        }
    }

    // 7. `partial def` in executable definition -> caught -> Exit 2
    {
        let dir = TempSpecDir::new("partial-def");
        let models = dir.path.join("Models/Counter.lean");
        let src = fs::read_to_string(&models).unwrap();
        let mutated = format!(
            "{src}\nnamespace Spec\npartial def sneakyLoop (n : Nat) : Nat := sneakyLoop (n + 1)\nend Spec\n"
        );
        fs::write(&models, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep.violations.iter().any(|v| v.kind == "partial"));
        } else {
            panic!("expected Audited Failed verdict, got {outcome:?}");
        }
    }

    // 8. `opaque` declaration in project module -> caught at runtime by Audit.lean -> Exit 2
    {
        let dir = TempSpecDir::new("opaque-def");
        let models = dir.path.join("Models/Counter.lean");
        let src = fs::read_to_string(&models).unwrap();
        let mutated = format!("{src}\nnamespace Spec\nopaque sneakyOpaque : Nat := 0\nend Spec\n");
        fs::write(&models, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep.violations.iter().any(|v| v.kind == "opaque"));
        } else {
            panic!("expected Audited Failed verdict with opaque violation, got {outcome:?}");
        }
    }

    // 9. `unsafe def` -> rejected at kernel build -> Exit 2
    {
        let dir = TempSpecDir::new("unsafe-def");
        let models = dir.path.join("Models/Counter.lean");
        let mut src = fs::read_to_string(&models).unwrap();
        src = src.replace(
            "def initial : State :=",
            "unsafe def badUnsafe : State := { count := 0 }\ndef initial : State :=",
        );
        src = src.replace("{ count := 0 }", "badUnsafe");
        fs::write(&models, src).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
    }

    // 10. `@[extern]` -> caught -> Exit 2
    {
        let dir = TempSpecDir::new("extern-attr");
        let models = dir.path.join("Models/Counter.lean");
        let src = fs::read_to_string(&models).unwrap();
        let mutated = format!(
            "{src}\nnamespace Spec\n@[extern \"c_fake\"] opaque fakeExtern : Nat → Nat\nend Spec\n"
        );
        fs::write(&models, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep.violations.iter().any(|v| v.kind == "extern"));
        } else {
            panic!("expected Audited Failed verdict, got {outcome:?}");
        }
    }

    // 11. `@[implemented_by]` -> caught -> Exit 2
    {
        let dir = TempSpecDir::new("implemented-by");
        let models = dir.path.join("Models/Counter.lean");
        let src = fs::read_to_string(&models).unwrap();
        let mutated = format!(
            "{src}\nnamespace Spec\nunsafe def fakeImpl (s : State) : Bool := false\n@[implemented_by fakeImpl] def invOverride (s : State) : Bool := s.count <= 3\nend Spec\n"
        );
        fs::write(&models, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep.violations.iter().any(|v| v.kind == "implemented_by"));
        } else {
            panic!("expected Audited Failed verdict, got {outcome:?}");
        }
    }

    // 12. Unreferenced `@[csimp]` theorem -> caught -> Exit 2
    {
        let dir = TempSpecDir::new("csimp-attr");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let src = fs::read_to_string(&proofs).unwrap();
        let mutated = format!("{src}\n@[csimp] theorem fake_csimp : Spec.inv = Spec.inv := rfl\n");
        fs::write(&proofs, mutated).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
        if let LakeAuditOutcome::Audited(AuditVerdict::Failed(rep)) = outcome {
            assert!(rep.violations.iter().any(|v| v.kind == "csimp"));
        } else {
            panic!("expected Audited Failed verdict, got {outcome:?}");
        }
    }

    // 13. Forged `Proofs/Counter.lean` omitting `import Generated.Goals` -> rejected -> Exit 2
    {
        let dir = TempSpecDir::new("forged-proofs");
        let proofs = dir.path.join("Proofs/Counter.lean");
        let forged = r#"namespace Spec
def initial : Nat := 0
def inv (_ : Nat) : Bool := true
def step (s _ : Nat) : Nat := s
def post (_ _ _ : Nat) : Bool := true
def validResult (_ : Nat) : Bool := true
def InitGoal : Prop := True
def StepGoal : Prop := True
theorem init_ok : InitGoal := trivial
theorem step_ok : StepGoal := trivial
end Spec
"#;
        fs::write(&proofs, forged).unwrap();
        let outcome = run_lake_audit(&dir.path, Some(audit_bin));
        assert_eq!(outcome.exit_code(), ExitCode::ProofAuditFailure);
    }
}
