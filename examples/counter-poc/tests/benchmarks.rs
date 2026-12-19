mod common;

use common::{
    ensure_lean_binaries, spawn_counter_oracle, to_wire_event, to_wire_result, to_wire_state,
    TempSpecDir, IR_DIGEST,
};
use counter_poc::{step, step_wrap_mod4, Event, State};
use lean_bridge_runtime::oracle::{OracleClient, OracleConfig};
use proptest::prelude::*;
use proptest::test_runner::{
    Config as ProptestConfig, FileFailurePersistence, TestCaseError, TestRunner,
};
use std::cell::RefCell;
use std::fs;
use std::process::Command;
use std::time::Instant;

fn event_strategy() -> impl Strategy<Value = Event> {
    prop_oneof![Just(Event::Inc), Just(Event::Dec)]
}

fn state_strategy() -> impl Strategy<Value = State> {
    (0u8..=3u8).prop_map(|count| State { count })
}

#[test]
#[ignore = "Phase 0 latency benchmark; run with --ignored --nocapture"]
fn phase0_latency_benchmarks() {
    let (oracle_bin, _) = ensure_lean_binaries();

    // 1. Process startup + handshake latency (10 runs)
    let mut spawn_times_ms = Vec::new();
    for _ in 0..10 {
        let t0 = Instant::now();
        let mut cfg = OracleConfig::new(oracle_bin, "Counter", IR_DIGEST);
        cfg.cwd = Some(common::spec_dir());
        let client = OracleClient::spawn(cfg).expect("spawn oracle");
        spawn_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        client.shutdown().unwrap();
    }
    spawn_times_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let spawn_mean = spawn_times_ms.iter().sum::<f64>() / spawn_times_ms.len() as f64;
    let spawn_median = (spawn_times_ms[4] + spawn_times_ms[5]) / 2.0;

    // 2. Clean & warm Lake build + Cargo test --no-run
    let clean_dir = TempSpecDir::new("bench-clean");
    fs::remove_dir_all(clean_dir.path.join(".lake")).unwrap();
    let t_lake_clean = Instant::now();
    let st = Command::new("lake")
        .args(["build", "audit", "oracle"])
        .current_dir(&clean_dir.path)
        .status()
        .unwrap();
    assert!(st.success());
    let lake_clean_ms = t_lake_clean.elapsed().as_secs_f64() * 1000.0;

    let t_lake_warm = Instant::now();
    let st = Command::new("lake")
        .args(["build", "audit", "oracle"])
        .current_dir(&clean_dir.path)
        .status()
        .unwrap();
    assert!(st.success());
    let lake_warm_ms = t_lake_warm.elapsed().as_secs_f64() * 1000.0;

    let mut cargo_build = Command::new("cargo");
    cargo_build.args(["test", "--locked", "-p", "counter-poc", "--no-run"]);
    assert!(cargo_build.status().unwrap().success());
    let t_cargo = Instant::now();
    assert!(cargo_build.status().unwrap().success());
    let cargo_warm_ms = t_cargo.elapsed().as_secs_f64() * 1000.0;

    // 3. 1,000 valid validate + check evaluations over a single persistent oracle
    let mut client = spawn_counter_oracle();
    let t_eval = Instant::now();
    for i in 0..1000u32 {
        let s = State {
            count: (i % 4) as u8,
        };
        let e = if i % 2 == 0 { Event::Inc } else { Event::Dec };
        let ws = to_wire_state(&s);
        assert!(client.validate(&ws).unwrap());
        let actual = to_wire_result(&step(s, e.clone()));
        let out = client.check(&ws, &to_wire_event(&e), &actual).unwrap();
        assert!(out.post && out.actual_valid && out.expected == actual);
    }
    let eval_1000_ms = t_eval.elapsed().as_secs_f64() * 1000.0;
    client.shutdown().unwrap();

    // 4. Shrinking overhead on deterministic fault (`step_wrap_mod4`)
    let shrink_oracle = RefCell::new(spawn_counter_oracle());
    let attempts = RefCell::new(0usize);
    let cfg = ProptestConfig {
        cases: 200,
        max_local_rejects: 10_000,
        max_global_rejects: 10_000,
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(cfg);
    let t_shrink = Instant::now();
    let res = runner.run(&(state_strategy(), event_strategy()), |(s, e)| {
        *attempts.borrow_mut() += 1;
        let mut c = shrink_oracle.borrow_mut();
        let ws = to_wire_state(&s);
        if !c.validate(&ws).unwrap() {
            return Err(TestCaseError::reject("inv false"));
        }
        let actual = to_wire_result(&step_wrap_mod4(s, e.clone()));
        let out = c.check(&ws, &to_wire_event(&e), &actual).unwrap();
        if out.expected == actual && out.actual_valid && out.post {
            Ok(())
        } else {
            Err(TestCaseError::fail("wrap_mod4 mismatch"))
        }
    });
    let shrink_ms = t_shrink.elapsed().as_secs_f64() * 1000.0;
    assert!(res.is_err());
    shrink_oracle.into_inner().shutdown().unwrap();

    println!("=== PHASE 0 BENCHMARK RESULTS ===");
    println!(
        "1) Process startup + handshake (10 runs): min={:.2}ms median={:.2}ms mean={:.2}ms max={:.2}ms",
        spawn_times_ms[0],
        spawn_median,
        spawn_mean,
        spawn_times_ms[9]
    );
    println!(
        "2) Builds: lake_clean={:.2}ms, lake_warm={:.2}ms, cargo_test_no_run_warm={:.2}ms",
        lake_clean_ms, lake_warm_ms, cargo_warm_ms
    );
    println!(
        "3) 1,000 validate+check evaluations (persistent oracle): total={:.2}ms ({:.3}ms/eval)",
        eval_1000_ms,
        eval_1000_ms / 1000.0
    );
    println!(
        "4) Fault discovery + shrinking (step_wrap_mod4): total={:.2}ms over {} attempts",
        shrink_ms,
        attempts.into_inner()
    );
}
