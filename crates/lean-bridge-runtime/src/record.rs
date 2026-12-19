//! Counterexample (`case.json`) and completion record schemas, atomic persistence, and verification.

use crate::coverage::CoverageReport;
use crate::oracle::ExitCode;
use crate::strict_json::{parse_strict, u64_str, StrictJsonError};
use crate::value::{CanonicalResult, ConformanceFailureCode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

/// Current schema version for `case.json` and `completion.json`.
pub const RECORD_SCHEMA_VERSION: u32 = 1;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Machine-readable classification for harness failures (`ExitCode::ConformanceFailure` = 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HarnessFailureCode {
    ResultTagMismatch,
    ResultValueMismatch,
    InvariantViolation,
    PostconditionViolation,
    RustPanic,
    FixtureModelMismatch,
}

impl HarnessFailureCode {
    /// Returns the uppercase identifier used in reports and `case.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResultTagMismatch => "RESULT_TAG_MISMATCH",
            Self::ResultValueMismatch => "RESULT_VALUE_MISMATCH",
            Self::InvariantViolation => "INVARIANT_VIOLATION",
            Self::PostconditionViolation => "POSTCONDITION_VIOLATION",
            Self::RustPanic => "RUST_PANIC",
            Self::FixtureModelMismatch => "FIXTURE_MODEL_MISMATCH",
        }
    }
}

impl fmt::Display for HarnessFailureCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ConformanceFailureCode> for HarnessFailureCode {
    fn from(code: ConformanceFailureCode) -> Self {
        match code {
            ConformanceFailureCode::ResultTagMismatch => Self::ResultTagMismatch,
            ConformanceFailureCode::ResultValueMismatch => Self::ResultValueMismatch,
            ConformanceFailureCode::InvariantViolation => Self::InvariantViolation,
            ConformanceFailureCode::PostconditionViolation => Self::PostconditionViolation,
        }
    }
}

/// Execution phase that produced a recorded counterexample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseStage {
    Fixtures,
    Proptest,
    Exhaustive,
    Trace,
}

/// Maximum supported trace length, including for saved cases.
pub const MAX_TRACE_EVENTS: usize = 64;

/// How a trace proceeds after both transitions return the same error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceErrorPolicy {
    KeepState,
    Stop,
}

/// The event envelope used by trace counterexamples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceInput<E> {
    pub events: Vec<E>,
    pub on_error: TraceErrorPolicy,
    /// Zero-based index into events.
    pub failed_step: usize,
    pub step_state: serde_json::Value,
}

impl<E> TraceInput<E> {
    pub fn has_valid_bounds(&self) -> bool {
        self.events.len() <= MAX_TRACE_EVENTS && self.failed_step < self.events.len()
    }
}

/// State/Event pair captured for a regression or generated test input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseInput {
    pub state: serde_json::Value,
    pub event: serde_json::Value,
}

/// Panic payload wrapper enforcing `deny_unknown_fields` inside `{"panic": {"message": ...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanicDetail {
    pub message: String,
}

/// Externally tagged actual transition outcome recorded in `case.json`.
///
/// Serializes strictly as `{"ok": ...}`, `{"err": ...}`, or `{"panic": {"message": "..."}}`
/// so Rust panics are never disguised as `Err` results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RecordedActual {
    Ok(serde_json::Value),
    Err(serde_json::Value),
    Panic(PanicDetail),
}

impl RecordedActual {
    /// Builds a `{"panic": {"message": ...}}` record entry.
    pub fn panic(message: impl Into<String>) -> Self {
        Self::Panic(PanicDetail {
            message: message.into(),
        })
    }

    /// Converts a canonical Rust transition result into `{"ok": ...}` or `{"err": ...}`.
    pub fn from_canonical_result(result: &CanonicalResult) -> Self {
        match result {
            CanonicalResult::Ok(v) => Self::Ok(v.to_json_value()),
            CanonicalResult::Err(e) => Self::Err(e.to_json_value()),
        }
    }
}

/// Counts of Rust execution outcomes observed across executed valid cases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultCounts {
    pub ok: usize,
    pub err: usize,
    pub panic: usize,
}

/// Counterexample artifact written to `target/lean-bridge/run-<id>/case.json`.
///
/// Always includes all 10 required fields from `docs/SPEC.md` §7.2 (`expected` is serialized
/// as `null` on `RUST_PANIC` rather than omitted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CounterexampleRecord {
    pub schema_version: u32,
    pub target_id: String,
    pub run_id: String,
    pub ir_digest: String,
    pub stage: CaseStage,
    pub failure_code: HarnessFailureCode,
    pub original_input: CaseInput,
    pub shrunk_input: CaseInput,
    pub shrink_steps: usize,
    pub expected: Option<serde_json::Value>,
    pub fixture_expected: Option<serde_json::Value>,
    pub actual: RecordedActual,
    pub invariant_passed: bool,
    pub postcondition_passed: bool,
    #[serde(with = "u64_str")]
    pub seed: u64,
    pub rng_algorithm: String,
    pub dependency_versions: BTreeMap<String, String>,
}

/// Completeness of the configured-domain scan supporting an uncovered report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncoveredScanStatus {
    Complete,
    ScanLimit,
    EnumerationUnavailable,
}

/// Bounded observations of untested inputs from one verification run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UncoveredReport {
    pub schema_version: u32,
    pub target_id: String,
    pub run_id: String,
    pub ir_digest: String,
    pub scan_status: UncoveredScanStatus,
    pub configured_pairs: Option<String>,
    pub scanned_pairs: usize,
    pub missing_pairs: Option<usize>,
    pub invariant_excluded_pairs: Option<usize>,
    pub missing_examples: Vec<CaseInput>,
    pub examples_truncated: bool,
    pub unobserved_state_boundaries: Vec<String>,
    pub boundaries_truncated: bool,
    pub unobserved_event_boundaries: Vec<String>,
    pub event_boundaries_truncated: bool,
    pub unobserved_errors: Vec<String>,
    pub errors_truncated: bool,
}

/// Run completion artifact written atomically to `target/lean-bridge/run-<id>/completion.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionRecord {
    pub schema_version: u32,
    pub target_id: String,
    pub run_id: String,
    pub ir_digest: String,
    pub exit_code: i32,
    pub passed: bool,
    pub fixture_cases_executed: usize,
    pub random_valid_cases_executed: usize,
    pub random_rejected_cases: usize,
    #[serde(default)]
    pub exhaustive_valid_cases_executed: usize,
    #[serde(default)]
    pub exhaustive_rejected_cases: usize,
    pub event_counts: BTreeMap<String, usize>,
    pub result_counts: ResultCounts,
    pub duration_ms: u64,
    #[serde(with = "u64_str")]
    pub seed: u64,
    pub rng_algorithm: String,
    pub failure_code: Option<HarnessFailureCode>,
    pub case_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<CoverageReport>,
}

/// Errors raised during artifact ID validation, serialization, atomic writes, or completion checks.
#[derive(Debug, Error)]
pub enum RecordError {
    #[error("invalid artifact {label} '{value}': {reason}")]
    InvalidArtifactId {
        label: &'static str,
        value: String,
        reason: String,
    },
    #[error("missing completion record at {0}")]
    MissingCompletionRecord(PathBuf),
    #[error("missing counterexample record at {0}")]
    MissingCounterexampleRecord(PathBuf),
    #[error("failed reading or writing artifact {path}: {reason}")]
    Io { path: PathBuf, reason: String },
    #[error("failed to serialize record JSON: {0}")]
    Serialize(String),
    #[error("invalid record JSON: {0}")]
    Json(#[from] StrictJsonError),
    #[error("completion record verification mismatch: {0}")]
    CompletionMismatch(String),
    #[error("counterexample record verification mismatch: {0}")]
    CounterexampleMismatch(String),
}

impl RecordError {
    /// Invalid identifiers map to Exit 4; missing/corrupt/mismatched records and I/O map to Exit 6.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::InvalidArtifactId { .. } => ExitCode::ConfigOrSyntaxError,
            Self::MissingCompletionRecord(_)
            | Self::MissingCounterexampleRecord(_)
            | Self::Io { .. }
            | Self::Serialize(_)
            | Self::Json(_)
            | Self::CompletionMismatch(_)
            | Self::CounterexampleMismatch(_) => ExitCode::RuntimeOrIpcError,
        }
    }
}

/// Validates that `value` is a safe single path-component identifier (`run_id` / `target_id`).
pub fn validate_safe_artifact_id(label: &'static str, value: &str) -> Result<(), RecordError> {
    if value.is_empty() {
        return Err(RecordError::InvalidArtifactId {
            label,
            value: value.to_owned(),
            reason: "must be non-empty".to_owned(),
        });
    }
    if value == "." || value == ".." {
        return Err(RecordError::InvalidArtifactId {
            label,
            value: value.to_owned(),
            reason: "dot segments are forbidden".to_owned(),
        });
    }
    if value.contains('/') || value.contains('\\') || value.contains('\0') {
        return Err(RecordError::InvalidArtifactId {
            label,
            value: value.to_owned(),
            reason: "path separators and NUL bytes are forbidden".to_owned(),
        });
    }
    Ok(())
}

/// Validates that `ir_digest` is non-empty before writing completion/counterexample artifacts.
pub fn validate_non_empty_digest(ir_digest: &str) -> Result<(), RecordError> {
    if ir_digest.trim().is_empty() {
        return Err(RecordError::InvalidArtifactId {
            label: "ir_digest",
            value: ir_digest.to_owned(),
            reason: "must be non-empty".to_owned(),
        });
    }
    Ok(())
}

/// Builds dependency version metadata, always recording `lean-bridge-runtime` plus caller entries.
pub fn build_dependency_versions(extra: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut versions = extra.clone();
    versions.insert(
        "lean-bridge-runtime".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    versions
}

/// Returns `<artifact_dir>/run-<run_id>` after validating `run_id`.
pub fn run_dir(artifact_dir: &Path, run_id: &str) -> Result<PathBuf, RecordError> {
    validate_safe_artifact_id("run_id", run_id)?;
    Ok(artifact_dir.join(format!("run-{run_id}")))
}

/// Returns `<artifact_dir>/run-<run_id>/case.json`.
pub fn case_json_path(artifact_dir: &Path, run_id: &str) -> Result<PathBuf, RecordError> {
    Ok(run_dir(artifact_dir, run_id)?.join("case.json"))
}

/// Returns `<artifact_dir>/run-<run_id>/completion.json`.
pub fn completion_json_path(artifact_dir: &Path, run_id: &str) -> Result<PathBuf, RecordError> {
    Ok(run_dir(artifact_dir, run_id)?.join("completion.json"))
}

/// Atomically writes `value` as pretty UTF-8 JSON to `path` via a sibling temporary file.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), RecordError> {
    let parent = path.parent().ok_or_else(|| RecordError::Io {
        path: path.to_path_buf(),
        reason: "artifact path has no parent directory".to_owned(),
    })?;
    fs::create_dir_all(parent).map_err(|e| RecordError::Io {
        path: parent.to_path_buf(),
        reason: e.to_string(),
    })?;

    let mut bytes =
        serde_json::to_vec_pretty(value).map_err(|e| RecordError::Serialize(e.to_string()))?;
    bytes.push(b'\n');

    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_data()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(RecordError::Io {
            path: path.to_path_buf(),
            reason: err.to_string(),
        });
    }
    Ok(())
}

/// Loads and validates a fresh `completion.json` matching `target_id`, `run_id`, and `ir_digest`.
///
/// Missing, corrupt, or mismatched records map to `ExitCode::RuntimeOrIpcError` (Exit 6).
pub fn verify_completion_record(
    path: &Path,
    expected_target_id: &str,
    expected_run_id: &str,
    expected_ir_digest: &str,
) -> Result<CompletionRecord, RecordError> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(RecordError::MissingCompletionRecord(path.to_path_buf()));
        }
        Err(e) => {
            return Err(RecordError::Io {
                path: path.to_path_buf(),
                reason: e.to_string(),
            });
        }
    };

    let record: CompletionRecord = parse_strict(&raw)?;
    if record.schema_version != RECORD_SCHEMA_VERSION {
        return Err(RecordError::CompletionMismatch(format!(
            "unsupported schema_version {} (expected {RECORD_SCHEMA_VERSION})",
            record.schema_version
        )));
    }
    if record.target_id != expected_target_id {
        return Err(RecordError::CompletionMismatch(format!(
            "target_id '{}' does not match expected '{}'",
            record.target_id, expected_target_id
        )));
    }
    if record.run_id != expected_run_id {
        return Err(RecordError::CompletionMismatch(format!(
            "run_id '{}' does not match expected '{}'",
            record.run_id, expected_run_id
        )));
    }
    if record.ir_digest != expected_ir_digest {
        return Err(RecordError::CompletionMismatch(format!(
            "ir_digest '{}' does not match expected '{}'",
            record.ir_digest, expected_ir_digest
        )));
    }
    if !(0..=7).contains(&record.exit_code) {
        return Err(RecordError::CompletionMismatch(format!(
            "invalid exit_code {} (expected 0..=7)",
            record.exit_code
        )));
    }
    let expected_passed = record.exit_code == 0;
    if record.passed != expected_passed {
        return Err(RecordError::CompletionMismatch(format!(
            "passed={} contradicts exit_code={}",
            record.passed, record.exit_code
        )));
    }
    Ok(record)
}

/// Loads and validates a `case.json` counterexample record using strict JSON rules.
pub fn load_counterexample_record(path: &Path) -> Result<CounterexampleRecord, RecordError> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(RecordError::MissingCounterexampleRecord(path.to_path_buf()));
        }
        Err(e) => {
            return Err(RecordError::Io {
                path: path.to_path_buf(),
                reason: e.to_string(),
            });
        }
    };
    let record: CounterexampleRecord = parse_strict(&raw)?;
    if record.schema_version != RECORD_SCHEMA_VERSION {
        return Err(RecordError::CounterexampleMismatch(format!(
            "unsupported schema_version {} (expected {RECORD_SCHEMA_VERSION})",
            record.schema_version
        )));
    }
    if record.stage == CaseStage::Trace {
        let original: TraceInput<serde_json::Value> =
            parse_strict(&record.original_input.event.to_string())?;
        let shrunk: TraceInput<serde_json::Value> =
            parse_strict(&record.shrunk_input.event.to_string())?;
        if !original.has_valid_bounds()
            || !shrunk.has_valid_bounds()
            || original.on_error != shrunk.on_error
            || record.fixture_expected.is_some()
            || record.failure_code == HarnessFailureCode::FixtureModelMismatch
        {
            return Err(RecordError::CounterexampleMismatch(
                "invalid trace length, failure index, error policy, or fixture metadata".to_owned(),
            ));
        }
    }
    Ok(record)
}

/// Loads and verifies that `case.json` matches `target_id`, `run_id`, and `ir_digest`.
pub fn verify_counterexample_record(
    path: &Path,
    expected_target_id: &str,
    expected_run_id: &str,
    expected_ir_digest: &str,
) -> Result<CounterexampleRecord, RecordError> {
    let record = load_counterexample_record(path)?;
    if record.target_id != expected_target_id {
        return Err(RecordError::CounterexampleMismatch(format!(
            "target_id '{}' does not match expected '{}'",
            record.target_id, expected_target_id
        )));
    }
    if record.run_id != expected_run_id {
        return Err(RecordError::CounterexampleMismatch(format!(
            "run_id '{}' does not match expected '{}'",
            record.run_id, expected_run_id
        )));
    }
    if record.ir_digest != expected_ir_digest {
        return Err(RecordError::CounterexampleMismatch(format!(
            "ir_digest '{}' does not match expected '{}'",
            record.ir_digest, expected_ir_digest
        )));
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;

    fn sample_completion(run_id: &str) -> CompletionRecord {
        CompletionRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            run_id: run_id.to_owned(),
            ir_digest: "abc123".to_owned(),
            exit_code: 0,
            passed: true,
            fixture_cases_executed: 2,
            random_valid_cases_executed: 100,
            random_rejected_cases: 5,
            exhaustive_valid_cases_executed: 0,
            exhaustive_rejected_cases: 0,
            event_counts: BTreeMap::from([("Inc".to_owned(), 52), ("Dec".to_owned(), 50)]),
            result_counts: ResultCounts {
                ok: 90,
                err: 12,
                panic: 0,
            },
            duration_ms: 17,
            seed: 9_007_199_254_740_993,
            rng_algorithm: "ChaCha".to_owned(),
            failure_code: None,
            case_file: None,
            coverage: None,
        }
    }

    #[test]
    fn counterexample_and_actual_enforce_strict_schema_and_all_10_fields() {
        let mut deps = BTreeMap::new();
        deps.insert("proptest".to_owned(), "1.12.0".to_owned());
        let record = CounterexampleRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            run_id: "17".to_owned(),
            ir_digest: "deadbeef".to_owned(),
            stage: CaseStage::Proptest,
            failure_code: HarnessFailureCode::RustPanic,
            original_input: CaseInput {
                state: serde_json::json!({"count":"3"}),
                event: serde_json::json!({"tag":"Inc"}),
            },
            shrunk_input: CaseInput {
                state: serde_json::json!({"count":"3"}),
                event: serde_json::json!({"tag":"Inc"}),
            },
            shrink_steps: 0,
            expected: None,
            fixture_expected: None,
            actual: RecordedActual::panic("index out of bounds"),
            invariant_passed: false,
            postcondition_passed: false,
            seed: 18_446_744_073_709_551_615,
            rng_algorithm: "ChaCha".to_owned(),
            dependency_versions: build_dependency_versions(&deps),
        };

        let json_str = serde_json::to_string_pretty(&record).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        // Verify all 10 SPEC §7.2 keys exist in serialized JSON, including `"expected": null`
        for required_key in [
            "original_input",
            "shrunk_input",
            "expected",
            "actual",
            "failure_code",
            "seed",
            "rng_algorithm",
            "dependency_versions",
            "target_id",
            "ir_digest",
        ] {
            assert!(
                val.get(required_key).is_some(),
                "missing required key {required_key}"
            );
        }
        assert!(val["expected"].is_null());
        assert_eq!(val["failure_code"], "RUST_PANIC");
        assert_eq!(val["actual"]["panic"]["message"], "index out of bounds");
        assert_eq!(val["seed"], "18446744073709551615");

        let roundtrip: CounterexampleRecord = parse_strict(&json_str).unwrap();
        assert_eq!(roundtrip, record);

        // Legacy completion.json without P2-7 fields still deserializes cleanly
        let legacy = r#"{"schema_version":1,"target_id":"Counter","run_id":"1","ir_digest":"abc","exit_code":0,"passed":true,"fixture_cases_executed":2,"random_valid_cases_executed":10,"random_rejected_cases":0,"event_counts":{},"result_counts":{"ok":12,"err":0,"panic":0},"duration_ms":1,"seed":"42","rng_algorithm":"ChaCha","failure_code":null,"case_file":null}"#;
        let legacy_parsed: CompletionRecord = parse_strict(legacy).unwrap();
        assert_eq!(legacy_parsed.exhaustive_valid_cases_executed, 0);
        assert_eq!(legacy_parsed.coverage, None);

        let tmp_case = TestTempDir::new("p1-6a-case-verify");
        let cpath = case_json_path(tmp_case.path(), "17").unwrap();
        let missing_case =
            verify_counterexample_record(&cpath, "Counter", "17", "deadbeef").unwrap_err();
        assert_eq!(missing_case.exit_code(), ExitCode::RuntimeOrIpcError);
        assert!(matches!(
            missing_case,
            RecordError::MissingCounterexampleRecord(_)
        ));

        write_json_atomic(&cpath, &record).unwrap();
        assert_eq!(load_counterexample_record(&cpath).unwrap(), record);
        assert_eq!(
            verify_counterexample_record(&cpath, "Counter", "17", "deadbeef").unwrap(),
            record
        );
        for (target, run, digest) in [
            ("Other", "17", "deadbeef"),
            ("Counter", "18", "deadbeef"),
            ("Counter", "17", "wrong"),
        ] {
            let mm = verify_counterexample_record(&cpath, target, run, digest).unwrap_err();
            assert_eq!(mm.exit_code(), ExitCode::RuntimeOrIpcError);
            assert!(matches!(mm, RecordError::CounterexampleMismatch(_)));
        }

        // Reject unknown keys inside `panic` object and invalid `seed` numbers
        let mut bad_panic = val.clone();
        bad_panic["actual"]["panic"]["extra"] = serde_json::json!(1);
        assert!(matches!(
            parse_strict::<CounterexampleRecord>(&bad_panic.to_string()),
            Err(StrictJsonError::Schema(_))
        ));

        let mut num_seed = val;
        num_seed["seed"] = serde_json::json!(42);
        assert!(matches!(
            parse_strict::<CounterexampleRecord>(&num_seed.to_string()),
            Err(StrictJsonError::Schema(_))
        ));
    }

    #[test]
    fn trace_records_reject_inconsistent_lengths_policies_and_fixture_metadata() {
        let dir = TestTempDir::new("trace-record-schema");
        let path = dir.path().join("case.json");
        let input = serde_json::json!({
            "state": {"count":"0"},
            "event": {
                "events": [{"tag":"Inc"}],
                "on_error": "stop",
                "failed_step": 0,
                "step_state": {"count":"0"}
            }
        });
        let valid = serde_json::json!({
            "schema_version": RECORD_SCHEMA_VERSION,
            "target_id": "Counter", "run_id": "31", "ir_digest": "abc123",
            "stage": "trace", "failure_code": "RUST_PANIC",
            "original_input": input.clone(), "shrunk_input": input,
            "shrink_steps": 0, "expected": null, "fixture_expected": null,
            "actual": {"panic": {"message": "test"}},
            "invariant_passed": false, "postcondition_passed": false,
            "seed": "42", "rng_algorithm": "ChaCha", "dependency_versions": {},
        });
        write_json_atomic(&path, &valid).unwrap();
        assert_eq!(
            load_counterexample_record(&path).unwrap().stage,
            CaseStage::Trace
        );
        for (field, value) in [
            (
                "/schema_version",
                serde_json::json!(RECORD_SCHEMA_VERSION + 1),
            ),
            (
                "/original_input/event/events",
                serde_json::json!(vec![serde_json::json!({"tag":"Inc"}); MAX_TRACE_EVENTS + 1]),
            ),
            ("/original_input/event/failed_step", serde_json::json!(1)),
            (
                "/shrunk_input/event/on_error",
                serde_json::json!("keep_state"),
            ),
            (
                "/fixture_expected",
                serde_json::json!({"ok": {"count": "1"}}),
            ),
            ("/failure_code", serde_json::json!("FIXTURE_MODEL_MISMATCH")),
        ] {
            let mut broken = valid.clone();
            *broken.pointer_mut(field).unwrap() = value;
            write_json_atomic(&path, &broken).unwrap();
            assert!(
                matches!(
                    load_counterexample_record(&path),
                    Err(RecordError::CounterexampleMismatch(_))
                ),
                "accepted invalid field {field}",
            );
        }
    }

    #[test]
    fn artifact_validation_preserves_existing_directory_and_rejects_invalid_completion() {
        let dir = TestTempDir::new("failed-artifact-rename");
        let destination = dir.path().join("completion.json");
        fs::create_dir(&destination).unwrap();
        let record = sample_completion("42");
        assert!(matches!(
            write_json_atomic(&destination, &record),
            Err(RecordError::Io { .. })
        ));
        assert!(destination.is_dir());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        assert!(matches!(
            verify_completion_record(&destination, "Counter", "42", "abc123"),
            Err(RecordError::Io { .. }),
        ));
        assert!(matches!(
            load_counterexample_record(&destination),
            Err(RecordError::Io { .. })
        ));
        fs::remove_dir(&destination).unwrap();
        for (schema_version, exit_code) in
            [(RECORD_SCHEMA_VERSION + 1, 0), (RECORD_SCHEMA_VERSION, 8)]
        {
            let invalid = CompletionRecord {
                schema_version,
                exit_code,
                ..record.clone()
            };
            write_json_atomic(&destination, &invalid).unwrap();
            assert!(matches!(
                verify_completion_record(&destination, "Counter", "42", "abc123"),
                Err(RecordError::CompletionMismatch(_)),
            ));
        }
    }

    #[test]
    fn validates_artifact_ids_and_verifies_completion_freshness() {
        for bad in ["", ".", "..", "a/b", "a\\b", "bad\0id"] {
            let err = validate_safe_artifact_id("run_id", bad).unwrap_err();
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        }
        assert_eq!(
            validate_non_empty_digest("   ").unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        let tmp = TestTempDir::new("p1-5a-records");
        let comp_path = completion_json_path(tmp.path(), "42").unwrap();

        let missing = verify_completion_record(&comp_path, "Counter", "42", "abc123").unwrap_err();
        assert_eq!(missing.exit_code(), ExitCode::RuntimeOrIpcError);
        assert!(matches!(missing, RecordError::MissingCompletionRecord(_)));

        let comp = sample_completion("42");
        write_json_atomic(&comp_path, &comp).unwrap();
        let loaded = verify_completion_record(&comp_path, "Counter", "42", "abc123").unwrap();
        assert_eq!(loaded, comp);

        for (target, run, digest) in [
            ("Other", "42", "abc123"),
            ("Counter", "99", "abc123"),
            ("Counter", "42", "stale-digest"),
        ] {
            let mismatch = verify_completion_record(&comp_path, target, run, digest).unwrap_err();
            assert_eq!(mismatch.exit_code(), ExitCode::RuntimeOrIpcError);
        }

        let mut contradictory = comp;
        contradictory.exit_code = 3;
        contradictory.passed = true;
        write_json_atomic(&comp_path, &contradictory).unwrap();
        assert!(matches!(
            verify_completion_record(&comp_path, "Counter", "42", "abc123"),
            Err(RecordError::CompletionMismatch(_))
        ));
    }
}
