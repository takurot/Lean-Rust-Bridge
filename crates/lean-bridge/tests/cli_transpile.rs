use lean_bridge_runtime::test_support::TestTempDir;
use serde_json::Value;
use std::fs;
use std::process::Command;

#[test]
fn compares_supported_operations_and_rejects_unlisted_lean_calls() {
    let temp = TestTempDir::new("transpile");
    let root = temp.path();
    fs::write(root.join("lean-toolchain"), "leanprover/lean4:v4.34.1\n").unwrap();
    fs::write(
        root.join("lakefile.toml"),
        "name = \"bridge_transpile\"\n[[lean_lib]]\nname = \"Sample\"\n",
    )
    .unwrap();
    fs::write(
        root.join("Sample.lean"),
        r#"
namespace Sample

def arithmetic (a b : UInt8) (choice flag : Bool) : UInt8 :=
  cond (Bool.or (Bool.and choice flag) (Bool.not flag))
    (UInt8.add a (UInt8.ofNat 257))
    (UInt8.mul (UInt8.sub a b) b)

def decision : Bool := cond Bool.false Bool.false (Bool.not Bool.false)

def four (a b c d : UInt8) : UInt8 :=
  UInt8.mul (UInt8.add a b) (UInt8.sub c d)

def unsupported (a b : UInt8) : UInt8 := UInt8.div a b

end Sample
"#,
    )
    .unwrap();
    assert!(Command::new("lake")
        .args(["build", "Sample"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    let execute = |definition: &str| {
        Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
            .args(["transpile", "--lean-dir"])
            .arg(root)
            .args([
                "--module",
                "Sample",
                "--definition",
                definition,
                "--seed",
                "91",
                "--json",
            ])
            .output()
            .unwrap()
    };
    let output = execute("Sample.arithmetic");
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["passed"], true);
    assert_eq!(report["seed"], "91");
    assert_eq!(report["boundary_cases"], 144);
    assert_eq!(report["random_cases"], 128);
    let rust = report["rust"].as_str().unwrap();
    assert!(rust.contains("wrapping_add(1u8)"));
    assert!(rust.contains("wrapping_sub("));
    assert!(rust.contains("wrapping_mul("));
    assert!(report["guarantee"]
        .as_str()
        .unwrap()
        .contains("does not formally prove"));

    let output = execute("Sample.decision");
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["boundary_cases"], 1);
    assert!(report["rust"]
        .as_str()
        .unwrap()
        .contains("transpiled() -> bool"));

    let output = execute("Sample.four");
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["boundary_cases"], 1296);
    assert_eq!(report["random_cases"], 128);

    let output = execute("Sample.unsupported");
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported elaborated constant"));
}
