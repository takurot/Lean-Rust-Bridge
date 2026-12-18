use lean_bridge_runtime::test_support::TestTempDir;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn copy_example(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
        if matches!(
            entry.file_name().to_str(),
            Some("target" | ".lake" | ".DS_Store")
        ) {
            continue;
        }
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_example(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn verify_shrinks_and_replays_a_failure_beyond_initial_state_bounds() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let tmp = TestTempDir::new("traces");
    let root = tmp.path().join("counter");
    copy_example(&repo.join("examples/counter"), &root);
    let manifest = root.join("Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace(
                "../../crates/lean-bridge-runtime",
                repo.join("crates/lean-bridge-runtime").to_str().unwrap(),
            )
            .replace(
                "[dev-dependencies]",
                "[dependencies]\nproptest = \"1\"\n\n[dev-dependencies]",
            ),
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"pub mod counter;
pub fn trace_start() -> impl proptest::strategy::Strategy<Value = counter::State> {
    proptest::strategy::Just(counter::State { count: 0 })
}
"#,
    )
    .unwrap();
    let config = root.join("lean-bridge.toml");
    let original_config = fs::read_to_string(&config).unwrap();
    let singleton = original_config
        .replace("[0, 3]", "[0, 0]")
        .replace("1000", "24");
    assert_ne!(original_config, singleton);
    fs::write(&config, &singleton).unwrap();
    let source = root.join("src/counter.rs");
    let good = fs::read_to_string(&source).unwrap();
    let bug = good.replace(
        "Event::Inc => {",
        "Event::Inc => {\n            if s.count == 1 { return Err(Error::Full); }",
    );
    assert_ne!(good, bug);
    fs::write(&source, &bug).unwrap();
    let cases = root.join("lean-bridge/cases.jsonl");
    let original_cases = fs::read_to_string(&cases).unwrap();
    let fixtures = original_cases
        .lines()
        .filter(|line| serde_json::from_str::<Value>(line).unwrap()["state"]["count"] == "0")
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!fixtures.is_empty());
    fs::write(cases, fixtures + "\n").unwrap();

    let cli = |args: &[&str], exit| {
        let result = Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(exit),
            "{result:?}\n{}",
            String::from_utf8_lossy(&result.stdout)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    cli(&["gen-tests"], 0);
    cli(&["verify", "--format", "json"], 0);

    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(
        &config,
        singleton.replace("[0, 0]", "[10, 20]").replace(
            "[generation.ranges]",
            "[generation]\nstate_generator = \"trace_start\"\n\n[generation.ranges]",
        ) + "\n[verification.trace]\nmax_events = 8\non_error = \"keep_state\"\n",
    )
    .unwrap();
    cli(&["gen-tests"], 0);
    let failure: Value = serde_json::from_str(&cli(&["verify", "--format", "json"], 3)).unwrap();
    assert_eq!(failure["stage"], "trace");
    let saved_path = failure["replay_file"].as_str().unwrap();
    let record: Value =
        serde_json::from_str(&fs::read_to_string(root.join(saved_path)).unwrap()).unwrap();
    let trace = &record["shrunk_input"]["event"];
    assert_eq!(
        trace["events"],
        serde_json::json!([{"tag":"Inc"}, {"tag":"Inc"}])
    );
    assert_eq!(trace["failed_step"], 1);
    assert_eq!(trace["step_state"], serde_json::json!({"count":"1"}));
    assert_eq!(record["failure_code"], "RESULT_TAG_MISMATCH");

    let lean_dir = root.join("spec");
    let snippet = cli(&["lean-repro", saved_path], 0);
    fs::write(lean_dir.join("Counterexample.lean"), snippet).unwrap();
    let eval = Command::new("lake")
        .args(["env", "lean", "Counterexample.lean"])
        .current_dir(lean_dir)
        .output()
        .unwrap();
    assert!(eval.status.success(), "{eval:?}");
    let evaluated: Value = serde_json::from_slice(&eval.stdout).unwrap();
    assert_eq!(evaluated["expected"], record["expected"]);
    assert_eq!(evaluated["trace"]["failedStep"], 1);
    assert_eq!(evaluated["trace"]["onError"], "keep_state");

    let replay: Value =
        serde_json::from_str(&cli(&["replay", saved_path, "--format", "json"], 3)).unwrap();
    assert_eq!(replay["same_failure_classification"], true);

    let mut prefixed = record;
    for input in ["original_input", "shrunk_input"] {
        prefixed[input]["event"]["events"]
            .as_array_mut()
            .unwrap()
            .insert(0, serde_json::json!({"tag":"Dec"}));
        prefixed[input]["event"]["failed_step"] =
            (prefixed[input]["event"]["failed_step"].as_u64().unwrap() + 1).into();
    }
    fs::write(root.join("continue.json"), prefixed.to_string()).unwrap();
    let replay: Value =
        serde_json::from_str(&cli(&["replay", "continue.json", "--format", "json"], 3)).unwrap();
    assert_eq!(replay["input"]["event"]["failed_step"], 2);

    for input in ["original_input", "shrunk_input"] {
        prefixed[input]["event"]["on_error"] = "stop".into();
    }
    fs::write(root.join("stop.json"), prefixed.to_string()).unwrap();
    let replay: Value =
        serde_json::from_str(&cli(&["replay", "stop.json", "--format", "json"], 0)).unwrap();
    assert_eq!(replay["conformance"]["result_counts"]["err"], 1);

    prefixed["shrunk_input"]["event"]["failed_step"] = 99.into();
    fs::write(root.join("invalid.json"), prefixed.to_string()).unwrap();
    cli(&["replay", "invalid.json", "--format", "json"], 4);

    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(source, good).unwrap();
    let replay: Value =
        serde_json::from_str(&cli(&["replay", saved_path, "--format", "json"], 0)).unwrap();
    assert_eq!(replay["resolved"], true);
}
