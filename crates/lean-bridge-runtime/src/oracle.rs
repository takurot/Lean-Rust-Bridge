//! Persistent Lean oracle process IPC client and exit code definitions.

use crate::protocol::{
    CheckRequest, CheckResponse, HandshakeRequest, HandshakeResponse, ValidateRequest,
    ValidateResponse, MAX_LINE_BYTES, PROTOCOL_VERSION,
};
use crate::strict_json::{parse_strict, StrictJsonError};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use thiserror::Error;

const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Exit codes defined in `docs/SPEC.md` §8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitCode {
    Success = 0,
    Drift = 1,
    ProofAuditFailure = 2,
    ConformanceFailure = 3,
    ConfigOrSyntaxError = 4,
    RustCompileError = 5,
    RuntimeOrIpcError = 6,
    InsufficientCases = 7,
}

impl ExitCode {
    /// Returns the numeric process exit code.
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Configuration for launching and communicating with a Lean oracle binary.
#[derive(Debug, Clone)]
pub struct OracleConfig {
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub target: String,
    pub ir_digest: String,
    pub timeout: Duration,
    pub max_line_bytes: usize,
}

impl OracleConfig {
    /// Builds a config with spec defaults (`5s` timeout, `1 MiB` max line).
    pub fn new(
        binary: impl Into<PathBuf>,
        target: impl Into<String>,
        ir_digest: impl Into<String>,
    ) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            cwd: None,
            target: target.into(),
            ir_digest: ir_digest.into(),
            timeout: Duration::from_secs(5),
            max_line_bytes: MAX_LINE_BYTES,
        }
    }
}

/// Result returned by a valid `check` evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutcome<R> {
    pub expected: R,
    pub actual_valid: bool,
    pub post: bool,
}

/// Non-conformance errors during oracle startup, IPC, or self-consistency checks (Exit 6).
#[derive(Debug, Error)]
pub enum OracleError {
    #[error("failed to spawn or write to oracle process: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("oracle handshake failed: {reason}")]
    Handshake { reason: String },
    #[error("oracle response timed out after {timeout:?}; stderr={stderr}")]
    Timeout { timeout: Duration, stderr: String },
    #[error("oracle closed stdout unexpectedly (EOF); stderr={stderr}")]
    UnexpectedEof { stderr: String },
    #[error("oracle response exceeded max line size ({limit} bytes)")]
    LineTooLong { limit: usize },
    #[error("oracle response JSON error: {0}")]
    Json(#[from] StrictJsonError),
    #[error("oracle protocol version mismatch: expected {PROTOCOL_VERSION}, got {actual}")]
    VersionMismatch { actual: u32 },
    #[error("oracle response id mismatch: expected {expected}, got {actual}")]
    IdMismatch { expected: u64, actual: u64 },
    #[error("oracle check reported invalid input state (validate/check disagreement)")]
    InvalidStateOnCheck,
    #[error(
        "oracle model inconsistency: expectedValid={expected_valid}, expectedPost={expected_post}"
    )]
    ExpectedModelInconsistency {
        expected_valid: bool,
        expected_post: bool,
    },
    #[error("oracle I/O channel error: {0}")]
    Channel(String),
}

impl OracleError {
    /// All IPC, tooling, and oracle model self-consistency errors map to `ExitCode::RuntimeOrIpcError` (6).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::RuntimeOrIpcError
    }
}

/// Persistent stdio JSON Lines client for a compiled Lean oracle binary.
pub struct OracleClient {
    config: OracleConfig,
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    line_rx: Receiver<Result<Option<String>, OracleError>>,
    reader_handle: Option<JoinHandle<()>>,
    stderr_handle: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    next_id: u64,
}

impl OracleClient {
    /// Spawns the oracle binary and performs the v1 startup handshake.
    pub fn spawn(config: OracleConfig) -> Result<Self, OracleError> {
        let mut cmd = Command::new(&config.binary);
        cmd.args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &config.cwd {
            cmd.current_dir(dir);
        }

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| OracleError::Channel("missing child stdin".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| OracleError::Channel("missing child stdout".to_owned()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| OracleError::Channel("missing child stderr".to_owned()))?;

        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_clone = Arc::clone(&stderr_buf);
        let stderr_handle = thread::spawn(move || {
            drain_stderr(stderr, stderr_clone);
        });

        let (line_tx, line_rx) = mpsc::channel();
        let max_line_bytes = config.max_line_bytes;
        let reader_handle = thread::spawn(move || {
            read_stdout_lines(stdout, max_line_bytes, line_tx);
        });

        let mut client = Self {
            config,
            child: Some(child),
            stdin: Some(BufWriter::new(stdin)),
            line_rx,
            reader_handle: Some(reader_handle),
            stderr_handle: Some(stderr_handle),
            stderr_buf,
            next_id: 1,
        };

        client.perform_handshake()?;
        Ok(client)
    }

    fn perform_handshake(&mut self) -> Result<(), OracleError> {
        let req = HandshakeRequest::new(self.config.target.clone(), self.config.ir_digest.clone());
        let line = self.send_and_recv(&req)?;
        let resp: HandshakeResponse = parse_strict(&line)?;
        if resp.v != PROTOCOL_VERSION {
            return Err(OracleError::VersionMismatch { actual: resp.v });
        }
        if resp.id != 0 {
            return Err(OracleError::IdMismatch {
                expected: 0,
                actual: resp.id,
            });
        }
        if !resp.ok || resp.target != self.config.target || resp.ir_digest != self.config.ir_digest
        {
            return Err(OracleError::Handshake {
                reason: format!(
                    "ok={}, target={} (expected {}), ir_digest={} (expected {})",
                    resp.ok, resp.target, self.config.target, resp.ir_digest, self.config.ir_digest
                ),
            });
        }
        Ok(())
    }

    /// Evaluates `inv` on `state` (`validate` op).
    pub fn validate<S: Serialize>(&mut self, state: &S) -> Result<bool, OracleError> {
        let req_id = self.next_id;
        self.next_id += 1;
        let req = ValidateRequest {
            v: PROTOCOL_VERSION,
            id: req_id,
            op: "validate".to_owned(),
            state,
        };
        let line = self.send_and_recv(&req)?;
        let resp: ValidateResponse = parse_strict(&line)?;
        if resp.v != PROTOCOL_VERSION {
            return Err(OracleError::VersionMismatch { actual: resp.v });
        }
        if resp.id != req_id {
            return Err(OracleError::IdMismatch {
                expected: req_id,
                actual: resp.id,
            });
        }
        Ok(resp.valid)
    }

    /// Evaluates `step`, `validResult`, and `post` (`check` op).
    pub fn check<S: Serialize, E: Serialize, R: Serialize + DeserializeOwned>(
        &mut self,
        state: &S,
        event: &E,
        actual: &R,
    ) -> Result<CheckOutcome<R>, OracleError> {
        let req_id = self.next_id;
        self.next_id += 1;
        let req = CheckRequest {
            v: PROTOCOL_VERSION,
            id: req_id,
            op: "check".to_owned(),
            state,
            event,
            actual,
        };
        let line = self.send_and_recv(&req)?;
        let resp: CheckResponse<R> = parse_strict(&line)?;
        if resp.v != PROTOCOL_VERSION {
            return Err(OracleError::VersionMismatch { actual: resp.v });
        }
        if resp.id != req_id {
            return Err(OracleError::IdMismatch {
                expected: req_id,
                actual: resp.id,
            });
        }
        if !resp.valid {
            return Err(OracleError::InvalidStateOnCheck);
        }
        if !resp.expected_valid || !resp.expected_post {
            return Err(OracleError::ExpectedModelInconsistency {
                expected_valid: resp.expected_valid,
                expected_post: resp.expected_post,
            });
        }
        Ok(CheckOutcome {
            expected: resp.expected,
            actual_valid: resp.actual_valid,
            post: resp.post,
        })
    }

    fn send_and_recv<T: Serialize>(&mut self, payload: &T) -> Result<String, OracleError> {
        let encoded = serde_json::to_string(payload)
            .map_err(|e| OracleError::Channel(format!("failed to serialize request: {e}")))?;
        if encoded.len() > self.config.max_line_bytes {
            return Err(OracleError::LineTooLong {
                limit: self.config.max_line_bytes,
            });
        }
        let writer = self
            .stdin
            .as_mut()
            .ok_or_else(|| OracleError::Channel("oracle stdin already closed".to_owned()))?;
        writer.write_all(encoded.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;

        match self.line_rx.recv_timeout(self.config.timeout) {
            Ok(Ok(Some(line))) => Ok(line),
            Ok(Ok(None)) => {
                self.force_kill_and_reap();
                Err(OracleError::UnexpectedEof {
                    stderr: self.stderr_snapshot(),
                })
            }
            Ok(Err(err)) => {
                self.force_kill_and_reap();
                Err(err)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.force_kill_and_reap();
                Err(OracleError::Timeout {
                    timeout: self.config.timeout,
                    stderr: self.stderr_snapshot(),
                })
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.force_kill_and_reap();
                Err(OracleError::UnexpectedEof {
                    stderr: self.stderr_snapshot(),
                })
            }
        }
    }

    /// Returns captured stderr bytes (bounded).
    pub fn stderr_snapshot(&self) -> String {
        let guard = self.stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).into_owned()
    }

    fn force_kill_and_reap(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            if let Ok(None) = child.try_wait() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_handle.take() {
            let _ = h.join();
        }
    }

    /// Cleanly shuts down and reaps the child oracle process.
    pub fn shutdown(mut self) -> std::io::Result<()> {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.wait()?;
        }
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_handle.take() {
            let _ = h.join();
        }
        Ok(())
    }
}

impl Drop for OracleClient {
    fn drop(&mut self) {
        self.force_kill_and_reap();
    }
}

fn drain_stderr<R: Read>(mut stderr: R, buf: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 4096];
    while let Ok(n) = stderr.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_STDERR_BYTES {
            let remaining = MAX_STDERR_BYTES - guard.len();
            let to_copy = n.min(remaining);
            guard.extend_from_slice(&chunk[..to_copy]);
        }
    }
}

fn read_stdout_lines<R: Read>(
    stdout: R,
    max_line_bytes: usize,
    tx: mpsc::Sender<Result<Option<String>, OracleError>>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut raw = Vec::new();
        let read_res = {
            let mut limited = (&mut reader).take((max_line_bytes + 1) as u64);
            limited.read_until(b'\n', &mut raw)
        };
        match read_res {
            Ok(0) => {
                let _ = tx.send(Ok(None));
                break;
            }
            Ok(_) => {
                let ended_with_nl = raw.ends_with(b"\n");
                let content_len = if ended_with_nl {
                    raw.len() - 1
                } else {
                    raw.len()
                };
                if content_len > max_line_bytes {
                    let _ = tx.send(Err(OracleError::LineTooLong {
                        limit: max_line_bytes,
                    }));
                    break;
                }
                if ended_with_nl {
                    raw.pop();
                    if raw.ends_with(b"\r") {
                        raw.pop();
                    }
                }
                match String::from_utf8(raw) {
                    Ok(line) => {
                        if tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(OracleError::Channel(format!(
                            "non-UTF-8 oracle output: {e}"
                        ))));
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(Err(OracleError::Spawn(e)));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{WireResult, WireUnitEnum};
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct DummyState {
        count: String,
    }

    #[test]
    fn stub_oracle_happy_path_handshake_validate_check() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"op":"handshake"'*)
      printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
      ;;
    *'"op":"validate"'*)
      printf '{"v":1,"id":1,"valid":true}\n'
      ;;
    *'"op":"check"'*)
      printf '{"v":1,"id":2,"valid":true,"expected":{"ok":{"count":"1"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":true}\n'
      ;;
  esac
done
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();
        assert!(client.validate(&DummyState { count: "0".into() }).unwrap());
        let res: CheckOutcome<WireResult<DummyState, WireUnitEnum>> = client
            .check(
                &DummyState { count: "0".into() },
                &WireUnitEnum { tag: "Inc".into() },
                &WireResult::Ok(DummyState { count: "1".into() }),
            )
            .unwrap();
        assert!(res.actual_valid);
        assert!(res.post);
        assert_eq!(
            res.expected,
            WireResult::Ok(DummyState { count: "1".into() })
        );
        client.shutdown().unwrap();
    }

    #[test]
    fn stub_oracle_rejects_timeout_eof_bad_id_and_model_inconsistency() {
        // Timeout case
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), "sleep 2".into()];
        cfg.timeout = Duration::from_millis(80);
        let err = OracleClient::spawn(cfg).err().unwrap();
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
        assert!(matches!(err, OracleError::Timeout { .. }));

        // Handshake mismatch
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec![
            "-c".into(),
            r#"printf '{"v":1,"id":0,"ok":true,"target":"Other","ir_digest":"phase0-counter-v1"}\n'"#.into(),
        ];
        let err = OracleClient::spawn(cfg).err().unwrap();
        assert!(matches!(err, OracleError::Handshake { .. }));

        // Expected model inconsistency on check -> Exit 6
        let script = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
read -r _
printf '{"v":1,"id":1,"valid":true,"expected":{"ok":{"count":"9"}},"expectedValid":false,"expectedPost":true,"actualValid":true,"post":true}\n'
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();
        let err = client
            .check::<_, _, WireResult<DummyState, WireUnitEnum>>(
                &DummyState { count: "0".into() },
                &WireUnitEnum { tag: "Inc".into() },
                &WireResult::Ok(DummyState { count: "1".into() }),
            )
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
        assert!(matches!(
            err,
            OracleError::ExpectedModelInconsistency {
                expected_valid: false,
                expected_post: true
            }
        ));
    }

    #[test]
    fn stub_oracle_rejects_eof_line_too_long_bad_id_version_and_drains_stderr() {
        // Unexpected EOF with stderr message
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), "echo 'boom' >&2; exit 1".into()];
        let err = OracleClient::spawn(cfg).err().unwrap();
        assert!(
            matches!(err, OracleError::UnexpectedEof { ref stderr } if stderr.contains("boom"))
        );

        // Line too long
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.max_line_bytes = 32;
        cfg.args = vec![
            "-c".into(),
            r#"printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'"#
                .into(),
        ];
        let err = OracleClient::spawn(cfg).err().unwrap();
        assert!(matches!(err, OracleError::LineTooLong { limit: 32 }));

        // Bad id on validate + heavy stderr without deadlock
        let script = r#"
read -r _
i=0
while [ $i -lt 500 ]; do printf 'stderr log line %d\n' "$i" >&2; i=$((i+1)); done
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
read -r _
printf '{"v":1,"id":999,"valid":true}\n'
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();
        let err = client
            .validate(&DummyState { count: "0".into() })
            .unwrap_err();
        assert!(matches!(
            err,
            OracleError::IdMismatch {
                expected: 1,
                actual: 999
            }
        ));
        assert!(!client.stderr_snapshot().is_empty());

        // Check with valid=false -> InvalidStateOnCheck (Exit 6)
        let script = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
read -r _
printf '{"v":1,"id":1,"valid":false,"expected":{"ok":{"count":"1"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":false}\n'
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();
        let err = client
            .check::<_, _, WireResult<DummyState, WireUnitEnum>>(
                &DummyState { count: "9".into() },
                &WireUnitEnum { tag: "Inc".into() },
                &WireResult::Ok(DummyState { count: "1".into() }),
            )
            .unwrap_err();
        assert!(matches!(err, OracleError::InvalidStateOnCheck));
    }
}
