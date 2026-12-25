use lean_bridge_runtime::test_support::TestTempDir;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread;
use std::time::Duration;

struct Session {
    child: Child,
    output: BufReader<ChildStdout>,
    requests: usize,
}

impl Session {
    fn start(project: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lean-bridge-mcp"))
            .args(["--project"])
            .arg(project)
            .current_dir(project.parent().unwrap())
            .env("CARGO_TARGET_DIR", project.join("target"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            output,
            requests: 0,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn receive_line(&mut self) -> String {
        let mut line = String::new();
        assert_ne!(self.output.read_line(&mut line).unwrap(), 0);
        line
    }

    fn receive(&mut self) -> Value {
        let line = self.receive_line();
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.requests += 1;
        let id = format!("request-{}", self.requests);
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let response = self.receive();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        response
    }

    fn initialize(&mut self, version: &str) -> Value {
        self.request(
            "initialize",
            json!({
                "protocolVersion":version,
                "clientInfo":{"name":"integration-test","version":"1"},
                "capabilities":{}
            }),
        )["result"]
            .clone()
    }

    fn ready(&mut self) {
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn counter_example(project: &Path) {
    fn copy(source: &Path, destination: &Path) {
        fs::create_dir_all(destination).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if ["target", ".lake", ".DS_Store"]
                .iter()
                .any(|skip| name == *skip)
            {
                continue;
            }
            let dest = destination.join(name);
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &dest);
            } else {
                fs::copy(entry.path(), dest).unwrap();
            }
        }
    }
    let repo = repository();
    copy(&repo.join("examples/counter"), project);
    let manifest = project.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace(
            "../../crates/lean-bridge-runtime",
            repo.join("crates/lean-bridge-runtime").to_str().unwrap(),
        ),
    )
    .unwrap();
}

fn result(response: &Value, exit_code: i32) -> &Value {
    let outcome = &response["result"];
    assert_eq!(outcome["isError"], exit_code != 0, "{response}");
    let content = &outcome["structuredContent"];
    assert_eq!(content["exit_code"], exit_code, "{response}");
    assert_eq!(
        serde_json::from_str::<Value>(outcome["content"][0]["text"].as_str().unwrap()).unwrap(),
        *content
    );
    content
}

#[test]
fn mcp_recovers_from_invalid_frames_and_rejects_unsupported_parameters() {
    let temp = TestTempDir::new("mcp-frames");
    let mut mcp = Session::start(temp.path());

    for (version, extra) in [
        (
            "2025-11-25",
            json!({"capabilities":{"roots":{"listChanged":"false"}}}),
        ),
        (
            "2025-11-25",
            json!({"capabilities":{"sampling":{"tools":false}}}),
        ),
        (
            "2025-11-25",
            json!({"capabilities":{"tasks":{"requests":{"sampling":false}}}}),
        ),
        ("2025-06-18", json!({"capabilities":{"elicitation":false}})),
        (
            "2025-06-18",
            json!({"clientInfo":{"name":"client","version":"1","title":false}}),
        ),
        (
            "2025-11-25",
            json!({"clientInfo":{"name":"client","version":"1","icons":false}}),
        ),
    ] {
        let mut params = json!({
            "protocolVersion":version,
            "clientInfo":{"name":"integration-test","version":"1"},
            "capabilities":{},
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert_eq!(mcp.request("initialize", params)["error"]["code"], -32602);
    }
    let initialized = mcp.request(
        "initialize",
        json!({
            "protocolVersion":"2025-11-25",
            "clientInfo":{"name":"client","version":"1","title":"Client","icons":[{"src":"https://example.com/icon.png"}]},
            "capabilities":{"roots":{"listChanged":true},"sampling":{"tools":{}},"custom":{}},
        }),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    mcp.ready();

    for extra in [
        json!({"task":{}}),
        json!({"_meta":{"progressToken":false}}),
        json!({"_meta":[]}),
    ] {
        let mut params = json!({"name":"verify"});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert_eq!(mcp.request("tools/call", params)["error"]["code"], -32602);
    }
    mcp.send(json!({
        "jsonrpc":"2.0","id":801,"method":"tools/call","params":{"name":"verify"},"result":{}
    }));
    let error = mcp.receive();
    assert_eq!(error["error"]["code"], -32600);
    assert_eq!(error["id"], 801);
    assert!(!temp.path().join("target").exists());

    mcp.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"\xff\n")
        .unwrap();
    assert_eq!(mcp.receive()["error"]["code"], -32700);
    mcp.send(json!({"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error"}}));
    for id in ["-0", "18446744073709551616", "18446744073709551617"] {
        writeln!(
            mcp.child.stdin.as_mut().unwrap(),
            r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#
        )
        .unwrap();
        let pong = mcp.receive_line();
        assert!(pong.contains(&format!(r#""id":{id},"#)), "{pong}");
        assert_eq!(
            serde_json::from_str::<Value>(&pong).unwrap()["result"],
            json!({})
        );
    }
    assert_eq!(
        mcp.request(
            "ping",
            json!({"_meta":{"progressToken":"準備完了","custom":true}})
        )["result"],
        json!({})
    );
}

#[test]
fn mcp_protocol_and_project_boundary() {
    let temp = TestTempDir::new("mcp-protocol");
    let project = temp.path().join("counter project");
    counter_example(&project);
    let outside = temp.path().join("case.json");
    fs::write(&outside, "{}").unwrap();
    let mut mcp = Session::start(&project);

    writeln!(mcp.child.stdin.as_mut().unwrap(), "{{").unwrap();
    let error = mcp.receive();
    assert_eq!(error["error"]["code"], -32700);
    assert!(error.get("id").is_none());
    mcp.send(json!({"jsonrpc":"2.0","id":"malformed","method":false}));
    let error = mcp.receive();
    assert_eq!(error["error"]["code"], -32600);
    assert_eq!(error["id"], "malformed");
    mcp.send(json!({"jsonrpc":"2.0","id":7,"method":"ping"}));
    assert_eq!(mcp.receive()["id"], 7);
    assert_eq!(
        mcp.initialize("future-version")["protocolVersion"],
        "2025-11-25"
    );
    assert!(mcp.request("tools/list", json!({})).get("error").is_some());
    mcp.ready();
    mcp.send(json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"verify"}}));
    let list = mcp.request("tools/list", json!({}));
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["sync_check", "verify", "replay"]);
    assert_eq!(
        mcp.request("tools/list", json!({"cursor":"unsupported"}))["error"]["code"],
        -32602
    );
    mcp.send(json!([]));
    let invalid_envelope = mcp.receive();
    assert_eq!(invalid_envelope["error"]["code"], -32600);
    assert!(invalid_envelope.get("id").is_none());
    assert!(!project.join("target").exists());
    assert_eq!(mcp.call("spec_guard", json!({}))["error"]["code"], -32602);
    assert_eq!(
        mcp.request("tools/call", json!({"name":5}))["error"]["code"],
        -32602
    );
    assert_eq!(mcp.request("unknown", json!({}))["error"]["code"], -32601);
    for (name, args) in [
        ("sync_check", json!({"check":false})),
        ("verify", json!({"target":null})),
        ("verify", json!({"allow_unproved":true})),
        ("replay", json!({})),
        ("replay", json!({"case_file":outside})),
        ("replay", json!({"case_file":"../case.json"})),
    ] {
        let rejected = mcp.call(name, args);
        assert_eq!(rejected["result"]["isError"], true);
        assert_eq!(
            rejected["result"]["structuredContent"].get("exit_code"),
            Some(&Value::Null)
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, project.join("escaped-case.json")).unwrap();
        let error = mcp.call("replay", json!({"case_file":"escaped-case.json"}));
        assert_eq!(error["result"]["isError"], true);
        assert!(error["result"]["structuredContent"]["exit_code"].is_null());
    }
    result(&mcp.call("sync_check", json!({})), 0);
    let generated = project.join("spec/Generated/Counter.lean");
    let original = fs::read_to_string(&generated).unwrap();
    let changed = format!("{original}\n-- drift\n");
    fs::write(&generated, &changed).unwrap();
    result(&mcp.call("sync_check", json!({})), 1);
    assert_eq!(fs::read_to_string(generated).unwrap(), changed);
    assert!(!project.join("target").exists());

    drop(mcp.child.stdin.take().unwrap());
    assert!(mcp.child.wait().unwrap().success());
}

#[test]
fn mcp_verify_preserves_audit_failure_and_replays_counterexample() {
    let temp = TestTempDir::new("mcp-verify");
    let project = temp.path().join("counter");
    counter_example(&project);
    let mut mcp = Session::start(&project);
    assert_eq!(
        mcp.initialize("2025-06-18")["protocolVersion"],
        "2025-06-18"
    );
    mcp.ready();

    writeln!(mcp.child.stdin.as_mut().unwrap(), "{{").unwrap();
    let parse_error = mcp.receive();
    assert_eq!(parse_error["error"]["code"], -32700);
    assert_eq!(parse_error.get("id"), Some(&Value::Null));

    let verified = mcp.call("verify", json!({"target":"Counter"}));
    assert_eq!(result(&verified, 0)["report"]["audit"]["passed"], true);

    let proof = project.join("spec/Proofs/Counter.lean");
    let original_proof = fs::read_to_string(&proof).unwrap();
    thread::sleep(Duration::from_millis(1100));
    fs::write(
        &proof,
        original_proof.replace(
            "theorem init_ok : InitGoal := by\n  rfl",
            "theorem init_ok : InitGoal := by\n  sorry",
        ),
    )
    .unwrap();
    let rejected = mcp.call("verify", json!({}));
    let report = &result(&rejected, 2)["report"];
    assert_eq!(report["passed"], false);
    assert_eq!(report["audit"]["passed"], false);
    assert!(report["audit"]["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|symbol| {
            symbol["name"] == "Spec.init_ok"
                && symbol["disallowed_axioms"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("sorryAx"))
        }));

    thread::sleep(Duration::from_millis(1100));
    fs::write(proof, original_proof).unwrap();
    let rust = project.join("src/counter.rs");
    let source = fs::read_to_string(&rust).unwrap();
    fs::write(
        &rust,
        source.replace(
            "Some(next) => Ok(State { count: next })",
            "Some(_next) => Ok(State { count: 0 })",
        ),
    )
    .unwrap();
    let failed = mcp.call("verify", json!({}));
    let report = &result(&failed, 3)["report"];
    assert_eq!(report["audit"]["passed"], true);
    assert!(report["counterexample"]["original_input"].is_object());
    let case = report["replay_file"].as_str().unwrap();
    assert!(project.join(case).is_file());

    let replayed = mcp.call("replay", json!({"case_file":case}));
    let replay = &result(&replayed, 3)["report"];
    assert_eq!(replay["source_run_id"], report["run_id"]);
    assert_eq!(replay["resolved"], false);
    assert_eq!(replay["same_failure_classification"], true);

    thread::sleep(Duration::from_millis(1100));
    fs::write(rust, source).unwrap();
    let fixed = mcp.call("replay", json!({"case_file":project.join(case)}));
    assert_eq!(result(&fixed, 0)["report"]["resolved"], true);
}
