use lean_bridge_runtime::test_support::TestTempDir;
use std::fs;
use std::process::Command;

#[test]
fn invalid_config_produces_a_junit_failure_and_preserves_the_exit_code() {
    let temp = TestTempDir::new("junit");
    let config = temp.path().join("invalid & <config>.toml");
    fs::write(&config, "schema_version = [").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_lean-bridge"))
        .args(["verify", "--format", "junit", "--config"])
        .arg(&config)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(4));
    let xml = String::from_utf8(output.stdout).unwrap();
    assert!(xml.contains("<testsuite "));
    assert!(xml.contains("tests=\"5\" failures=\"1\" errors=\"0\" skipped=\"4\""));
    assert!(xml.contains("<failure type=\"exit_4\""));
    assert!(xml.contains("invalid &amp; &lt;config&gt;.toml"));
    assert_eq!(xml.matches("<skipped/>").count(), 4);
}
