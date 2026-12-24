use lean_bridge_runtime::test_support::TestTempDir;
use std::{fs, process::Command};

#[test]
fn rejects_invalid_plans_without_starting_verification() {
    let temp = TestTempDir::new("mutate-plan");
    let plan = temp.path().join("mutations.toml");
    let cli = env!("CARGO_BIN_EXE_lean-bridge");
    for (text, message) in [
        ("schema_version = 2", "schema_version"),
        ("schema_version = 1", "must contain at least one mutation"),
        (
            concat!(
                "schema_version = 1\n",
                "[[mutations]]\nid = 'm'\noperator = 'boundary'\nbefore = 'x'\nafter = 'x'\n",
            ),
            "must change its anchor",
        ),
    ] {
        fs::write(&plan, text).unwrap();
        let output = Command::new(cli)
            .current_dir(temp.path())
            .args(["mutate", "--format", "json", "--plan"])
            .arg(&plan)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(4), "{stderr}");
        assert!(stderr.contains(message), "{stderr}");
        assert!(output.stdout.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn rejects_a_copy_with_symlinks_without_following_them() {
    let temp = TestTempDir::new("mutate-symlink");
    let project = temp.path().join("project");
    let config = project.join("lean-bridge.toml");
    let plan = temp.path().join("plan.toml");
    let original = temp.path().join("original.rs");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(&original, "original").unwrap();
    fs::write(
        &config,
        include_str!("../../../examples/counter/lean-bridge.toml"),
    )
    .unwrap();
    fs::write(&plan, "schema_version = 1\n[[mutations]]\nid = 'a'\noperator = 'boundary'\nbefore = 'x'\nafter = 'y'\n").unwrap();
    std::os::unix::fs::symlink(&original, project.join("src/counter.rs")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
        .args(["mutate", "--config"])
        .arg(config)
        .arg("--plan")
        .arg(plan)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(6), "{stderr}");
    assert!(stderr.contains("cannot copy symlink"), "{stderr}");
    assert_eq!(fs::read_to_string(original).unwrap(), "original");
}
