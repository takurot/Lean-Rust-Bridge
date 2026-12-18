//! Persistent Lean oracle process IPC client and exit code definitions.

use crate::protocol::{
    CheckRequest, CheckResponse, HandshakeRequest, HandshakeResponse, ValidateRequest,
    ValidateResponse, DEFAULT_ORACLE_TIMEOUT_MS, DEFAULT_TEST_TIMEOUT_MS, MAX_LINE_BYTES,
    PROTOCOL_VERSION,
};
use crate::strict_json::{parse_strict, StrictJsonError};
use crate::value::{compare_outcome, ConformanceComparison, ToCanonicalResult};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use thiserror::Error;

const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Exit codes defined in `docs/SPEC.md` §8 (`0..=7`) plus `SpecGuardViolation` (`8`).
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
    SpecGuardViolation = 8,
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
    pub test_timeout: Duration,
    pub max_line_bytes: usize,
}

impl OracleConfig {
    /// Builds a config with spec defaults (`5s` per-request timeout, `120s` session budget, `1 MiB` max line).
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
            timeout: Duration::from_millis(DEFAULT_ORACLE_TIMEOUT_MS),
            test_timeout: Duration::from_millis(DEFAULT_TEST_TIMEOUT_MS),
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
    #[error("oracle test budget timed out after {timeout:?}; stderr={stderr}")]
    TestTimeout { timeout: Duration, stderr: String },
    #[error("failed to write to oracle stdin: {reason}; stderr={stderr}")]
    WriteFailed { reason: String, stderr: String },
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
    started_at: Instant,
    poisoned: bool,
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
            started_at: Instant::now(),
            poisoned: false,
        };

        client.perform_handshake()?;
        Ok(client)
    }

    /// Returns the OS process ID of the active oracle child, or `None` after reaping/shutdown.
    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn fail_fatal<T>(&mut self, err: OracleError) -> Result<T, OracleError> {
        self.poison_and_reap();
        Err(err)
    }

    fn next_request_id(&mut self) -> Result<u64, OracleError> {
        if self.poisoned {
            return Err(OracleError::Channel(
                "oracle client is poisoned after a prior fatal error".to_owned(),
            ));
        }
        let req_id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or_else(|| {
            self.poison_and_reap();
            OracleError::Channel("request id overflow".to_owned())
        })?;
        Ok(req_id)
    }

    fn perform_handshake(&mut self) -> Result<(), OracleError> {
        let req = HandshakeRequest::new(self.config.target.clone(), self.config.ir_digest.clone());
        let line = self.send_and_recv(&req)?;
        let resp: HandshakeResponse = match parse_strict(&line) {
            Ok(resp) => resp,
            Err(e) => return self.fail_fatal(e.into()),
        };
        if resp.v != PROTOCOL_VERSION {
            return self.fail_fatal(OracleError::VersionMismatch { actual: resp.v });
        }
        if resp.id != 0 {
            return self.fail_fatal(OracleError::IdMismatch {
                expected: 0,
                actual: resp.id,
            });
        }
        if !resp.ok || resp.target != self.config.target || resp.ir_digest != self.config.ir_digest
        {
            return self.fail_fatal(OracleError::Handshake {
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
        let req_id = self.next_request_id()?;
        let req = ValidateRequest {
            v: PROTOCOL_VERSION,
            id: req_id,
            op: "validate".to_owned(),
            state,
        };
        let line = self.send_and_recv(&req)?;
        let resp: ValidateResponse = match parse_strict(&line) {
            Ok(resp) => resp,
            Err(e) => return self.fail_fatal(e.into()),
        };
        if resp.v != PROTOCOL_VERSION {
            return self.fail_fatal(OracleError::VersionMismatch { actual: resp.v });
        }
        if resp.id != req_id {
            return self.fail_fatal(OracleError::IdMismatch {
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
        let req_id = self.next_request_id()?;
        let req = CheckRequest {
            v: PROTOCOL_VERSION,
            id: req_id,
            op: "check".to_owned(),
            state,
            event,
            actual,
        };
        let line = self.send_and_recv(&req)?;
        let resp: CheckResponse<R> = match parse_strict(&line) {
            Ok(resp) => resp,
            Err(e) => return self.fail_fatal(e.into()),
        };
        if resp.v != PROTOCOL_VERSION {
            return self.fail_fatal(OracleError::VersionMismatch { actual: resp.v });
        }
        if resp.id != req_id {
            return self.fail_fatal(OracleError::IdMismatch {
                expected: req_id,
                actual: resp.id,
            });
        }
        if !resp.valid {
            return self.fail_fatal(OracleError::InvalidStateOnCheck);
        }
        if !resp.expected_valid || !resp.expected_post {
            return self.fail_fatal(OracleError::ExpectedModelInconsistency {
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

    /// Evaluates `check` and classifies conformance using canonical value comparison.
    pub fn check_canonical<S: Serialize, E: Serialize, R>(
        &mut self,
        state: &S,
        event: &E,
        actual: &R,
    ) -> Result<(CheckOutcome<R>, ConformanceComparison), OracleError>
    where
        R: Serialize + DeserializeOwned + ToCanonicalResult,
    {
        let outcome = self.check(state, event, actual)?;
        let comparison = compare_outcome(
            &outcome.expected.to_canonical_result(),
            &actual.to_canonical_result(),
            outcome.actual_valid,
            outcome.post,
        );
        Ok((outcome, comparison))
    }

    fn send_and_recv<T: Serialize>(&mut self, payload: &T) -> Result<String, OracleError> {
        if self.poisoned {
            return Err(OracleError::Channel(
                "oracle client is poisoned after a prior fatal error".to_owned(),
            ));
        }
        let encoded = match serde_json::to_string(payload) {
            Ok(s) => s,
            Err(e) => {
                return self.fail_fatal(OracleError::Channel(format!(
                    "failed to serialize request: {e}"
                )));
            }
        };
        if encoded.len() > self.config.max_line_bytes {
            return self.fail_fatal(OracleError::LineTooLong {
                limit: self.config.max_line_bytes,
            });
        }

        let elapsed = self.started_at.elapsed();
        let remaining = self.config.test_timeout.saturating_sub(elapsed);
        if remaining.is_zero() {
            self.poison_and_reap();
            return Err(OracleError::TestTimeout {
                timeout: self.config.test_timeout,
                stderr: self.stderr_snapshot(),
            });
        }
        let op_timeout = self.config.timeout.min(remaining);

        let write_res = match self.stdin.as_mut() {
            Some(writer) => writer
                .write_all(encoded.as_bytes())
                .and_then(|()| writer.write_all(b"\n"))
                .and_then(|()| writer.flush()),
            None => {
                return self.fail_fatal(OracleError::Channel(
                    "oracle stdin already closed".to_owned(),
                ));
            }
        };
        if let Err(e) = write_res {
            self.poison_and_reap();
            return Err(OracleError::WriteFailed {
                reason: e.to_string(),
                stderr: self.stderr_snapshot(),
            });
        }

        match self.line_rx.recv_timeout(op_timeout) {
            Ok(Ok(Some(line))) => Ok(line),
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                self.poison_and_reap();
                Err(OracleError::UnexpectedEof {
                    stderr: self.stderr_snapshot(),
                })
            }
            Ok(Err(err)) => {
                self.poison_and_reap();
                Err(err)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.poison_and_reap();
                let stderr = self.stderr_snapshot();
                if remaining < self.config.timeout
                    || self.started_at.elapsed() >= self.config.test_timeout
                {
                    Err(OracleError::TestTimeout {
                        timeout: self.config.test_timeout,
                        stderr,
                    })
                } else {
                    Err(OracleError::Timeout {
                        timeout: self.config.timeout,
                        stderr,
                    })
                }
            }
        }
    }

    /// Returns captured stderr bytes (bounded).
    pub fn stderr_snapshot(&self) -> String {
        let guard = self.stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).into_owned()
    }

    fn poison_and_reap(&mut self) {
        self.poisoned = true;
        self.force_kill_and_reap();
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

    /// Cleanly shuts down and reaps the child oracle process within a bounded grace period.
    pub fn shutdown(mut self) -> std::io::Result<()> {
        self.poisoned = true;
        self.stdin.take();
        let mut timed_out_grace = None;
        if let Some(mut child) = self.child.take() {
            let grace = self.config.timeout.min(Duration::from_secs(2));
            let deadline = Instant::now() + grace;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            timed_out_grace = Some(grace);
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        if let Some(h) = self.reader_handle.take() {
                            let _ = h.join();
                        }
                        if let Some(h) = self.stderr_handle.take() {
                            let _ = h.join();
                        }
                        return Err(err);
                    }
                }
            }
        }
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_handle.take() {
            let _ = h.join();
        }
        if let Some(grace) = timed_out_grace {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("oracle did not exit within {grace:?} during shutdown; killed"),
            ));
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
        cfg.args = vec!["-c".into(), "read -r _; echo 'boom' >&2; exit 1".into()];
        let err = OracleClient::spawn(cfg).err().unwrap();
        assert!(
            matches!(err, OracleError::UnexpectedEof { ref stderr } if stderr.contains("boom"))
        );

        // Line too long
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.max_line_bytes = 32;
        cfg.args = vec![
            "-c".into(),
            r#"read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'"#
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
        assert!(client.child_pid().is_none());
    }

    #[test]
    fn check_canonical_classifies_match_and_mismatch() {
        use crate::strict_json::u8_str;
        use crate::value::{CanonicalValue, ConformanceFailureCode, ToCanonicalValue};
        use std::collections::BTreeMap;

        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        struct U8State {
            #[serde(with = "u8_str")]
            count: u8,
        }

        impl ToCanonicalValue for U8State {
            fn to_canonical_value(&self) -> CanonicalValue {
                let mut m = BTreeMap::new();
                m.insert("count".to_owned(), CanonicalValue::U8(self.count));
                CanonicalValue::Struct(m)
            }
        }

        let script = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
read -r _
printf '{"v":1,"id":1,"valid":true,"expected":{"ok":{"count":"1"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":true}\n'
read -r _
printf '{"v":1,"id":2,"valid":true,"expected":{"ok":{"count":"1"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":false}\n'
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();

        let (out1, cmp1) = client
            .check_canonical(
                &U8State { count: 0 },
                &WireUnitEnum { tag: "Inc".into() },
                &WireResult::<U8State, WireUnitEnum>::Ok(U8State { count: 1 }),
            )
            .unwrap();
        assert!(out1.post);
        assert!(cmp1.is_match());

        let (out2, cmp2) = client
            .check_canonical(
                &U8State { count: 0 },
                &WireUnitEnum { tag: "Inc".into() },
                &WireResult::<U8State, WireUnitEnum>::Ok(U8State { count: 1 }),
            )
            .unwrap();
        assert!(!out2.post);
        assert_eq!(
            cmp2.failure_code(),
            Some(ConformanceFailureCode::PostconditionViolation)
        );
        client.shutdown().unwrap();
    }

    #[test]
    fn hardens_test_timeout_fatal_poison_write_failed_and_shutdown_grace() {
        use std::io::ErrorKind;

        // 1) test_timeout fires when total budget < op timeout
        let script_budget = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
exec sleep 2
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script_budget.into()];
        cfg.timeout = Duration::from_secs(2);
        cfg.test_timeout = Duration::from_millis(80);
        let mut client = OracleClient::spawn(cfg).unwrap();
        let pid = client.child_pid().expect("active child pid");
        let err = client
            .validate(&DummyState { count: "0".into() })
            .unwrap_err();
        assert!(matches!(err, OracleError::TestTimeout { .. }));
        assert_eq!(err.exit_code(), ExitCode::RuntimeOrIpcError);
        assert!(client.child_pid().is_none());
        let after_poison = client
            .validate(&DummyState { count: "0".into() })
            .unwrap_err();
        assert!(matches!(after_poison, OracleError::Channel(_)));
        #[cfg(unix)]
        {
            let status = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(!status.success(), "timed-out child {pid} must be reaped");
        }

        // 2) fatal protocol error poisons client and reaps child
        let script_proto = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
read -r _
printf '{"v":1,"id":999,"valid":true}\n'
exec sleep 2
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script_proto.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();
        let pid = client.child_pid().unwrap();
        let err = client
            .validate(&DummyState { count: "0".into() })
            .unwrap_err();
        assert!(matches!(err, OracleError::IdMismatch { .. }));
        assert!(client.child_pid().is_none());
        assert!(matches!(
            client.validate(&DummyState { count: "0".into() }),
            Err(OracleError::Channel(_))
        ));
        #[cfg(unix)]
        {
            let status = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(!status.success(), "poisoned child {pid} must be reaped");
        }

        // 3) shutdown kills hung child ignoring EOF after grace period and reaps PID
        let script_hang_eof = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
exec sleep 5
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script_hang_eof.into()];
        cfg.timeout = Duration::from_millis(80);
        let client = OracleClient::spawn(cfg).unwrap();
        let pid = client.child_pid().unwrap();
        let shutdown_err = client.shutdown().unwrap_err();
        assert_eq!(shutdown_err.kind(), ErrorKind::TimedOut);
        #[cfg(unix)]
        {
            let status = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(
                !status.success(),
                "hung shutdown child {pid} must be reaped"
            );
        }

        // 4) WriteFailed when child closes stdin / exits before second write
        let script_broken_pipe = r#"
read -r _
printf '{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"phase0-counter-v1"}\n'
exit 0
"#;
        let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
        cfg.args = vec!["-c".into(), script_broken_pipe.into()];
        let mut client = OracleClient::spawn(cfg).unwrap();
        // Wait briefly so child exits cleanly before we write a large payload exceeding pipe buffer
        thread::sleep(Duration::from_millis(50));
        let large_state = DummyState {
            count: "x".repeat(4096),
        };
        let err = client.validate(&large_state).unwrap_err();
        assert!(
            matches!(
                err,
                OracleError::WriteFailed { .. } | OracleError::UnexpectedEof { .. }
            ),
            "unexpected error variant: {err:?}"
        );
    }

    #[test]
    fn response_metadata_errors_are_fatal_for_each_operation() {
        let hello = serde_json::json!({
            "v": 1, "id": 0, "ok": true, "target": "Counter", "ir_digest": "phase0-counter-v1"
        });
        let spawn = |handshake: &serde_json::Value, reply: Option<&serde_json::Value>| {
            let mut cfg = OracleConfig::new("sh", "Counter", "phase0-counter-v1");
            let mut script = format!("read -r _\nprintf '%s\\n' '{handshake}'\n");
            if let Some(reply) = reply {
                script.push_str(&format!("read -r _\nprintf '%s\\n' '{reply}'\n"));
            }
            cfg.args = vec!["-c".into(), script];
            OracleClient::spawn(cfg)
        };
        for (field, value, expected) in [
            (
                "v",
                serde_json::json!(2),
                OracleError::VersionMismatch { actual: 2 },
            ),
            (
                "id",
                serde_json::json!(7),
                OracleError::IdMismatch {
                    expected: 0,
                    actual: 7,
                },
            ),
            (
                "target",
                serde_json::json!("Other"),
                OracleError::Handshake {
                    reason: String::new(),
                },
            ),
            (
                "ir_digest",
                serde_json::json!("wrong-digest"),
                OracleError::Handshake {
                    reason: String::new(),
                },
            ),
        ] {
            let mut invalid = hello.clone();
            invalid[field] = value;
            let error = spawn(&invalid, None).err().expect("invalid handshake");
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{error}"
            );
        }

        let state = DummyState { count: "0".into() };
        let mut client = spawn(
            &hello,
            Some(&serde_json::json!({"v":2,"id":1,"valid":true})),
        )
        .unwrap();
        assert!(matches!(
            client.validate(&state),
            Err(OracleError::VersionMismatch { actual: 2 })
        ));
        assert!(client.child_pid().is_none());

        let event = WireUnitEnum { tag: "Inc".into() };
        let actual: WireResult<DummyState, WireUnitEnum> =
            WireResult::Ok(DummyState { count: "1".into() });
        for (field, value, expected) in [
            (
                "v",
                serde_json::json!(2),
                OracleError::VersionMismatch { actual: 2 },
            ),
            (
                "id",
                serde_json::json!(7),
                OracleError::IdMismatch {
                    expected: 1,
                    actual: 7,
                },
            ),
            (
                "expectedPost",
                serde_json::json!(false),
                OracleError::ExpectedModelInconsistency {
                    expected_valid: true,
                    expected_post: false,
                },
            ),
        ] {
            let mut response = serde_json::json!({
                "v": 1, "id": 1, "valid": true, "expected": actual,
                "expectedValid": true, "expectedPost": true, "actualValid": true, "post": true
            });
            response[field] = value;
            let mut client = spawn(&hello, Some(&response)).unwrap();
            let error = client.check(&state, &event, &actual).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{error}"
            );
            assert!(client.child_pid().is_none());
        }
    }

    #[test]
    fn stream_framing_accepts_crlf_and_final_line_and_rejects_oversize() {
        let (tx, rx) = mpsc::channel();
        read_stdout_lines(&b"first\r\nlast"[..], 6, tx);
        assert_eq!(rx.recv().unwrap().unwrap().as_deref(), Some("first"));
        assert_eq!(rx.recv().unwrap().unwrap().as_deref(), Some("last"));
        assert!(rx.recv().unwrap().unwrap().is_none());

        let (tx, rx) = mpsc::channel();
        read_stdout_lines(&b"123456789"[..], 4, tx);
        assert!(matches!(
            rx.recv().unwrap(),
            Err(OracleError::LineTooLong { limit: 4 })
        ));
        assert!(rx.recv().is_err());
    }

    #[test]
    fn stderr_diagnostics_are_capped_even_after_a_full_read() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let noise = vec![b'x'; MAX_STDERR_BYTES + 4096];
        drain_stderr(noise.as_slice(), Arc::clone(&buffer));
        assert_eq!(
            buffer.lock().unwrap().as_slice(),
            &noise[..MAX_STDERR_BYTES]
        );
    }

    #[test]
    fn exit_code_numeric_values_match_spec() {
        assert_eq!(ExitCode::Success.as_i32(), 0);
        assert_eq!(ExitCode::Drift.as_i32(), 1);
        assert_eq!(ExitCode::ProofAuditFailure.as_i32(), 2);
        assert_eq!(ExitCode::ConformanceFailure.as_i32(), 3);
        assert_eq!(ExitCode::ConfigOrSyntaxError.as_i32(), 4);
        assert_eq!(ExitCode::RustCompileError.as_i32(), 5);
        assert_eq!(ExitCode::RuntimeOrIpcError.as_i32(), 6);
        assert_eq!(ExitCode::InsufficientCases.as_i32(), 7);
        assert_eq!(ExitCode::SpecGuardViolation.as_i32(), 8);
    }
}
