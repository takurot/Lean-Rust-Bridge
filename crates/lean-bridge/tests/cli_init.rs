use lean_bridge_runtime::test_support::TestTempDir;
use std::process::Command;

#[test]
fn cli_binary_exit_codes_for_help_init_and_usage_errors() {
    let bin = env!("CARGO_BIN_EXE_lean-bridge");

    for args in [
        vec!["--help"],
        vec!["--version"],
        vec!["init", "--help"],
        vec!["version"],
        vec!["info"],
    ] {
        let out = Command::new(bin).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
    }

    // Usage errors must exit 4 (never clap's default 2)
    for bad_args in [
        vec![],
        vec!["init"],
        vec!["unknown-cmd"],
        vec!["init", "--lean-version", "stable"],
    ] {
        let out = Command::new(bin).args(&bad_args).output().unwrap();
        assert_eq!(out.status.code(), Some(4), "bad_args={bad_args:?}");
    }

    // End-to-end `init --lean-version 4.34.1 --dir <tmp>` -> Exit 0, second run -> Exit 4
    let tmp = TestTempDir::new("p1-1-cli-bin-init");
    let ok = Command::new(bin)
        .args(["init", "--lean-version", "4.34.1", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(ok.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(stdout.contains("[dev-dependencies]"));

    let second = Command::new(bin)
        .args(["init", "--lean-version", "4.34.1", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(4));
}
