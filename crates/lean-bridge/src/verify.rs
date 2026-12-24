//! End-to-end `lean-bridge verify` 5-stage pipeline, exit codes (0-7),
//! execution-record hashing, and human/JSON reporting.

use crate::cargo_meta::{
    normalize_path_for_match, resolve_cargo_bin, resolve_cargo_lib, CargoLibInfo,
};
use crate::config::{ConfigError, LoadedConfig};
use crate::extract::{
    extract_from_file_with_lengths, validate_config_against_ir, ExtractContext, ExtractError,
    ExtractedTarget,
};
use crate::gen_tests::{run_gen_tests_loaded, GenTestsError};
use crate::ir::normalize_source_rel_path;
use crate::sync::{run_sync_loaded, SyncError};
use crate::test_gen::compute_coverage_spec;
use clap::ValueEnum;
use lean_bridge_runtime::audit::{
    classify_audit_execution, AuditExecutionError, AuditReport, AuditVerdict, AuditViolation,
    AuditedSymbol,
};
use lean_bridge_runtime::coverage::{CoverageReport, ExecutionMode};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::{
    case_json_path, completion_json_path, verify_completion_record, verify_counterexample_record,
    write_json_atomic, CaseInput, CaseStage, CompletionRecord, CounterexampleRecord,
    HarnessFailureCode, RecordedActual, ResultCounts,
};
use lean_bridge_runtime::strict_json::parse_u64_str;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Current schema version for `verify --format json` and `verify.json`.
pub const VERIFY_SCHEMA_VERSION: u32 = 1;

const MAX_LOG_CAPTURE_BYTES: usize = 64 * 1024;
const MAX_JSON_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const PIPE_POLL_INITIAL_MS: u64 = 2;
const PIPE_POLL_MAX_MS: u64 = 20;
const PROCESS_FLUSH_GRACE_MS: u64 = 5_000;
const REQUIRED_SPEC_PROOFS: [&str; 2] = ["Spec.init_ok", "Spec.step_ok"];

static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Output format selected for `lean-bridge verify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum VerifyFormat {
    Human,
    Json,
}

/// Options for `lean-bridge verify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyOptions {
    pub config_path: PathBuf,
    pub format: VerifyFormat,
    pub seed_override: Option<String>,
}

/// Complete verification outcome with CLI exit code, report, and streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub exit_code: ExitCode,
    pub report: VerifyReport,
    pub stdout: String,
    pub stderr: String,
}

/// Execution state of a single verification stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    Passed,
    Failed,
    Skipped,
}

/// Status of all 5 pipeline stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagesReport {
    pub config: StageStatus,
    pub drift: StageStatus,
    pub audit: StageStatus,
    pub rust_build: StageStatus,
    pub conformance: StageStatus,
}

impl Default for StagesReport {
    fn default() -> Self {
        Self {
            config: StageStatus::Skipped,
            drift: StageStatus::Skipped,
            audit: StageStatus::Skipped,
            rust_build: StageStatus::Skipped,
            conformance: StageStatus::Skipped,
        }
    }
}

/// Structured source/tool diagnostic surfaced by `verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyDiagnostic {
    pub stage: String,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub code: String,
    pub reason: String,
    pub hint: Option<String>,
}

/// Proof & axiom summary recorded during Stage 3 (`audit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSummary {
    pub lean_version: String,
    pub passed: bool,
    pub proofs: Vec<String>,
    pub axioms: Vec<String>,
    pub allowed_axioms: Vec<String>,
    pub symbols: Vec<AuditedSymbol>,
    pub violations: Vec<AuditViolation>,
}

/// Execution counts and coverage telemetry recorded during Stage 5 (`conformance`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConformanceSummary {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<CoverageReport>,
}

/// Exit-3 counterexample fields flattened at top-level JSON report.
///
/// `expected` intentionally omits `skip_serializing_if` so `"expected": null`
/// is always emitted explicitly on `RUST_PANIC` per `docs/SPEC.md` §7.2 / §8.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureSummary {
    pub stage: CaseStage,
    pub code: HarnessFailureCode,
    pub input: CaseInput,
    pub expected: Option<serde_json::Value>,
    pub actual: RecordedActual,
    pub invariant_passed: bool,
    pub postcondition_passed: bool,
    pub replay_file: String,
    pub replay_command: String,
}

/// Additional counterexample provenance details (`original_input`, `shrink_steps`, `fixture_expected`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterexampleDetail {
    pub original_input: CaseInput,
    pub shrink_steps: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixture_expected: Option<serde_json::Value>,
}

/// SHA-256 hashes of inputs, models, proofs, config, and generated artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionHashes {
    pub ir: Option<String>,
    pub config: Option<String>,
    pub target_source: Option<String>,
    pub cases_file: Option<String>,
    pub lean_model: Option<String>,
    pub lean_proof: Option<String>,
    pub lean_toolchain: Option<String>,
    pub cargo_lock: Option<String>,
    pub lake_manifest: Option<String>,
    pub generated_files: BTreeMap<String, Option<String>>,
}

/// Recorded tool versions for reproducibility diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolVersions {
    pub lean_bridge: String,
    pub rustc: Option<String>,
    pub cargo: Option<String>,
    pub lake: Option<String>,
    pub lean: Option<String>,
}

/// Provenance and build metadata recorded alongside verification verdicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    pub hashes: ExecutionHashes,
    pub tool_versions: ToolVersions,
    pub build_profile: String,
    pub cargo_locked: bool,
}

/// Complete `verify --format json` (`schema_version = 1`) report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub schema_version: u32,
    pub target: Option<String>,
    pub run_id: String,
    pub ir_digest: Option<String>,
    pub exit_code: i32,
    pub passed: bool,
    pub failed_stage: Option<String>,
    pub stages: StagesReport,
    pub duration_ms: u64,
    pub seed: Option<String>,
    pub rng_algorithm: String,
    pub audit: Option<AuditSummary>,
    pub conformance: Option<ConformanceSummary>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<CounterexampleDetail>,
    pub diagnostics: Vec<VerifyDiagnostic>,
    pub execution_record: ExecutionRecord,
}

/// Result returned by external command runners (`lake`, `audit`, `cargo`, test binary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCaptureResult {
    pub status_code: Option<i32>,
    pub timed_out: bool,
    pub spawn_error: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// Abstraction over external process execution for deterministic unit testing.
pub trait VerifyRunner {
    fn lake_build_audit_oracle(&self, lean_dir: &Path) -> CommandCaptureResult;
    fn run_lake_audit_bin(&self, lean_dir: &Path, audit_bin: &Path) -> CommandCaptureResult;
    fn warm_oracle_bin(
        &self,
        lean_dir: &Path,
        oracle_bin: &Path,
        timeout_ms: u64,
    ) -> Result<(), String>;
    fn cargo_build_test(&self, rust_manifest: &Path, test_target: &str) -> CommandCaptureResult;
    fn run_test_binary(
        &self,
        exe: &Path,
        cwd: &Path,
        envs: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> CommandCaptureResult;
    fn probe_version(&self, program: &str, args: &[&str], cwd: Option<&Path>) -> Option<String>;
}

/// Default production runner invoking `lake`, `cargo`, and compiled binaries directly.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemVerifyRunner;

impl VerifyRunner for SystemVerifyRunner {
    fn lake_build_audit_oracle(&self, lean_dir: &Path) -> CommandCaptureResult {
        let mut cmd = Command::new("lake");
        cmd.args(["build", "audit", "oracle"])
            .current_dir(lean_dir)
            .stdin(Stdio::null());
        run_command_captured(cmd, None, MAX_LOG_CAPTURE_BYTES)
    }

    fn run_lake_audit_bin(&self, lean_dir: &Path, audit_bin: &Path) -> CommandCaptureResult {
        let abs_audit = abs_path(audit_bin);
        let mut cmd = Command::new("lake");
        cmd.arg("env")
            .arg(&abs_audit)
            .current_dir(lean_dir)
            .stdin(Stdio::null());
        run_command_captured(cmd, None, MAX_JSON_STDOUT_BYTES)
    }

    fn warm_oracle_bin(
        &self,
        lean_dir: &Path,
        oracle_bin: &Path,
        timeout_ms: u64,
    ) -> Result<(), String> {
        let abs_oracle = abs_path(oracle_bin);
        let mut cmd = Command::new(&abs_oracle);
        cmd.current_dir(lean_dir).stdin(Stdio::null());
        let res = run_command_captured(
            cmd,
            Some(Duration::from_millis(timeout_ms)),
            MAX_LOG_CAPTURE_BYTES,
        );
        if let Some(err) = res.spawn_error {
            return Err(format!("failed to execute oracle binary: {err}"));
        }
        if res.timed_out {
            return Err(format!(
                "oracle binary warmup timed out after {timeout_ms}ms"
            ));
        }
        match res.status_code {
            Some(0) => Ok(()),
            other => Err(format!(
                "oracle binary warmup exited abnormally ({other:?}): {}",
                res.stderr.trim()
            )),
        }
    }

    fn cargo_build_test(&self, rust_manifest: &Path, test_target: &str) -> CommandCaptureResult {
        cargo_build_test(rust_manifest, test_target, |_| {})
    }

    fn run_test_binary(
        &self,
        exe: &Path,
        cwd: &Path,
        envs: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> CommandCaptureResult {
        let mut cmd = Command::new(exe);
        cmd.args(["--exact", "lean_bridge_conformance", "--nocapture"])
            .current_dir(cwd)
            .stdin(Stdio::null());
        for (k, _) in env::vars() {
            if k.starts_with("LEAN_BRIDGE_") {
                cmd.env_remove(&k);
            }
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let budget = Duration::from_millis(timeout_ms.saturating_add(PROCESS_FLUSH_GRACE_MS));
        run_command_captured(cmd, Some(budget), MAX_LOG_CAPTURE_BYTES)
    }

    fn probe_version(&self, program: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
        let mut cmd = Command::new(program);
        cmd.args(args).stdin(Stdio::null());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let res = run_command_captured(
            cmd,
            Some(Duration::from_millis(5_000)),
            MAX_LOG_CAPTURE_BYTES,
        );
        if res.spawn_error.is_some() || res.timed_out || res.status_code != Some(0) {
            return None;
        }
        res.stdout
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(ToOwned::to_owned)
    }
}

/// Runs the 5-stage `lean-bridge verify` pipeline using [`SystemVerifyRunner`].
pub fn run_verify(opts: &VerifyOptions) -> VerifyOutcome {
    run_verify_with_runner(opts, &SystemVerifyRunner)
}

pub(crate) struct StageConfigOk {
    pub(crate) loaded: LoadedConfig,
    pub(crate) artifact_dir: PathBuf,
    pub(crate) cargo: CargoLibInfo,
    pub(crate) cargo_lock_path: PathBuf,
    pub(crate) extracted: ExtractedTarget,
    pub(crate) known_tests: BTreeSet<String>,
}

pub(crate) struct StageAuditOk {
    pub(crate) oracle_bin: PathBuf,
    pub(crate) audit_report: AuditReport,
}

pub(crate) fn init_execution_record<R: VerifyRunner>(runner: &R) -> ExecutionRecord {
    let cargo_bin = resolve_cargo_bin().to_string_lossy().into_owned();
    ExecutionRecord {
        hashes: ExecutionHashes::default(),
        tool_versions: ToolVersions {
            lean_bridge: env!("CARGO_PKG_VERSION").to_owned(),
            rustc: runner.probe_version("rustc", &["--version"], None),
            cargo: runner.probe_version(&cargo_bin, &["--version"], None),
            lake: None,
            lean: None,
        },
        build_profile: "debug".to_owned(),
        cargo_locked: true,
    }
}

#[cfg(test)]
pub(crate) fn stage_config(
    config_path: &Path,
    report_target: &mut Option<String>,
    report_ir_digest: &mut Option<String>,
    hashes: &mut ExecutionHashes,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<StageConfigOk, (ExitCode, Option<PathBuf>)> {
    stage_target_config(
        LoadedConfig::load_from_file(config_path),
        None,
        report_target,
        report_ir_digest,
        hashes,
        diagnostics,
    )
}

pub(crate) fn stage_target_config(
    loaded: Result<LoadedConfig, ConfigError>,
    known_tests: Option<&BTreeSet<String>>,
    report_target: &mut Option<String>,
    report_ir_digest: &mut Option<String>,
    hashes: &mut ExecutionHashes,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<StageConfigOk, (ExitCode, Option<PathBuf>)> {
    stage_target_config_with_cargo(
        loaded,
        known_tests,
        report_target,
        report_ir_digest,
        hashes,
        diagnostics,
        resolve_cargo_lib,
    )
}

pub(crate) fn stage_target_config_with_cargo(
    loaded: Result<LoadedConfig, ConfigError>,
    known_tests: Option<&BTreeSet<String>>,
    report_target: &mut Option<String>,
    report_ir_digest: &mut Option<String>,
    hashes: &mut ExecutionHashes,
    diagnostics: &mut Vec<VerifyDiagnostic>,
    resolve: impl FnOnce(&Path) -> Result<CargoLibInfo, crate::cargo_meta::CargoMetaError>,
) -> Result<StageConfigOk, (ExitCode, Option<PathBuf>)> {
    let loaded = match loaded {
        Ok(cfg) => cfg,
        Err(err) => {
            push_config_diagnostics("config", &err, diagnostics);
            return Err((err.exit_code(), None));
        }
    };

    *report_target = Some(loaded.config.target.id.clone());
    hashes.config = hash_optional_file(&loaded.config_path);
    hashes.target_source = hash_optional_file(&loaded.resolved.target_source);
    hashes.cases_file = hash_optional_file(&loaded.resolved.cases_file);

    let mut artifact_dir = loaded.base_dir.join("target/lean-bridge");
    if known_tests.is_some() {
        artifact_dir.push(&loaded.config.target.id);
    }
    let cargo = match resolve(&loaded.resolved.rust_manifest) {
        Ok(c) => c,
        Err(err) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "config".to_owned(),
                path: Some(loaded.config.project.rust_manifest.clone()),
                line: None,
                column: None,
                code: "CARGO_METADATA_ERROR".to_owned(),
                reason: err.to_string(),
                hint: Some("verify `[project].rust_manifest` points to a library crate".to_owned()),
            });
            return Err((err.exit_code(), Some(artifact_dir)));
        }
    };

    let cargo_lock_path = cargo.workspace_root.join("Cargo.lock");
    hashes.cargo_lock = hash_optional_file(&cargo_lock_path);

    let ctx = ExtractContext {
        target_id: loaded.config.target.id.clone(),
        crate_name: cargo.lib_name.clone(),
        module: loaded.config.target.module.clone(),
        source_rel_path: loaded.config.target.source.clone(),
    };
    let extracted = match extract_from_file_with_lengths(
        &loaded.resolved.target_source,
        &ctx,
        &loaded.config.generation.max_lengths,
    ) {
        Ok(e) => e,
        Err(err) => {
            push_extract_diagnostics("config", &err, diagnostics);
            return Err((err.exit_code(), Some(artifact_dir)));
        }
    };
    if let Err(err) = validate_config_against_ir(&loaded, &extracted) {
        push_extract_diagnostics("config", &err, diagnostics);
        return Err((err.exit_code(), Some(artifact_dir)));
    }

    *report_ir_digest = Some(extracted.ir_digest.clone());
    hashes.ir = Some(extracted.ir_digest.clone());
    populate_optional_lean_hashes(&loaded, hashes);

    Ok(StageConfigOk {
        loaded,
        artifact_dir,
        cargo,
        cargo_lock_path,
        extracted,
        known_tests: known_tests.cloned().unwrap_or_default(),
    })
}

pub(crate) fn stage_drift(
    stage_cfg: &StageConfigOk,
    hashes: &mut ExecutionHashes,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<(), ExitCode> {
    let loaded = &stage_cfg.loaded;
    let extracted = &stage_cfg.extracted;
    let sync_res = run_sync_loaded(loaded, extracted, true);
    let gen_res = run_gen_tests_loaded(loaded, extracted, true, &stage_cfg.known_tests);

    let mut stage2_exit: Option<ExitCode> = None;
    let mut promote_exit = |code: ExitCode| {
        stage2_exit = Some(match stage2_exit {
            None => code,
            Some(prev) => pick_higher_stage2_exit(prev, code),
        });
    };

    let mut managed_paths = BTreeSet::new();
    match sync_res {
        Ok(out) => {
            for p in &out.report.unchanged {
                managed_paths.insert(p.clone());
            }
        }
        Err(err) => {
            promote_exit(err.exit_code());
            push_sync_diagnostics("drift", &err, diagnostics);
        }
    }
    match gen_res {
        Ok(out) => {
            for p in &out.report.unchanged {
                managed_paths.insert(p.clone());
            }
        }
        Err(err) => {
            promote_exit(err.exit_code());
            push_gen_tests_diagnostics("drift", &err, diagnostics);
        }
    }

    if let Some(exit) = stage2_exit {
        for rel in expected_managed_rel_paths(loaded, &extracted.ir.target_id) {
            let abs = loaded.base_dir.join(&rel);
            hashes.generated_files.insert(rel, hash_optional_file(&abs));
        }
        return Err(exit);
    }

    for rel in managed_paths {
        let abs = loaded.base_dir.join(&rel);
        hashes.generated_files.insert(rel, hash_optional_file(&abs));
    }
    Ok(())
}

pub(crate) fn stage_audit<R: VerifyRunner>(
    runner: &R,
    stage_cfg: &StageConfigOk,
    run_id: &str,
    hashes: &mut ExecutionHashes,
    tool_versions: &mut ToolVersions,
    audit_out: &mut Option<AuditSummary>,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<StageAuditOk, ExitCode> {
    let loaded = &stage_cfg.loaded;
    let lean_dir = &loaded.resolved.lean_dir;
    tool_versions.lake = runner.probe_version("lake", &["--version"], Some(lean_dir));
    tool_versions.lean = runner.probe_version("lean", &["--version"], Some(lean_dir));

    let build_res = runner.lake_build_audit_oracle(lean_dir);
    hashes.lake_manifest = hash_optional_file(&lean_dir.join("lake-manifest.json"));

    if let Some(err) = build_res.spawn_error {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(loaded.config.project.lean_dir.clone()),
            line: None,
            column: None,
            code: "LAKE_SPAWN_FAILED".to_owned(),
            reason: format!("failed to invoke `lake build audit oracle`: {err}"),
            hint: Some("ensure `elan`/`lake` is installed and on PATH".to_owned()),
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }
    if build_res.timed_out || build_res.status_code.is_none() {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(loaded.config.project.lean_dir.clone()),
            line: None,
            column: None,
            code: "LAKE_BUILD_ABNORMAL_EXIT".to_owned(),
            reason: format!(
                "`lake build audit oracle` terminated abnormally: {}",
                compact_stderr(&build_res.stderr)
            ),
            hint: None,
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }
    if build_res.status_code != Some(0) {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(format!(
                "{}/Proofs/{}.lean",
                loaded.config.project.lean_dir.trim_end_matches('/'),
                loaded.config.target.id
            )),
            line: None,
            column: None,
            code: "LAKE_BUILD_FAILED".to_owned(),
            reason: format!(
                "`lake build audit oracle` failed (exit {:?}): {}",
                build_res.status_code,
                compact_stderr(&build_res.stderr)
            ),
            hint: Some("fix Lean specification or proof compilation errors".to_owned()),
        });
        return Err(ExitCode::ProofAuditFailure);
    }

    let suffix = env::consts::EXE_SUFFIX;
    let audit_bin = abs_path(&lean_dir.join(format!(".lake/build/bin/audit{suffix}")));
    let oracle_bin = abs_path(&lean_dir.join(format!(".lake/build/bin/oracle{suffix}")));
    for (label, bin_path) in [("audit", &audit_bin), ("oracle", &oracle_bin)] {
        if !bin_path.is_file() {
            diagnostics.push(VerifyDiagnostic {
                stage: "audit".to_owned(),
                path: Some(bin_path.display().to_string()),
                line: None,
                column: None,
                code: "MISSING_LEAN_BINARY".to_owned(),
                reason: format!(
                    "expected Lean `{label}` binary was not produced at {}",
                    bin_path.display()
                ),
                hint: Some(
                    "ensure `spec/lakefile.toml` defines `audit` and `oracle` executables"
                        .to_owned(),
                ),
            });
            return Err(ExitCode::RuntimeOrIpcError);
        }
    }

    let audit_res = runner.run_lake_audit_bin(lean_dir, &audit_bin);
    if let Some(err) = audit_res.spawn_error {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(audit_bin.display().to_string()),
            line: None,
            column: None,
            code: "AUDIT_EXEC_FAILED".to_owned(),
            reason: format!("failed to run `lake env audit`: {err}"),
            hint: None,
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }
    let verdict =
        match classify_audit_execution(audit_res.status_code, &audit_res.stdout, &audit_res.stderr)
        {
            Ok(v) => v,
            Err(err) => {
                diagnostics.push(VerifyDiagnostic {
                    stage: "audit".to_owned(),
                    path: Some(audit_bin.display().to_string()),
                    line: None,
                    column: None,
                    code: audit_error_code(&err).to_owned(),
                    reason: err.to_string(),
                    hint: None,
                });
                return Err(err.exit_code());
            }
        };

    let (audit_report, audit_passed) = match verdict {
        AuditVerdict::Passed(r) => (r, true),
        AuditVerdict::Failed(r) => (r, false),
    };

    if audit_report.target != loaded.config.target.id {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(audit_bin.display().to_string()),
            line: None,
            column: None,
            code: "AUDIT_TARGET_MISMATCH".to_owned(),
            reason: format!(
                "audit report target '{}' does not match config target '{}'",
                audit_report.target, loaded.config.target.id
            ),
            hint: Some("rebuild `audit` binary from updated `spec/`".to_owned()),
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }

    *audit_out = Some(build_audit_summary(&audit_report));
    let audit_json_path = stage_cfg
        .artifact_dir
        .join(format!("run-{run_id}/audit.json"));
    if let Err(err) = write_json_atomic(&audit_json_path, &audit_report) {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(audit_json_path.display().to_string()),
            line: None,
            column: None,
            code: "AUDIT_PERSIST_FAILED".to_owned(),
            reason: err.to_string(),
            hint: None,
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }

    if !audit_passed {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(format!(
                "{}/Proofs/{}.lean",
                loaded.config.project.lean_dir.trim_end_matches('/'),
                loaded.config.target.id
            )),
            line: None,
            column: None,
            code: "PROOF_AUDIT_FAILED".to_owned(),
            reason: format!(
                "Lean proof/axiom audit failed: {}",
                format_audit_failures(&audit_report)
            ),
            hint: Some(
                "remove `sorry`, disallowed axioms, or compiler-override attributes".to_owned(),
            ),
        });
        return Err(ExitCode::ProofAuditFailure);
    }

    if let Err(reason) = verify_audit_integrity(&audit_report) {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(audit_json_path.display().to_string()),
            line: None,
            column: None,
            code: "AUDIT_INTEGRITY_ERROR".to_owned(),
            reason,
            hint: Some("ensure `Generated/Audit.lean` emits complete `Spec.init_ok`/`Spec.step_ok` symbols".to_owned()),
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }

    // Bound warmup by session test budget so macOS AMFI first-exec scan of freshly linked Lean binaries succeeds.
    let warmup_timeout_ms = loaded
        .config
        .verification
        .test_timeout_ms
        .max(loaded.config.verification.oracle_timeout_ms);
    if let Err(reason) = runner.warm_oracle_bin(lean_dir, &oracle_bin, warmup_timeout_ms) {
        diagnostics.push(VerifyDiagnostic {
            stage: "audit".to_owned(),
            path: Some(oracle_bin.display().to_string()),
            line: None,
            column: None,
            code: "ORACLE_WARMUP_FAILED".to_owned(),
            reason,
            hint: None,
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }

    Ok(StageAuditOk {
        oracle_bin,
        audit_report,
    })
}

pub(crate) fn stage_rust_build<R: VerifyRunner>(
    runner: &R,
    stage_cfg: &StageConfigOk,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<PathBuf, ExitCode> {
    let loaded = &stage_cfg.loaded;
    let gen_test_stem = match extract_test_target_stem(&loaded.config.project.generated_tests_path)
    {
        Ok(s) => s,
        Err(reason) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "rust_build".to_owned(),
                path: Some(loaded.config.project.generated_tests_path.clone()),
                line: None,
                column: None,
                code: "INVALID_TEST_TARGET".to_owned(),
                reason,
                hint: None,
            });
            return Err(ExitCode::ConfigOrSyntaxError);
        }
    };

    let rust_build = runner.cargo_build_test(&loaded.resolved.rust_manifest, &gen_test_stem);
    if let Some(err) = rust_build.spawn_error {
        diagnostics.push(VerifyDiagnostic {
            stage: "rust_build".to_owned(),
            path: Some(loaded.config.project.rust_manifest.clone()),
            line: None,
            column: None,
            code: "CARGO_SPAWN_FAILED".to_owned(),
            reason: format!("failed to execute `cargo test --no-run`: {err}"),
            hint: None,
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }
    if rust_build.timed_out || rust_build.status_code.is_none() {
        diagnostics.push(VerifyDiagnostic {
            stage: "rust_build".to_owned(),
            path: Some(loaded.config.project.rust_manifest.clone()),
            line: None,
            column: None,
            code: "CARGO_ABNORMAL_EXIT".to_owned(),
            reason: format!(
                "`cargo test --no-run` terminated abnormally: {}",
                compact_stderr(&rust_build.stderr)
            ),
            hint: None,
        });
        return Err(ExitCode::RuntimeOrIpcError);
    }
    if rust_build.status_code != Some(0) {
        push_cargo_compiler_diagnostics(
            &rust_build.stdout,
            &rust_build.stderr,
            &loaded.config.project.rust_manifest,
            diagnostics,
        );
        return Err(ExitCode::RustCompileError);
    }

    match extract_test_executable(
        &rust_build.stdout,
        &stage_cfg.cargo.manifest_path,
        &gen_test_stem,
    ) {
        Ok(p) if p.is_file() => Ok(p),
        Ok(p) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "rust_build".to_owned(),
                path: Some(p.display().to_string()),
                line: None,
                column: None,
                code: "MISSING_TEST_EXECUTABLE".to_owned(),
                reason: format!(
                    "compiled Cargo test executable does not exist at {}",
                    p.display()
                ),
                hint: None,
            });
            Err(ExitCode::RuntimeOrIpcError)
        }
        Err(reason) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "rust_build".to_owned(),
                path: Some(loaded.config.project.rust_manifest.clone()),
                line: None,
                column: None,
                code: "TEST_ARTIFACT_RESOLUTION_FAILED".to_owned(),
                reason,
                hint: None,
            });
            Err(ExitCode::RuntimeOrIpcError)
        }
    }
}

pub(crate) fn build_base_test_envs(
    stage_cfg: &StageConfigOk,
    stage_audit: &StageAuditOk,
    run_id: &str,
    seed: u64,
) -> BTreeMap<String, String> {
    let loaded = &stage_cfg.loaded;
    let mut envs = BTreeMap::new();
    envs.insert(
        "LEAN_BRIDGE_ORACLE_BIN".to_owned(),
        abs_path_string(&stage_audit.oracle_bin),
    );
    envs.insert(
        "LEAN_BRIDGE_ORACLE_CWD".to_owned(),
        abs_path_string(&loaded.resolved.lean_dir),
    );
    envs.insert("LEAN_BRIDGE_RUN_ID".to_owned(), run_id.to_owned());
    envs.insert(
        "LEAN_BRIDGE_BASE_DIR".to_owned(),
        abs_path_string(&loaded.base_dir),
    );
    envs.insert(
        "LEAN_BRIDGE_CASES_FILE".to_owned(),
        abs_path_string(&loaded.resolved.cases_file),
    );
    envs.insert(
        "LEAN_BRIDGE_ARTIFACT_DIR".to_owned(),
        abs_path_string(&stage_cfg.artifact_dir),
    );
    envs.insert("LEAN_BRIDGE_SEED".to_owned(), seed.to_string());
    envs.insert(
        "LEAN_BRIDGE_PROPTEST_CASES".to_owned(),
        loaded.config.verification.proptest_cases.to_string(),
    );
    envs.insert(
        "LEAN_BRIDGE_MAX_REJECTS".to_owned(),
        loaded.config.verification.max_rejects.to_string(),
    );
    envs.insert(
        "LEAN_BRIDGE_ORACLE_TIMEOUT_MS".to_owned(),
        loaded.config.verification.oracle_timeout_ms.to_string(),
    );
    envs.insert(
        "LEAN_BRIDGE_TEST_TIMEOUT_MS".to_owned(),
        loaded.config.verification.test_timeout_ms.to_string(),
    );
    envs.insert(
        "LEAN_BRIDGE_VERIFICATION_MODE".to_owned(),
        loaded.config.verification.mode.as_str().to_owned(),
    );
    envs.insert(
        "LEAN_BRIDGE_EXHAUSTIVE_THRESHOLD".to_owned(),
        loaded.config.verification.exhaustive_threshold.to_string(),
    );
    envs.insert(
        "LEAN_BRIDGE_LEAN_VERSION".to_owned(),
        stage_audit.audit_report.lean_version.clone(),
    );
    if let Some(pt_ver) = extract_cargo_lock_package_version(&stage_cfg.cargo_lock_path, "proptest")
    {
        envs.insert("LEAN_BRIDGE_PROPTEST_VERSION".to_owned(), pt_ver);
    }
    envs
}

/// Runs the 5-stage `lean-bridge verify` pipeline against an arbitrary [`VerifyRunner`].
pub fn run_verify_with_runner<R: VerifyRunner>(opts: &VerifyOptions, runner: &R) -> VerifyOutcome {
    run_verify_target(
        opts,
        runner,
        LoadedConfig::load_from_file(&opts.config_path),
        None,
    )
}

pub(crate) fn run_verify_target<R: VerifyRunner>(
    opts: &VerifyOptions,
    runner: &R,
    loaded: Result<LoadedConfig, ConfigError>,
    known_tests: Option<&BTreeSet<String>>,
) -> VerifyOutcome {
    let started_at = Instant::now();
    let run_id = generate_run_id();

    let mut report = VerifyReport {
        schema_version: VERIFY_SCHEMA_VERSION,
        target: None,
        run_id: run_id.clone(),
        ir_digest: None,
        exit_code: ExitCode::ConfigOrSyntaxError.as_i32(),
        passed: false,
        failed_stage: None,
        stages: StagesReport::default(),
        duration_ms: 0,
        seed: None,
        rng_algorithm: "ChaCha".to_owned(),
        audit: None,
        conformance: None,
        failure: None,
        counterexample: None,
        diagnostics: Vec::new(),
        execution_record: init_execution_record(runner),
    };

    // Stage 1: config / AST / IR validation (Exit 4; I/O -> Exit 6)
    report.stages.config = StageStatus::Failed;
    report.failed_stage = Some("config".to_owned());

    let cli_seed = match &opts.seed_override {
        Some(raw) => match parse_u64_str(raw) {
            Ok(v) => Some(v),
            Err(err) => {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "config".to_owned(),
                    path: Some(opts.config_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "INVALID_SEED".to_owned(),
                    reason: format!("invalid --seed '{raw}': {err}"),
                    hint: Some("provide a canonical unsigned decimal u64 (e.g., 42)".to_owned()),
                });
                return finalize_verify(
                    opts,
                    started_at,
                    report,
                    None,
                    ExitCode::ConfigOrSyntaxError,
                );
            }
        },
        None => None,
    };

    let stage_cfg = match stage_target_config(
        loaded,
        known_tests,
        &mut report.target,
        &mut report.ir_digest,
        &mut report.execution_record.hashes,
        &mut report.diagnostics,
    ) {
        Ok(ok) => ok,
        Err((exit, art_dir)) => {
            return finalize_verify(opts, started_at, report, art_dir.as_deref(), exit);
        }
    };

    let effective_seed = cli_seed.unwrap_or(stage_cfg.loaded.config.verification.seed);
    report.seed = Some(effective_seed.to_string());
    report.stages.config = StageStatus::Passed;

    // Stage 2: drift check (`sync --check` + `gen-tests --check`)
    report.stages.drift = StageStatus::Failed;
    report.failed_stage = Some("drift".to_owned());
    if let Err(exit) = stage_drift(
        &stage_cfg,
        &mut report.execution_record.hashes,
        &mut report.diagnostics,
    ) {
        return finalize_verify(
            opts,
            started_at,
            report,
            Some(&stage_cfg.artifact_dir),
            exit,
        );
    }
    report.stages.drift = StageStatus::Passed;

    // Stage 3: Lake build (`audit` + `oracle`) & axiom/theorem audit
    report.stages.audit = StageStatus::Failed;
    report.failed_stage = Some("audit".to_owned());
    let stage_aud = match stage_audit(
        runner,
        &stage_cfg,
        &run_id,
        &mut report.execution_record.hashes,
        &mut report.execution_record.tool_versions,
        &mut report.audit,
        &mut report.diagnostics,
    ) {
        Ok(ok) => ok,
        Err(exit) => {
            return finalize_verify(
                opts,
                started_at,
                report,
                Some(&stage_cfg.artifact_dir),
                exit,
            );
        }
    };
    report.stages.audit = StageStatus::Passed;

    // Stage 4: Rust integration test compilation (`cargo test --no-run`)
    report.stages.rust_build = StageStatus::Failed;
    report.failed_stage = Some("rust_build".to_owned());
    let test_exe = match stage_rust_build(runner, &stage_cfg, &mut report.diagnostics) {
        Ok(exe) => exe,
        Err(exit) => {
            return finalize_verify(
                opts,
                started_at,
                report,
                Some(&stage_cfg.artifact_dir),
                exit,
            );
        }
    };
    report.stages.rust_build = StageStatus::Passed;

    // Stage 5: Execute compiled conformance binary & reconcile results
    report.stages.conformance = StageStatus::Failed;
    report.failed_stage = Some("conformance".to_owned());
    let expected_cov_spec =
        match compute_coverage_spec(&stage_cfg.extracted.ir, &stage_cfg.loaded.config) {
            Ok(spec) => spec,
            Err(err) => {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(stage_cfg.loaded.config_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "INVALID_COVERAGE_DOMAIN".to_owned(),
                    reason: err.to_string(),
                    hint: None,
                });
                return finalize_verify(
                    opts,
                    started_at,
                    report,
                    Some(&stage_cfg.artifact_dir),
                    ExitCode::ConfigOrSyntaxError,
                );
            }
        };
    let (expected_mode, expected_input_space) = match expected_cov_spec.resolve_execution_mode() {
        Ok((mode, _)) => (mode, expected_cov_spec.configured_input_space),
        Err(reason) => {
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: Some(stage_cfg.loaded.config_path.display().to_string()),
                line: None,
                column: None,
                code: "EXHAUSTIVE_THRESHOLD_EXCEEDED".to_owned(),
                reason,
                hint: Some(
                    "lower `[generation.ranges]`, raise `exhaustive_threshold`, or set `mode = \"auto\"`"
                        .to_owned(),
                ),
            });
            return finalize_verify(
                opts,
                started_at,
                report,
                Some(&stage_cfg.artifact_dir),
                ExitCode::ConfigOrSyntaxError,
            );
        }
    };

    let mut envs = build_base_test_envs(&stage_cfg, &stage_aud, &run_id, effective_seed);
    if std::env::var("LEAN_BRIDGE_RECORD_UNCOVERED").as_deref() == Ok("1") {
        envs.insert("LEAN_BRIDGE_RECORD_UNCOVERED".to_owned(), "1".to_owned());
    }
    let test_run = runner.run_test_binary(
        &test_exe,
        &stage_cfg.loaded.base_dir,
        &envs,
        stage_cfg.loaded.config.verification.test_timeout_ms,
    );

    let final_exit = reconcile_stage5(
        opts,
        &stage_cfg.loaded,
        &stage_cfg.artifact_dir,
        &run_id,
        &stage_cfg.extracted.ir_digest,
        effective_seed,
        expected_mode,
        expected_input_space,
        &test_run,
        &mut report,
    );

    if final_exit == ExitCode::Success {
        report.stages.conformance = StageStatus::Passed;
        report.failed_stage = None;
    }

    finalize_verify(
        opts,
        started_at,
        report,
        Some(&stage_cfg.artifact_dir),
        final_exit,
    )
}

#[allow(clippy::too_many_arguments)]
fn reconcile_stage5(
    opts: &VerifyOptions,
    loaded: &LoadedConfig,
    artifact_dir: &Path,
    run_id: &str,
    ir_digest: &str,
    effective_seed: u64,
    expected_mode: ExecutionMode,
    expected_input_space: Option<u128>,
    test_run: &CommandCaptureResult,
    report: &mut VerifyReport,
) -> ExitCode {
    if let Some(err) = &test_run.spawn_error {
        report.diagnostics.push(VerifyDiagnostic {
            stage: "conformance".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "CONFORMANCE_SPAWN_FAILED".to_owned(),
            reason: format!("failed to start compiled conformance binary: {err}"),
            hint: None,
        });
        return ExitCode::RuntimeOrIpcError;
    }
    if test_run.timed_out || test_run.status_code.is_none() {
        report.diagnostics.push(VerifyDiagnostic {
            stage: "conformance".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "CONFORMANCE_ABNORMAL_TERMINATION".to_owned(),
            reason: format!(
                "conformance test terminated abnormally (timed_out={}, status={:?}): {}",
                test_run.timed_out,
                test_run.status_code,
                compact_stderr(&test_run.stderr)
            ),
            hint: None,
        });
        return ExitCode::RuntimeOrIpcError;
    }

    let comp_path = match completion_json_path(artifact_dir, run_id) {
        Ok(p) => p,
        Err(err) => {
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: None,
                line: None,
                column: None,
                code: "INVALID_COMPLETION_PATH".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            return ExitCode::RuntimeOrIpcError;
        }
    };
    let completion =
        match verify_completion_record(&comp_path, &loaded.config.target.id, run_id, ir_digest) {
            Ok(c) => c,
            Err(err) => {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(comp_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_VERIFICATION_FAILED".to_owned(),
                    reason: err.to_string(),
                    hint: None,
                });
                return ExitCode::RuntimeOrIpcError;
            }
        };

    if completion.seed != effective_seed {
        report.diagnostics.push(VerifyDiagnostic {
            stage: "conformance".to_owned(),
            path: Some(comp_path.display().to_string()),
            line: None,
            column: None,
            code: "COMPLETION_SEED_MISMATCH".to_owned(),
            reason: format!(
                "completion.json seed {} does not match expected {}",
                completion.seed, effective_seed
            ),
            hint: None,
        });
        return ExitCode::RuntimeOrIpcError;
    }

    report.conformance = Some(ConformanceSummary {
        fixture_cases_executed: completion.fixture_cases_executed,
        random_valid_cases_executed: completion.random_valid_cases_executed,
        random_rejected_cases: completion.random_rejected_cases,
        exhaustive_valid_cases_executed: completion.exhaustive_valid_cases_executed,
        exhaustive_rejected_cases: completion.exhaustive_rejected_cases,
        event_counts: completion.event_counts.clone(),
        result_counts: completion.result_counts.clone(),
        duration_ms: completion.duration_ms,
        coverage: completion.coverage.clone(),
    });

    let case_path = match case_json_path(artifact_dir, run_id) {
        Ok(p) => p,
        Err(err) => {
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: None,
                line: None,
                column: None,
                code: "INVALID_CASE_PATH".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            return ExitCode::RuntimeOrIpcError;
        }
    };

    match completion.exit_code {
        0 => {
            if test_run.status_code != Some(0)
                || !completion.passed
                || completion.failure_code.is_some()
                || completion.case_file.is_some()
            {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(comp_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_CONTRADICTION".to_owned(),
                    reason: format!(
                        "completion.exit_code=0 contradicts process status {:?} or failure fields",
                        test_run.status_code
                    ),
                    hint: None,
                });
                return ExitCode::RuntimeOrIpcError;
            }
            match expected_mode {
                ExecutionMode::Exhaustive => {
                    let scanned = (completion.exhaustive_valid_cases_executed as u128)
                        .checked_add(completion.exhaustive_rejected_cases as u128);
                    let contradicts_mode = completion.random_valid_cases_executed != 0
                        || completion.coverage.as_ref().is_some_and(|c| {
                            c.domain_scope.effective_mode != ExecutionMode::Exhaustive
                                || !c.domain_scope.exhaustive_within_configured_domain
                        })
                        || matches!(
                            (scanned, expected_input_space),
                            (Some(s), Some(cfg)) if s > cfg
                        );
                    if contradicts_mode {
                        report.diagnostics.push(VerifyDiagnostic {
                            stage: "conformance".to_owned(),
                            path: Some(comp_path.display().to_string()),
                            line: None,
                            column: None,
                            code: "COMPLETION_CONTRADICTION".to_owned(),
                            reason: "completion record contradicts exhaustive verification mode invariants"
                                .to_owned(),
                            hint: None,
                        });
                        return ExitCode::RuntimeOrIpcError;
                    }
                    let incomplete = completion.fixture_cases_executed == 0
                        || completion.exhaustive_valid_cases_executed == 0
                        || !matches!(
                            (scanned, expected_input_space),
                            (Some(s), Some(cfg)) if s == cfg
                        );
                    if incomplete {
                        report.diagnostics.push(VerifyDiagnostic {
                            stage: "conformance".to_owned(),
                            path: Some(comp_path.display().to_string()),
                            line: None,
                            column: None,
                            code: "INSUFFICIENT_CASES".to_owned(),
                            reason: format!(
                                "incomplete exhaustive verification: fixtures={}, valid={}, rejected={} (expected total {:?})",
                                completion.fixture_cases_executed,
                                completion.exhaustive_valid_cases_executed,
                                completion.exhaustive_rejected_cases,
                                expected_input_space
                            ),
                            hint: Some("tighten `[generation.ranges]` or verify model invariant `inv`".to_owned()),
                        });
                        return ExitCode::InsufficientCases;
                    }
                    ExitCode::Success
                }
                ExecutionMode::Random => {
                    let contradicts_mode = completion.exhaustive_valid_cases_executed != 0
                        || completion.coverage.as_ref().is_some_and(|c| {
                            c.domain_scope.effective_mode != ExecutionMode::Random
                        });
                    if contradicts_mode {
                        report.diagnostics.push(VerifyDiagnostic {
                            stage: "conformance".to_owned(),
                            path: Some(comp_path.display().to_string()),
                            line: None,
                            column: None,
                            code: "COMPLETION_CONTRADICTION".to_owned(),
                            reason:
                                "completion record contradicts random verification mode invariants"
                                    .to_owned(),
                            hint: None,
                        });
                        return ExitCode::RuntimeOrIpcError;
                    }
                    if completion.fixture_cases_executed == 0
                        || completion.random_valid_cases_executed
                            < loaded.config.verification.proptest_cases as usize
                    {
                        report.diagnostics.push(VerifyDiagnostic {
                            stage: "conformance".to_owned(),
                            path: Some(comp_path.display().to_string()),
                            line: None,
                            column: None,
                            code: "INSUFFICIENT_CASES".to_owned(),
                            reason: format!(
                                "insufficient executed cases: fixtures={}, random_valid={} (required >= {})",
                                completion.fixture_cases_executed,
                                completion.random_valid_cases_executed,
                                loaded.config.verification.proptest_cases
                            ),
                            hint: Some("tighten `[generation.ranges]` or add missing fixture cases".to_owned()),
                        });
                        return ExitCode::InsufficientCases;
                    }
                    ExitCode::Success
                }
            }
        }
        3 => {
            if test_run.status_code == Some(0) {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(comp_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_CONTRADICTION".to_owned(),
                    reason: "completion.exit_code=3 cannot pair with test process exit 0"
                        .to_owned(),
                    hint: None,
                });
                return ExitCode::RuntimeOrIpcError;
            }
            match load_and_attach_counterexample(
                opts,
                loaded,
                &case_path,
                &completion,
                run_id,
                ir_digest,
                report,
            ) {
                Ok(()) => ExitCode::ConformanceFailure,
                Err(diag) => {
                    report.diagnostics.push(*diag);
                    ExitCode::RuntimeOrIpcError
                }
            }
        }
        4 => {
            if test_run.status_code == Some(0) {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(comp_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_CONTRADICTION".to_owned(),
                    reason: "completion.exit_code=4 cannot pair with test process exit 0"
                        .to_owned(),
                    hint: None,
                });
                return ExitCode::RuntimeOrIpcError;
            }
            let detail = extract_test_failure_detail(test_run);
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: Some(loaded.config.target.cases_file.clone()),
                line: None,
                column: None,
                code: "FIXTURE_VALIDATION_FAILED".to_owned(),
                reason: detail,
                hint: Some(
                    "check `cases_file` JSONL schema, event coverage, and `inv` validity"
                        .to_owned(),
                ),
            });
            ExitCode::ConfigOrSyntaxError
        }
        6 => {
            if test_run.status_code == Some(0) {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(comp_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_CONTRADICTION".to_owned(),
                    reason: "completion.exit_code=6 cannot pair with test process exit 0"
                        .to_owned(),
                    hint: None,
                });
                return ExitCode::RuntimeOrIpcError;
            }
            let detail = extract_test_failure_detail(test_run);
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: Some(comp_path.display().to_string()),
                line: None,
                column: None,
                code: "HARNESS_RUNTIME_FAILURE".to_owned(),
                reason: detail,
                hint: None,
            });
            ExitCode::RuntimeOrIpcError
        }
        7 => {
            if test_run.status_code == Some(0) {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(comp_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_CONTRADICTION".to_owned(),
                    reason: "completion.exit_code=7 cannot pair with test process exit 0"
                        .to_owned(),
                    hint: None,
                });
                return ExitCode::RuntimeOrIpcError;
            }
            // Explicit counterexample takes precedence over insufficient-case counts (SPEC §8).
            if case_path.is_file() {
                match load_and_attach_counterexample(
                    opts,
                    loaded,
                    &case_path,
                    &completion,
                    run_id,
                    ir_digest,
                    report,
                ) {
                    Ok(()) => return ExitCode::ConformanceFailure,
                    Err(diag) => {
                        report.diagnostics.push(*diag);
                        return ExitCode::RuntimeOrIpcError;
                    }
                }
            }
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: Some(comp_path.display().to_string()),
                line: None,
                column: None,
                code: "INSUFFICIENT_CASES".to_owned(),
                reason: format!(
                    "conformance stopped with insufficient valid cases: {}",
                    extract_test_failure_detail(test_run)
                ),
                hint: Some("tighten `[generation.ranges]` or inspect reject rate".to_owned()),
            });
            ExitCode::InsufficientCases
        }
        other => {
            report.diagnostics.push(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: Some(comp_path.display().to_string()),
                line: None,
                column: None,
                code: "UNEXPECTED_COMPLETION_EXIT_CODE".to_owned(),
                reason: format!("unexpected completion.json exit_code {other}"),
                hint: None,
            });
            ExitCode::RuntimeOrIpcError
        }
    }
}

fn load_and_attach_counterexample(
    opts: &VerifyOptions,
    loaded: &LoadedConfig,
    case_path: &Path,
    completion: &CompletionRecord,
    run_id: &str,
    ir_digest: &str,
    report: &mut VerifyReport,
) -> Result<(), Box<VerifyDiagnostic>> {
    let rec: CounterexampleRecord =
        verify_counterexample_record(case_path, &loaded.config.target.id, run_id, ir_digest)
            .map_err(|err| {
                Box::new(VerifyDiagnostic {
                    stage: "conformance".to_owned(),
                    path: Some(case_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "CASE_VERIFICATION_FAILED".to_owned(),
                    reason: err.to_string(),
                    hint: None,
                })
            })?;

    if let Some(expected_code) = completion.failure_code {
        if rec.failure_code != expected_code {
            return Err(Box::new(VerifyDiagnostic {
                stage: "conformance".to_owned(),
                path: Some(case_path.display().to_string()),
                line: None,
                column: None,
                code: "CASE_FAILURE_CODE_MISMATCH".to_owned(),
                reason: format!(
                    "case.json failure_code '{}' does not match completion.json '{}'",
                    rec.failure_code, expected_code
                ),
                hint: None,
            }));
        }
    }

    let (replay_file, replay_command) = build_replay_strings(&opts.config_path, case_path);
    report.failure = Some(FailureSummary {
        stage: rec.stage,
        code: rec.failure_code,
        input: rec.shrunk_input.clone(),
        expected: rec.expected.clone(),
        actual: rec.actual.clone(),
        invariant_passed: rec.invariant_passed,
        postcondition_passed: rec.postcondition_passed,
        replay_file: replay_file.clone(),
        replay_command,
    });
    report.counterexample = Some(CounterexampleDetail {
        original_input: rec.original_input.clone(),
        shrink_steps: rec.shrink_steps,
        fixture_expected: rec.fixture_expected.clone(),
    });
    report.diagnostics.push(VerifyDiagnostic {
        stage: "conformance".to_owned(),
        path: Some(loaded.config.target.source.clone()),
        line: None,
        column: None,
        code: rec.failure_code.as_str().to_owned(),
        reason: format!(
            "conformance failure during {:?}: {} (invariant_passed={}, postcondition_passed={})",
            rec.stage, rec.failure_code, rec.invariant_passed, rec.postcondition_passed
        ),
        hint: Some(format!(
            "replay with `{}`",
            report.failure.as_ref().expect("set").replay_command
        )),
    });
    Ok(())
}

pub(crate) fn build_replay_strings(config_path: &Path, case_path: &Path) -> (String, String) {
    let default_cfg = is_default_config_path(config_path);
    let absolute_case = abs_path(case_path);
    let replay_file = env::current_dir()
        .ok()
        .and_then(|cwd| absolute_case.strip_prefix(cwd).ok())
        .unwrap_or(case_path)
        .display()
        .to_string();

    let replay_command = if default_cfg {
        format!("lean-bridge replay {}", shell_quote(&replay_file))
    } else {
        format!(
            "lean-bridge replay {} --config {}",
            shell_quote(&replay_file),
            shell_quote(&config_path.display().to_string())
        )
    };
    (replay_file, replay_command)
}

fn is_default_config_path(path: &Path) -> bool {
    path == Path::new("lean-bridge.toml") || path == Path::new("./lean-bridge.toml")
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-' | b':'))
    {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn finalize_verify(
    opts: &VerifyOptions,
    started_at: Instant,
    mut report: VerifyReport,
    artifact_dir: Option<&Path>,
    mut exit_code: ExitCode,
) -> VerifyOutcome {
    report.duration_ms = started_at.elapsed().as_millis() as u64;
    report.exit_code = exit_code.as_i32();
    report.passed = exit_code == ExitCode::Success;

    if let Some(dir) = artifact_dir {
        let verify_path = dir.join(format!("run-{}/verify.json", report.run_id));
        if let Err(err) = write_json_atomic(&verify_path, &report) {
            report.diagnostics.push(VerifyDiagnostic {
                stage: report
                    .failed_stage
                    .clone()
                    .unwrap_or_else(|| "verify".to_owned()),
                path: Some(verify_path.display().to_string()),
                line: None,
                column: None,
                code: "VERIFY_RECORD_WRITE_FAILED".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            if exit_code == ExitCode::Success {
                exit_code = ExitCode::RuntimeOrIpcError;
                report.exit_code = exit_code.as_i32();
                report.passed = false;
                report.stages.conformance = StageStatus::Failed;
                report.failed_stage = Some("conformance".to_owned());
            }
        }
    }

    match opts.format {
        VerifyFormat::Json => {
            let json = serde_json::to_string_pretty(&report).unwrap_or_else(|e| {
                format!(
                    "{{\"schema_version\":1,\"exit_code\":6,\"passed\":false,\"error\":{:?}}}",
                    e.to_string()
                )
            });
            VerifyOutcome {
                exit_code,
                report,
                stdout: json,
                stderr: String::new(),
            }
        }
        VerifyFormat::Human => {
            let text = render_human_report(&report);
            let (stdout, stderr) = if exit_code == ExitCode::Success {
                (text, String::new())
            } else {
                (String::new(), text)
            };
            VerifyOutcome {
                exit_code,
                report,
                stdout,
                stderr,
            }
        }
    }
}

fn render_human_report(report: &VerifyReport) -> String {
    let mut out = String::new();
    let target = report.target.as_deref().unwrap_or("<unknown>");
    let _ = writeln!(
        out,
        "Lean-Rust-Bridge verify (target={target}, run_id={}, exit_code={}, duration={}ms)",
        report.run_id, report.exit_code, report.duration_ms
    );
    let _ = writeln!(
        out,
        "Stages: config={:?}, drift={:?}, audit={:?}, rust_build={:?}, conformance={:?}",
        report.stages.config,
        report.stages.drift,
        report.stages.audit,
        report.stages.rust_build,
        report.stages.conformance
    );
    if let Some(audit) = &report.audit {
        let _ = writeln!(
            out,
            "Audit: lean={}, passed={}, proofs=[{}], axioms=[{}]",
            audit.lean_version,
            audit.passed,
            audit.proofs.join(", "),
            audit.axioms.join(", ")
        );
    }
    if let Some(conf) = &report.conformance {
        let _ = writeln!(
            out,
            "Conformance: fixtures={}, random_valid={}, random_rejected={}, exhaustive_valid={}, exhaustive_rejected={}, results={{ok:{}, err:{}, panic:{}}}",
            conf.fixture_cases_executed,
            conf.random_valid_cases_executed,
            conf.random_rejected_cases,
            conf.exhaustive_valid_cases_executed,
            conf.exhaustive_rejected_cases,
            conf.result_counts.ok,
            conf.result_counts.err,
            conf.result_counts.panic
        );
        if let Some(cov) = &conf.coverage {
            let fmt_dim = |d: &lean_bridge_runtime::coverage::CoverageDimension| -> String {
                match (&d.total, &d.pct_display) {
                    (Some(t), Some(p)) => format!("{}/{t} ({p})", d.covered),
                    (Some(t), None) => format!("{}/{t} (n/a)", d.covered),
                    (None, _) => format!("{}/unbounded", d.covered),
                }
            };
            let _ = writeln!(
                out,
                "Coverage: mode={} (requested={}), exhaustive_within_domain={}, total_valid={}, unique_states={}, unique_inputs={}",
                cov.domain_scope.effective_mode,
                cov.domain_scope.requested_mode,
                cov.domain_scope.exhaustive_within_configured_domain,
                cov.total_valid_cases_executed,
                cov.unique_states,
                cov.unique_inputs
            );
            let _ = writeln!(
                out,
                "  Dimensions: states={}, events={}, transitions={}, errors={}, boundaries={}",
                fmt_dim(&cov.states),
                fmt_dim(&cov.events),
                fmt_dim(&cov.transitions),
                fmt_dim(&cov.errors),
                fmt_dim(&cov.boundaries)
            );
            if let Some(fb) = &cov.domain_scope.fallback_reason {
                let _ = writeln!(out, "  Fallback: {fb}");
            }
            let _ = writeln!(out, "  Scope: {}", cov.domain_scope.scope_disclaimer);
        }
    }
    if let Some(failure) = &report.failure {
        let _ = writeln!(
            out,
            "Failure ({:?}): {} | invariant_passed={} | postcondition_passed={} | replay: {}",
            failure.stage,
            failure.code,
            failure.invariant_passed,
            failure.postcondition_passed,
            failure.replay_command
        );
    }
    render_diagnostics(&mut out, &report.diagnostics);
    out
}

pub(crate) fn render_diagnostics(out: &mut String, diagnostics: &[VerifyDiagnostic]) {
    for d in diagnostics {
        let loc = match (d.path.as_deref(), d.line, d.column) {
            (Some(p), Some(l), Some(c)) => format!("{p}:{l}:{c} "),
            (Some(p), Some(l), None) => format!("{p}:{l} "),
            (Some(p), None, _) => format!("{p} "),
            _ => String::new(),
        };
        let _ = writeln!(out, "  [{}/{}] {loc}{}", d.stage, d.code, d.reason);
        if let Some(hint) = &d.hint {
            let _ = writeln!(out, "    hint: {hint}");
        }
    }
}

pub(crate) fn generate_run_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    let seq = RUN_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ms}-{pid}-{seq}")
}

pub(crate) fn hash_optional_file(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

fn populate_optional_lean_hashes(loaded: &LoadedConfig, hashes: &mut ExecutionHashes) {
    let target = &loaded.config.target.id;
    let lean_dir = &loaded.resolved.lean_dir;
    hashes.lean_model = hash_optional_file(&lean_dir.join(format!("Models/{target}.lean")));
    hashes.lean_proof = hash_optional_file(&lean_dir.join(format!("Proofs/{target}.lean")));
    hashes.lean_toolchain = hash_optional_file(&lean_dir.join("lean-toolchain"));
    hashes.lake_manifest = hash_optional_file(&lean_dir.join("lake-manifest.json"));
}

pub(crate) fn expected_managed_rel_paths_from_config(
    cfg: &crate::config::Config,
    target_id: &str,
) -> Vec<String> {
    let lean_dir_norm = if cfg.project.lean_dir.trim() == "." {
        ".".to_owned()
    } else {
        normalize_source_rel_path(&cfg.project.lean_dir)
            .unwrap_or_else(|_| cfg.project.lean_dir.clone())
    };
    let prefix = |rel: &str| {
        if lean_dir_norm == "." {
            rel.to_owned()
        } else {
            format!("{lean_dir_norm}/{rel}")
        }
    };
    let mut out = vec![
        prefix(&format!("Generated/{target_id}.lean")),
        prefix("Generated/Goals.lean"),
        prefix("Generated/Audit.lean"),
        prefix("Generated/Oracle.lean"),
    ];
    if let Ok(gen_rust) = normalize_source_rel_path(&cfg.project.generated_tests_path) {
        out.push(gen_rust);
    }
    out
}

pub(crate) fn expected_managed_rel_paths(loaded: &LoadedConfig, target_id: &str) -> Vec<String> {
    expected_managed_rel_paths_from_config(&loaded.config, target_id)
}

fn pick_higher_stage2_exit(a: ExitCode, b: ExitCode) -> ExitCode {
    let rank = |c: ExitCode| match c {
        ExitCode::RuntimeOrIpcError => 3,
        ExitCode::ConfigOrSyntaxError => 2,
        ExitCode::Drift => 1,
        _ => 0,
    };
    if rank(a) >= rank(b) {
        a
    } else {
        b
    }
}

fn push_config_diagnostics(stage: &str, err: &ConfigError, out: &mut Vec<VerifyDiagnostic>) {
    match err {
        ConfigError::ReadFile { path, reason } => out.push(VerifyDiagnostic {
            stage: stage.to_owned(),
            path: Some(path.display().to_string()),
            line: None,
            column: None,
            code: "CONFIG_READ_ERROR".to_owned(),
            reason: reason.clone(),
            hint: Some("verify config path exists and is readable UTF-8".to_owned()),
        }),
        ConfigError::ParseToml { path, reason } => out.push(VerifyDiagnostic {
            stage: stage.to_owned(),
            path: Some(path.display().to_string()),
            line: None,
            column: None,
            code: "CONFIG_PARSE_ERROR".to_owned(),
            reason: reason.clone(),
            hint: Some("fix TOML syntax, unknown keys, or duplicate keys".to_owned()),
        }),
        ConfigError::Validation {
            path,
            field,
            reason,
            hint,
        } => out.push(VerifyDiagnostic {
            stage: stage.to_owned(),
            path: Some(path.display().to_string()),
            line: None,
            column: None,
            code: format!("CONFIG_INVALID_{}", field.to_ascii_uppercase()),
            reason: reason.clone(),
            hint: Some(hint.clone()),
        }),
    }
}

fn push_extract_diagnostics(stage: &str, err: &ExtractError, out: &mut Vec<VerifyDiagnostic>) {
    for d in &err.diagnostics {
        out.push(VerifyDiagnostic {
            stage: stage.to_owned(),
            path: Some(d.path.clone()),
            line: d.location.map(|l| l.line),
            column: d.location.map(|l| l.column),
            code: d.code.to_owned(),
            reason: d.reason.clone(),
            hint: Some(d.hint.clone()),
        });
    }
}

fn push_sync_diagnostics(stage: &str, err: &SyncError, out: &mut Vec<VerifyDiagnostic>) {
    match err {
        SyncError::SyncEngine(se) => push_sync_engine_diagnostics(stage, se, out),
        other => out.push(VerifyDiagnostic {
            stage: stage.to_owned(),
            path: None,
            line: None,
            column: None,
            code: "SYNC_CHECK_ERROR".to_owned(),
            reason: other.to_string(),
            hint: None,
        }),
    }
}

fn push_gen_tests_diagnostics(stage: &str, err: &GenTestsError, out: &mut Vec<VerifyDiagnostic>) {
    match err {
        GenTestsError::SyncEngine(se) => push_sync_engine_diagnostics(stage, se, out),
        other => out.push(VerifyDiagnostic {
            stage: stage.to_owned(),
            path: None,
            line: None,
            column: None,
            code: "GEN_TESTS_CHECK_ERROR".to_owned(),
            reason: other.to_string(),
            hint: None,
        }),
    }
}

fn push_sync_engine_diagnostics(
    stage: &str,
    err: &crate::sync_engine::SyncEngineError,
    out: &mut Vec<VerifyDiagnostic>,
) {
    match err {
        crate::sync_engine::SyncEngineError::Drift { report } => {
            for p in &report.missing_managed {
                out.push(VerifyDiagnostic {
                    stage: stage.to_owned(),
                    path: Some(p.clone()),
                    line: None,
                    column: None,
                    code: "MISSING_MANAGED_FILE".to_owned(),
                    reason: format!("missing managed file '{p}'"),
                    hint: Some("run `lean-bridge sync` and `lean-bridge gen-tests`".to_owned()),
                });
            }
            for p in &report.updated {
                out.push(VerifyDiagnostic {
                    stage: stage.to_owned(),
                    path: Some(p.clone()),
                    line: None,
                    column: None,
                    code: "DRIFTED_MANAGED_FILE".to_owned(),
                    reason: format!("generated file '{p}' differs from current AST/config"),
                    hint: Some("re-run `lean-bridge sync` or `lean-bridge gen-tests`".to_owned()),
                });
            }
            for p in &report.missing_scaffolds {
                out.push(VerifyDiagnostic {
                    stage: stage.to_owned(),
                    path: Some(p.clone()),
                    line: None,
                    column: None,
                    code: "MISSING_SCAFFOLD_FILE".to_owned(),
                    reason: format!("missing required Lean model/proof file '{p}'"),
                    hint: Some("run `lean-bridge sync` to create initial starter files".to_owned()),
                });
            }
            for p in &report.extra_managed {
                out.push(VerifyDiagnostic {
                    stage: stage.to_owned(),
                    path: Some(p.clone()),
                    line: None,
                    column: None,
                    code: "EXTRA_MANAGED_FILE".to_owned(),
                    reason: format!("stale managed file '{p}' is no longer produced by config"),
                    hint: Some(format!("remove stale generated file `{p}`")),
                });
            }
        }
        crate::sync_engine::SyncEngineError::UnmanagedCollision { path, reason } => {
            out.push(VerifyDiagnostic {
                stage: stage.to_owned(),
                path: Some(path.clone()),
                line: None,
                column: None,
                code: "UNMANAGED_COLLISION".to_owned(),
                reason: reason.clone(),
                hint: Some("move or remove the unmanaged file before syncing".to_owned()),
            });
        }
        crate::sync_engine::SyncEngineError::InvalidPlan { path, reason } => {
            out.push(VerifyDiagnostic {
                stage: stage.to_owned(),
                path: Some(path.clone()),
                line: None,
                column: None,
                code: "INVALID_SYNC_PLAN".to_owned(),
                reason: reason.clone(),
                hint: None,
            });
        }
        crate::sync_engine::SyncEngineError::Io { path, reason, .. } => {
            out.push(VerifyDiagnostic {
                stage: stage.to_owned(),
                path: Some(path.clone()),
                line: None,
                column: None,
                code: "SYNC_IO_ERROR".to_owned(),
                reason: reason.clone(),
                hint: None,
            });
        }
    }
}

fn build_audit_summary(report: &AuditReport) -> AuditSummary {
    let proofs: Vec<String> = report
        .symbols
        .iter()
        .filter(|s| s.kind == "theorem")
        .map(|s| s.name.clone())
        .collect();
    let mut axiom_set = BTreeSet::new();
    for sym in &report.symbols {
        for ax in &sym.axioms {
            axiom_set.insert(ax.clone());
        }
    }
    AuditSummary {
        lean_version: report.lean_version.clone(),
        passed: report.passed,
        proofs,
        axioms: axiom_set.into_iter().collect(),
        allowed_axioms: report.allowed_axioms.clone(),
        symbols: report.symbols.clone(),
        violations: report.violations.clone(),
    }
}

fn verify_audit_integrity(report: &AuditReport) -> Result<(), String> {
    if !report.violations.is_empty() {
        return Err(format!(
            "audit passed=true contradicts {} violation(s)",
            report.violations.len()
        ));
    }
    for sym in &report.symbols {
        if !sym.disallowed_axioms.is_empty() {
            return Err(format!(
                "audit passed=true contradicts disallowed axioms {:?} on '{}'",
                sym.disallowed_axioms, sym.name
            ));
        }
    }
    for required in REQUIRED_SPEC_PROOFS {
        if !report.symbols.iter().any(|s| s.name == required) {
            return Err(format!(
                "audit report missing required theorem '{required}'"
            ));
        }
    }
    Ok(())
}

fn format_audit_failures(report: &AuditReport) -> String {
    let mut parts = Vec::new();
    for sym in &report.symbols {
        if !sym.disallowed_axioms.is_empty() {
            parts.push(format!("{} uses {:?}", sym.name, sym.disallowed_axioms));
        }
    }
    for v in &report.violations {
        parts.push(format!("{}: {}", v.kind, v.detail));
    }
    if parts.is_empty() {
        "audit passed=false without itemized entries".to_owned()
    } else {
        parts.join("; ")
    }
}

fn audit_error_code(err: &AuditExecutionError) -> &'static str {
    match err {
        AuditExecutionError::MissingOutput { .. } => "AUDIT_MISSING_OUTPUT",
        AuditExecutionError::Json(_) => "AUDIT_INVALID_JSON",
        AuditExecutionError::UnsupportedSchemaVersion(_) => "AUDIT_UNSUPPORTED_SCHEMA",
        AuditExecutionError::ContradictoryStatus { .. } => "AUDIT_CONTRADICTORY_STATUS",
        AuditExecutionError::UnexpectedExitCode { .. } => "AUDIT_UNEXPECTED_EXIT",
        AuditExecutionError::Io(_) => "AUDIT_IO_ERROR",
    }
}

fn extract_test_target_stem(generated_tests_path: &str) -> Result<String, String> {
    let norm = normalize_source_rel_path(generated_tests_path)?;
    let stem = norm
        .rsplit('/')
        .next()
        .and_then(|name| name.strip_suffix(".rs"))
        .ok_or_else(|| format!("expected `.rs` file for generated_tests_path, got '{norm}'"))?;
    if stem.is_empty() {
        return Err("empty test target stem".to_owned());
    }
    Ok(stem.to_owned())
}

#[derive(Debug, Deserialize)]
struct CargoMessageHeader {
    reason: Option<String>,
    manifest_path: Option<PathBuf>,
    target: Option<CargoArtifactTarget>,
    executable: Option<PathBuf>,
    message: Option<CargoCompilerDiagnostic>,
}

#[derive(Debug, Deserialize)]
struct CargoArtifactTarget {
    kind: Vec<String>,
    name: String,
}

#[derive(Debug, Deserialize)]
struct CargoCompilerDiagnostic {
    level: String,
    message: String,
    code: Option<CargoDiagCode>,
    rendered: Option<String>,
    spans: Vec<CargoDiagSpan>,
}

#[derive(Debug, Deserialize)]
struct CargoDiagCode {
    code: String,
}

#[derive(Debug, Deserialize)]
struct CargoDiagSpan {
    file_name: String,
    line_start: usize,
    column_start: usize,
    is_primary: bool,
}

fn extract_test_executable(
    stdout: &str,
    expected_manifest_path: &Path,
    expected_stem: &str,
) -> Result<PathBuf, String> {
    let expected_norm = normalize_path_for_match(expected_manifest_path);
    let mut matches = BTreeSet::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(msg) = serde_json::from_str::<CargoMessageHeader>(line) else {
            continue;
        };
        if msg.reason.as_deref() != Some("compiler-artifact") {
            continue;
        }
        let Some(target) = &msg.target else {
            continue;
        };
        if target.name != expected_stem || !target.kind.iter().any(|k| k == "test") {
            continue;
        }
        if let Some(mpath) = &msg.manifest_path {
            if normalize_path_for_match(mpath) != expected_norm {
                continue;
            }
        }
        if let Some(exe) = msg.executable {
            matches.insert(exe);
        }
    }

    if matches.len() == 1 {
        Ok(matches.into_iter().next().expect("single match"))
    } else if matches.is_empty() {
        Err(format!(
            "cargo test JSON output did not emit an executable for test target '{expected_stem}'"
        ))
    } else {
        Err(format!(
            "cargo test JSON output matched multiple ({}) executables for test target '{expected_stem}'",
            matches.len()
        ))
    }
}

fn push_cargo_compiler_diagnostics(
    stdout: &str,
    stderr: &str,
    fallback_path: &str,
    out: &mut Vec<VerifyDiagnostic>,
) {
    let mut count = 0usize;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(hdr) = serde_json::from_str::<CargoMessageHeader>(line) else {
            continue;
        };
        if hdr.reason.as_deref() != Some("compiler-message") {
            continue;
        }
        let Some(diag) = hdr.message else {
            continue;
        };
        if diag.level != "error" {
            continue;
        }
        let primary = diag
            .spans
            .iter()
            .find(|s| s.is_primary)
            .or(diag.spans.first());
        let reason = diag
            .rendered
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&diag.message)
            .to_owned();
        out.push(VerifyDiagnostic {
            stage: "rust_build".to_owned(),
            path: Some(
                primary
                    .map(|s| s.file_name.clone())
                    .unwrap_or_else(|| fallback_path.to_owned()),
            ),
            line: primary.map(|s| s.line_start),
            column: primary.map(|s| s.column_start),
            code: diag
                .code
                .map(|c| c.code)
                .unwrap_or_else(|| "RUST_COMPILE_ERROR".to_owned()),
            reason,
            hint: Some("fix Rust compilation or public API contract mismatch".to_owned()),
        });
        count += 1;
    }

    if count == 0 {
        let trimmed = stderr.trim();
        out.push(VerifyDiagnostic {
            stage: "rust_build".to_owned(),
            path: Some(fallback_path.to_owned()),
            line: None,
            column: None,
            code: "CARGO_BUILD_FAILED".to_owned(),
            reason: if trimmed.is_empty() {
                "cargo test --no-run failed without compiler diagnostics".to_owned()
            } else {
                compact_stderr(trimmed)
            },
            hint: Some("verify Cargo.lock is up to date for `--locked` build".to_owned()),
        });
    }
}

pub(crate) fn abs_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn abs_path_string(path: &Path) -> String {
    abs_path(path).display().to_string()
}

fn extract_cargo_lock_package_version(lock_path: &Path, pkg_name: &str) -> Option<String> {
    let raw = fs::read_to_string(lock_path).ok()?;
    let mut in_matching_pkg = false;
    let target_line = format!("name = \"{pkg_name}\"");
    for line in raw.lines().map(str::trim) {
        if line == "[[package]]" {
            in_matching_pkg = false;
        } else if line == target_line {
            in_matching_pkg = true;
        } else if in_matching_pkg {
            if let Some(rest) = line.strip_prefix("version = \"") {
                if let Some(ver) = rest.strip_suffix('"') {
                    return Some(ver.to_owned());
                }
            }
        }
    }
    None
}

pub(crate) fn extract_test_failure_detail(run: &CommandCaptureResult) -> String {
    let combined = format!("{}\n{}", run.stdout, run.stderr);
    if let Some(line) = combined
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find(|l| l.contains("[lean-bridge exit="))
    {
        return line.to_owned();
    }
    let summary = compact_stderr(&combined);
    if summary.is_empty() {
        "no diagnostic output from test binary".to_owned()
    } else {
        summary
    }
}

pub(crate) fn compact_stderr(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= 1024 {
        trimmed.to_owned()
    } else {
        let mut cut = 1024;
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}...", &trimmed[..cut])
    }
}

pub(crate) fn cargo_build_test(
    rust_manifest: &Path,
    test_target: &str,
    configure: impl FnOnce(&mut Command),
) -> CommandCaptureResult {
    let mut command = Command::new(resolve_cargo_bin());
    command
        .args(["test", "--locked", "--manifest-path"])
        .arg(rust_manifest)
        .args(["--test", test_target, "--no-run", "--message-format=json"])
        .stdin(Stdio::null());
    configure(&mut command);
    run_command_captured(command, None, MAX_JSON_STDOUT_BYTES)
}

pub(crate) fn run_command_captured(
    mut cmd: Command,
    timeout: Option<Duration>,
    stdout_limit: usize,
) -> CommandCaptureResult {
    let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(err) => {
            return CommandCaptureResult {
                status_code: None,
                timed_out: false,
                spawn_error: Some(err.to_string()),
                stdout: String::new(),
                stderr: String::new(),
            };
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = stdout_pipe.map(|r| thread::spawn(move || drain_capped(r, stdout_limit)));
    let err_handle =
        stderr_pipe.map(|r| thread::spawn(move || drain_capped(r, MAX_LOG_CAPTURE_BYTES)));

    match timeout {
        None => {
            let status = child.wait();
            let stdout = join_capture(out_handle);
            let stderr = join_capture(err_handle);
            match status {
                Ok(s) => CommandCaptureResult {
                    status_code: s.code(),
                    timed_out: false,
                    spawn_error: None,
                    stdout,
                    stderr,
                },
                Err(e) => CommandCaptureResult {
                    status_code: None,
                    timed_out: false,
                    spawn_error: Some(e.to_string()),
                    stdout,
                    stderr,
                },
            }
        }
        Some(limit) => wait_with_timeout(&mut child, out_handle, err_handle, limit),
    }
}

fn wait_with_timeout(
    child: &mut Child,
    out_handle: Option<thread::JoinHandle<String>>,
    err_handle: Option<thread::JoinHandle<String>>,
    limit: Duration,
) -> CommandCaptureResult {
    let deadline = Instant::now() + limit;
    let mut poll = Duration::from_millis(PIPE_POLL_INITIAL_MS);
    loop {
        match child.try_wait() {
            Ok(Some(status))
                if out_handle
                    .as_ref()
                    .is_none_or(thread::JoinHandle::is_finished)
                    && err_handle
                        .as_ref()
                        .is_none_or(thread::JoinHandle::is_finished) =>
            {
                return CommandCaptureResult {
                    status_code: status.code(),
                    timed_out: false,
                    spawn_error: None,
                    stdout: join_capture(out_handle),
                    stderr: join_capture(err_handle),
                };
            }
            Ok(Some(_)) | Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Deliberately skip blocking thread::join() here in case a grandchild holds pipes open.
                    return CommandCaptureResult {
                        status_code: None,
                        timed_out: true,
                        spawn_error: None,
                        stdout: String::new(),
                        stderr: "process timed out".to_owned(),
                    };
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(poll.min(remaining));
                poll = (poll * 2).min(Duration::from_millis(PIPE_POLL_MAX_MS));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return CommandCaptureResult {
                    status_code: None,
                    timed_out: false,
                    spawn_error: Some(err.to_string()),
                    stdout: String::new(),
                    stderr: String::new(),
                };
            }
        }
    }
}

fn drain_capped<R: Read>(mut reader: R, limit: usize) -> String {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        let rem = limit.saturating_sub(out.len());
        if rem > 0 {
            out.extend_from_slice(&buf[..n.min(rem)]);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn join_capture(handle: Option<thread::JoinHandle<String>>) -> String {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gen_tests::{run_gen_tests, GenTestsOptions};
    use crate::sync::{run_sync, SyncOptions};
    use lean_bridge_runtime::record::{build_dependency_versions, RECORD_SCHEMA_VERSION};
    use lean_bridge_runtime::strict_json::parse_strict;
    use lean_bridge_runtime::test_support::TestTempDir;
    use std::cell::RefCell;

    const COUNTER_SRC: &str = r#"/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub count: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Inc,
    Dec,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Full,
    Empty,
}

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}
"#;

    type RunActionFn = Box<dyn FnMut(&Path, &BTreeMap<String, String>) -> CommandCaptureResult>;

    struct MockRunner {
        create_bins: bool,
        lake_build: CommandCaptureResult,
        audit_run: CommandCaptureResult,
        warm_result: Result<(), String>,
        cargo_build: CommandCaptureResult,
        create_test_exe: bool,
        run_action: RefCell<Option<RunActionFn>>,
    }

    impl MockRunner {
        fn healthy(create_test_exe: bool) -> Self {
            Self {
                create_bins: true,
                lake_build: ok_capture("", ""),
                audit_run: ok_capture(&sample_audit_json("Counter", true), ""),
                warm_result: Ok(()),
                cargo_build: ok_capture("", ""),
                create_test_exe,
                run_action: RefCell::new(None),
            }
        }
    }

    impl VerifyRunner for MockRunner {
        fn lake_build_audit_oracle(&self, lean_dir: &Path) -> CommandCaptureResult {
            if self.create_bins && self.lake_build.status_code == Some(0) {
                let bin_dir = lean_dir.join(".lake/build/bin");
                fs::create_dir_all(&bin_dir).unwrap();
                let suffix = env::consts::EXE_SUFFIX;
                fs::write(bin_dir.join(format!("audit{suffix}")), b"stub").unwrap();
                fs::write(bin_dir.join(format!("oracle{suffix}")), b"stub").unwrap();
            }
            self.lake_build.clone()
        }

        fn run_lake_audit_bin(&self, _lean_dir: &Path, _audit_bin: &Path) -> CommandCaptureResult {
            self.audit_run.clone()
        }

        fn warm_oracle_bin(
            &self,
            _lean_dir: &Path,
            _oracle_bin: &Path,
            _timeout_ms: u64,
        ) -> Result<(), String> {
            self.warm_result.clone()
        }

        fn cargo_build_test(
            &self,
            rust_manifest: &Path,
            test_target: &str,
        ) -> CommandCaptureResult {
            if self.cargo_build.status_code == Some(0) && !self.cargo_build.stdout.is_empty() {
                return self.cargo_build.clone();
            }
            if !self.create_test_exe || self.cargo_build.status_code != Some(0) {
                return self.cargo_build.clone();
            }
            let base = rust_manifest.parent().unwrap();
            let exe = base.join(format!("target/mock_test_bin{}", env::consts::EXE_SUFFIX));
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(&exe, b"exe").unwrap();
            let mpath = normalize_path_for_match(rust_manifest);
            let line = serde_json::json!({
                "reason": "compiler-artifact",
                "manifest_path": mpath,
                "target": { "kind": ["test"], "name": test_target },
                "executable": exe,
            });
            ok_capture(&format!("{line}\n"), "")
        }

        fn run_test_binary(
            &self,
            _exe: &Path,
            _cwd: &Path,
            envs: &BTreeMap<String, String>,
            _timeout_ms: u64,
        ) -> CommandCaptureResult {
            if let Some(cb) = self.run_action.borrow_mut().as_mut() {
                let art_dir = PathBuf::from(&envs["LEAN_BRIDGE_ARTIFACT_DIR"]);
                return cb(&art_dir, envs);
            }
            ok_capture("test lean_bridge_conformance ... ok\n", "")
        }

        fn probe_version(
            &self,
            program: &str,
            _args: &[&str],
            _cwd: Option<&Path>,
        ) -> Option<String> {
            Some(format!("{program} 1.0.0-test"))
        }
    }

    fn ok_capture(stdout: &str, stderr: &str) -> CommandCaptureResult {
        CommandCaptureResult {
            status_code: Some(0),
            timed_out: false,
            spawn_error: None,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    fn sample_audit_json(target: &str, passed: bool) -> String {
        let disallowed = if passed {
            serde_json::json!([])
        } else {
            serde_json::json!(["sorryAx"])
        };
        serde_json::json!({
            "schema_version": 1,
            "target": target,
            "lean_version": "4.34.1",
            "passed": passed,
            "allowed_axioms": ["propext", "Classical.choice", "Quot.sound"],
            "symbols": [
                {
                    "name": "Spec.init_ok",
                    "kind": "theorem",
                    "axioms": ["propext"],
                    "disallowed_axioms": []
                },
                {
                    "name": "Spec.step_ok",
                    "kind": "theorem",
                    "axioms": ["propext"],
                    "disallowed_axioms": disallowed
                }
            ],
            "violations": []
        })
        .to_string()
    }

    fn setup_synced_counter_project(label: &str) -> (TestTempDir, PathBuf, String) {
        let tmp = TestTempDir::new(label);
        let root = tmp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"counter-verify-unit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/counter.rs\"\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            "[[package]]\nname = \"proptest\"\nversion = \"1.12.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/counter.rs"), COUNTER_SRC).unwrap();
        fs::create_dir_all(root.join("spec")).unwrap();
        fs::write(
            root.join("spec/lean-toolchain"),
            "leanprover/lean4:v4.34.1\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("cases")).unwrap();
        fs::write(
            root.join("cases/counter.jsonl"),
            "{\"name\":\"inc\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}\n",
        )
        .unwrap();
        let cfg_path = root.join("lean-bridge.toml");
        fs::write(
            &cfg_path,
            "schema_version = 1\n\n\
             [project]\n\
             rust_manifest = \"Cargo.toml\"\n\
             lean_dir = \"spec\"\n\
             generated_tests_path = \"tests/lean_bridge_generated.rs\"\n\n\
             [target]\n\
             id = \"Counter\"\n\
             source = \"src/counter.rs\"\n\
             module = \"counter\"\n\
             transition = \"step\"\n\
             cases_file = \"cases/counter.jsonl\"\n\n\
             [generation.ranges]\n\
             \"State.count\" = [0, 3]\n\n\
             [verification]\n\
             oracle_mode = \"bridge\"\n\
             proptest_cases = 10\n\
             max_rejects = 100\n\
             seed = 42\n",
        )
        .unwrap();
        let sync_out = run_sync(&SyncOptions {
            config_path: cfg_path.clone(),
            check: false,
        })
        .unwrap();
        run_gen_tests(&GenTestsOptions {
            config_path: cfg_path.clone(),
            check: false,
        })
        .unwrap();
        (tmp, cfg_path, sync_out.ir_digest)
    }

    struct CompSpec<'a> {
        run_id: &'a str,
        ir_digest: &'a str,
        exit_code: i32,
        passed: bool,
        seed: u64,
        fixtures: usize,
        random_valid: usize,
        failure_code: Option<HarnessFailureCode>,
        case_file: Option<String>,
    }

    fn write_comp(artifact_dir: &Path, spec: CompSpec<'_>) {
        let comp = CompletionRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            run_id: spec.run_id.to_owned(),
            ir_digest: spec.ir_digest.to_owned(),
            exit_code: spec.exit_code,
            passed: spec.passed,
            fixture_cases_executed: spec.fixtures,
            random_valid_cases_executed: spec.random_valid,
            random_rejected_cases: 1,
            exhaustive_valid_cases_executed: 0,
            exhaustive_rejected_cases: 0,
            event_counts: BTreeMap::from([("Inc".to_owned(), 6), ("Dec".to_owned(), 5)]),
            result_counts: ResultCounts {
                ok: 8,
                err: 3,
                panic: usize::from(spec.failure_code == Some(HarnessFailureCode::RustPanic)),
            },
            duration_ms: 12,
            seed: spec.seed,
            rng_algorithm: "ChaCha".to_owned(),
            failure_code: spec.failure_code,
            case_file: spec.case_file,
            coverage: None,
        };
        let p = completion_json_path(artifact_dir, spec.run_id).unwrap();
        write_json_atomic(&p, &comp).unwrap();
    }

    #[test]
    fn verify_covers_exit_0_to_7_priority_seed_override_and_json_contract() {
        let (tmp, cfg_path, ir_digest) = setup_synced_counter_project("p1-6a-mock-matrix");

        // Exit 0 with --seed 99 (must NOT cause Stage 2 drift!)
        let runner = MockRunner::healthy(true);
        let d0 = ir_digest.clone();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            assert_eq!(envs["LEAN_BRIDGE_SEED"], "99");
            assert_eq!(envs["LEAN_BRIDGE_PROPTEST_VERSION"], "1.12.0");
            assert_eq!(envs["LEAN_BRIDGE_LEAN_VERSION"], "4.34.1");
            write_comp(
                art_dir,
                CompSpec {
                    run_id: &envs["LEAN_BRIDGE_RUN_ID"],
                    ir_digest: &d0,
                    exit_code: 0,
                    passed: true,
                    seed: 99,
                    fixtures: 1,
                    random_valid: 10,
                    failure_code: None,
                    case_file: None,
                },
            );
            ok_capture("test lean_bridge_conformance ... ok\n", "")
        }));
        let out0 = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: Some("99".to_owned()),
            },
            &runner,
        );
        assert_eq!(out0.exit_code, ExitCode::Success);
        let json0: serde_json::Value = parse_strict(&out0.stdout).unwrap();
        assert_eq!(json0["exit_code"], 0);
        assert_eq!(json0["seed"], "99");
        assert_eq!(json0["stages"]["conformance"], "passed");
        assert_eq!(
            json0["audit"]["proofs"],
            serde_json::json!(["Spec.init_ok", "Spec.step_ok"])
        );
        assert!(json0["execution_record"]["hashes"]["ir"].is_string());
        assert!(json0["execution_record"]["hashes"]["cargo_lock"].is_string());

        // Exit 4: invalid --seed emits valid schema JSON with config=failed and rest skipped
        let out4_seed = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: Some("01".to_owned()),
            },
            &runner,
        );
        assert_eq!(out4_seed.exit_code, ExitCode::ConfigOrSyntaxError);
        let j4: serde_json::Value = parse_strict(&out4_seed.stdout).unwrap();
        assert_eq!(j4["stages"]["config"], "failed");
        assert_eq!(j4["stages"]["drift"], "skipped");

        // Exit 3 on RUST_PANIC -> explicit "expected": null + replay_command + invariant/postcondition bools
        let d3 = ir_digest.clone();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let rid = &envs["LEAN_BRIDGE_RUN_ID"];
            let cpath = case_json_path(art_dir, rid).unwrap();
            let rec = CounterexampleRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: "Counter".to_owned(),
                run_id: rid.clone(),
                ir_digest: d3.clone(),
                stage: CaseStage::Proptest,
                failure_code: HarnessFailureCode::RustPanic,
                original_input: CaseInput {
                    state: serde_json::json!({"count":"2"}),
                    event: serde_json::json!({"tag":"Inc"}),
                },
                shrunk_input: CaseInput {
                    state: serde_json::json!({"count":"1"}),
                    event: serde_json::json!({"tag":"Inc"}),
                },
                shrink_steps: 1,
                expected: None,
                fixture_expected: None,
                actual: RecordedActual::panic("boom"),
                invariant_passed: false,
                postcondition_passed: false,
                seed: 42,
                rng_algorithm: "ChaCha".to_owned(),
                dependency_versions: build_dependency_versions(&BTreeMap::new()),
            };
            write_json_atomic(&cpath, &rec).unwrap();
            write_comp(
                art_dir,
                CompSpec {
                    run_id: rid,
                    ir_digest: &d3,
                    exit_code: 3,
                    passed: false,
                    seed: 42,
                    fixtures: 1,
                    random_valid: 1,
                    failure_code: Some(HarnessFailureCode::RustPanic),
                    case_file: Some(cpath.display().to_string()),
                },
            );
            CommandCaptureResult {
                status_code: Some(101),
                timed_out: false,
                spawn_error: None,
                stdout: "[lean-bridge exit=3] panic\n".to_owned(),
                stderr: String::new(),
            }
        }));
        let out3 = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out3.exit_code, ExitCode::ConformanceFailure);
        let j3: serde_json::Value = parse_strict(&out3.stdout).unwrap();
        assert_eq!(j3["code"], "RUST_PANIC");
        assert!(j3.get("expected").is_some() && j3["expected"].is_null());
        assert_eq!(j3["invariant_passed"], false);
        assert_eq!(j3["postcondition_passed"], false);
        assert!(j3["replay_command"]
            .as_str()
            .unwrap()
            .contains("lean-bridge replay "));

        // Exit 7 + valid case.json on disk -> Exit 3 takes precedence over Exit 7!
        let d37 = ir_digest.clone();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let rid = &envs["LEAN_BRIDGE_RUN_ID"];
            let cpath = case_json_path(art_dir, rid).unwrap();
            let rec = CounterexampleRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: "Counter".to_owned(),
                run_id: rid.clone(),
                ir_digest: d37.clone(),
                stage: CaseStage::Fixtures,
                failure_code: HarnessFailureCode::FixtureModelMismatch,
                original_input: CaseInput {
                    state: serde_json::json!({"count":"0"}),
                    event: serde_json::json!({"tag":"Inc"}),
                },
                shrunk_input: CaseInput {
                    state: serde_json::json!({"count":"0"}),
                    event: serde_json::json!({"tag":"Inc"}),
                },
                shrink_steps: 0,
                expected: Some(serde_json::json!({"ok":{"count":"1"}})),
                fixture_expected: Some(serde_json::json!({"ok":{"count":"2"}})),
                actual: RecordedActual::Ok(serde_json::json!({"count":"1"})),
                invariant_passed: true,
                postcondition_passed: true,
                seed: 42,
                rng_algorithm: "ChaCha".to_owned(),
                dependency_versions: build_dependency_versions(&BTreeMap::new()),
            };
            write_json_atomic(&cpath, &rec).unwrap();
            write_comp(
                art_dir,
                CompSpec {
                    run_id: rid,
                    ir_digest: &d37,
                    exit_code: 7,
                    passed: false,
                    seed: 42,
                    fixtures: 1,
                    random_valid: 0,
                    failure_code: None,
                    case_file: None,
                },
            );
            CommandCaptureResult {
                status_code: Some(101),
                timed_out: false,
                spawn_error: None,
                stdout: String::new(),
                stderr: String::new(),
            }
        }));
        let out_prio = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Human,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out_prio.exit_code, ExitCode::ConformanceFailure);
        assert!(out_prio.stdout.is_empty() && out_prio.stderr.contains("FIXTURE_MODEL_MISMATCH"));

        // Pure Exit 7 (exit_code=0 with 0 executed random cases)
        let d7 = ir_digest.clone();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            write_comp(
                art_dir,
                CompSpec {
                    run_id: &envs["LEAN_BRIDGE_RUN_ID"],
                    ir_digest: &d7,
                    exit_code: 0,
                    passed: true,
                    seed: 42,
                    fixtures: 1,
                    random_valid: 0,
                    failure_code: None,
                    case_file: None,
                },
            );
            ok_capture("", "")
        }));
        let out7 = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out7.exit_code, ExitCode::InsufficientCases);

        // Exit 6 when completion.seed disagrees with --seed override
        let d6 = ir_digest.clone();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            write_comp(
                art_dir,
                CompSpec {
                    run_id: &envs["LEAN_BRIDGE_RUN_ID"],
                    ir_digest: &d6,
                    exit_code: 0,
                    passed: true,
                    seed: 123,
                    fixtures: 1,
                    random_valid: 10,
                    failure_code: None,
                    case_file: None,
                },
            );
            ok_capture("", "")
        }));
        let out6_seed = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: Some("99".to_owned()),
            },
            &runner,
        );
        assert_eq!(out6_seed.exit_code, ExitCode::RuntimeOrIpcError);

        // Exit 6 when test times out or dies by signal
        *runner.run_action.borrow_mut() = Some(Box::new(|_, _| CommandCaptureResult {
            status_code: None,
            timed_out: true,
            spawn_error: None,
            stdout: String::new(),
            stderr: "timeout".to_owned(),
        }));
        let out6_to = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out6_to.exit_code, ExitCode::RuntimeOrIpcError);

        // Exit 5 on cargo compile error (stderr fallback when no compiler-message emitted)
        let mut build_fail_runner = MockRunner::healthy(true);
        build_fail_runner.cargo_build = CommandCaptureResult {
            status_code: Some(101),
            timed_out: false,
            spawn_error: None,
            stdout: String::new(),
            stderr: "error: Cargo.lock needs to be updated".to_owned(),
        };
        let out5 = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &build_fail_runner,
        );
        assert_eq!(out5.exit_code, ExitCode::RustCompileError);
        assert_eq!(out5.report.stages.rust_build, StageStatus::Failed);
        assert_eq!(out5.report.stages.conformance, StageStatus::Skipped);

        // Exit 2 on Audit failure vs Exit 6 on mismatched audit target
        let mut audit_fail = MockRunner::healthy(true);
        audit_fail.audit_run = CommandCaptureResult {
            status_code: Some(2),
            timed_out: false,
            spawn_error: None,
            stdout: sample_audit_json("Counter", false),
            stderr: String::new(),
        };
        let out2 = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &audit_fail,
        );
        assert_eq!(out2.exit_code, ExitCode::ProofAuditFailure);

        audit_fail.audit_run.stdout = sample_audit_json("OtherTarget", false);
        let out6_target = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &audit_fail,
        );
        assert_eq!(out6_target.exit_code, ExitCode::RuntimeOrIpcError);

        // Exit 1 on managed drift
        fs::write(
            tmp.path().join("tests/lean_bridge_generated.rs"),
            "// @lean-bridge:managed DO NOT EDIT\n// drifted\n",
        )
        .unwrap();
        let out1 = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out1.exit_code, ExitCode::Drift);
        assert_eq!(out1.report.stages.drift, StageStatus::Failed);
        assert_eq!(out1.report.stages.audit, StageStatus::Skipped);

        // Exit 4 beats Exit 1 when unmanaged file collides at generated_tests_path alongside drifted Lean file
        fs::write(
            tmp.path().join("spec/Generated/Counter.lean"),
            "-- @lean-bridge:managed DO NOT EDIT\n-- drifted\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("tests/lean_bridge_generated.rs"),
            "// unmanaged user file\n",
        )
        .unwrap();
        let out4_collision = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path,
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out4_collision.exit_code, ExitCode::ConfigOrSyntaxError);

        // shell_quote helper edge cases
        assert_eq!(
            shell_quote("target/run-1/case.json"),
            "target/run-1/case.json"
        );
        assert_eq!(
            shell_quote("dir with space/a'b.toml"),
            "'dir with space/a'\\''b.toml'"
        );
    }

    #[test]
    fn verify_covers_config_drift_audit_build_and_runner_error_branches() {
        let runner = MockRunner::healthy(true);

        // Missing config file -> ReadFile Exit 4; bad TOML -> ParseToml Exit 4; invalid schema -> Validation Exit 4
        let bad_tmp = TestTempDir::new("p1-6a-cfg-errors");
        let missing_out = run_verify_with_runner(
            &VerifyOptions {
                config_path: bad_tmp.path().join("missing.toml"),
                format: VerifyFormat::Human,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(missing_out.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(missing_out.stderr.contains("CONFIG_READ_ERROR"));

        let bad_toml = bad_tmp.path().join("bad.toml");
        fs::write(&bad_toml, "not = [valid toml").unwrap();
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: bad_toml.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &runner,
            )
            .exit_code,
            ExitCode::ConfigOrSyntaxError
        );
        fs::write(&bad_toml, "schema_version = 99\n").unwrap();
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: bad_toml,
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &runner,
            )
            .exit_code,
            ExitCode::ConfigOrSyntaxError
        );

        let (tmp, cfg_path, ir_digest) = setup_synced_counter_project("p1-6a-branches");

        // Stage 3: lake_build spawn error, signal/timeout, build failure (Exit 2), missing bins (Exit 6)
        let mut r = MockRunner::healthy(true);
        r.lake_build.spawn_error = Some("missing lake".to_owned());
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &r,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
        r.lake_build = CommandCaptureResult {
            status_code: None,
            timed_out: false,
            spawn_error: None,
            stdout: String::new(),
            stderr: "killed".to_owned(),
        };
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &r,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
        r.lake_build.status_code = Some(1);
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &r,
            )
            .exit_code,
            ExitCode::ProofAuditFailure
        );

        let mut no_bins = MockRunner::healthy(true);
        no_bins.create_bins = false;
        let _ = fs::remove_dir_all(tmp.path().join("spec/.lake"));
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &no_bins,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );

        // Audit spawn error, invalid audit JSON, integrity failures (missing Spec.step_ok / violations / disallowed), warmup error
        let mut audit_err = MockRunner::healthy(true);
        audit_err.audit_run.spawn_error = Some("exec err".to_owned());
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &audit_err,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
        audit_err.audit_run = ok_capture("", "");
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &audit_err,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );

        // `passed=true` with missing theorem or non-empty violation -> Exit 6 integrity failure
        let bad_integrity_cases = [
            serde_json::json!({
                "schema_version": 1, "target": "Counter", "lean_version": "4.34.1", "passed": true,
                "allowed_axioms": ["propext"],
                "symbols": [{ "name": "Spec.init_ok", "kind": "theorem", "axioms": [], "disallowed_axioms": [] }],
                "violations": []
            }),
            serde_json::json!({
                "schema_version": 1, "target": "Counter", "lean_version": "4.34.1", "passed": true,
                "allowed_axioms": ["propext"],
                "symbols": [
                    { "name": "Spec.init_ok", "kind": "theorem", "axioms": [], "disallowed_axioms": [] },
                    { "name": "Spec.step_ok", "kind": "theorem", "axioms": [], "disallowed_axioms": ["sorryAx"] }
                ],
                "violations": []
            }),
            serde_json::json!({
                "schema_version": 1, "target": "Counter", "lean_version": "4.34.1", "passed": true,
                "allowed_axioms": ["propext"], "symbols": [],
                "violations": [{ "name": "bad", "module": "M", "kind": "opaque", "detail": "no" }]
            }),
        ];
        for json_case in bad_integrity_cases {
            let mut ir_runner = MockRunner::healthy(true);
            ir_runner.audit_run = ok_capture(&json_case.to_string(), "");
            assert_eq!(
                run_verify_with_runner(
                    &VerifyOptions {
                        config_path: cfg_path.clone(),
                        format: VerifyFormat::Json,
                        seed_override: None,
                    },
                    &ir_runner,
                )
                .exit_code,
                ExitCode::RuntimeOrIpcError
            );
        }

        let mut warm_fail = MockRunner::healthy(true);
        warm_fail.warm_result = Err("dyld fail".to_owned());
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &warm_fail,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );

        // Stage 4: cargo spawn err, abnormal exit, no artifact, multiple artifacts, missing exe file, JSON compiler-message
        let mut cargo_runner = MockRunner::healthy(true);
        cargo_runner.cargo_build.spawn_error = Some("no cargo".to_owned());
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &cargo_runner,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
        cargo_runner.cargo_build = CommandCaptureResult {
            status_code: None,
            timed_out: false,
            spawn_error: None,
            stdout: String::new(),
            stderr: "sigkill".to_owned(),
        };
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &cargo_runner,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
        cargo_runner.cargo_build = ok_capture("{not-json\n", "");
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &cargo_runner,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
        let msg_json = serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error",
                "message": "mismatched types",
                "code": { "code": "E0308" },
                "rendered": "error[E0308]: mismatched types",
                "spans": [{ "file_name": "src/counter.rs", "line_start": 10, "column_start": 5, "is_primary": true }]
            }
        });
        cargo_runner.cargo_build = CommandCaptureResult {
            status_code: Some(101),
            timed_out: false,
            spawn_error: None,
            stdout: format!("{msg_json}\n"),
            stderr: String::new(),
        };
        let out_span = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Human,
                seed_override: None,
            },
            &cargo_runner,
        );
        assert_eq!(out_span.exit_code, ExitCode::RustCompileError);
        assert_eq!(out_span.report.diagnostics[0].code, "E0308");
        assert_eq!(out_span.report.diagnostics[0].line, Some(10));

        // Stage 5: spawn error, missing completion.json, completion exit_code 4 / 6 / 99, exit_code 0 contradiction, exit_code 3 without case.json
        let s5 = MockRunner::healthy(true);
        *s5.run_action.borrow_mut() = Some(Box::new(|_, _| CommandCaptureResult {
            status_code: None,
            timed_out: false,
            spawn_error: Some("enoent".to_owned()),
            stdout: String::new(),
            stderr: String::new(),
        }));
        assert_eq!(
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format: VerifyFormat::Json,
                    seed_override: None,
                },
                &s5,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );

        let d = ir_digest.clone();
        for (exit_in, passed_in, expected_out) in [
            (4, false, ExitCode::ConfigOrSyntaxError),
            (6, false, ExitCode::RuntimeOrIpcError),
            (2, false, ExitCode::RuntimeOrIpcError),
            (3, false, ExitCode::RuntimeOrIpcError), // missing case.json -> Exit 6
        ] {
            let dc = d.clone();
            *s5.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                write_comp(
                    art_dir,
                    CompSpec {
                        run_id: &envs["LEAN_BRIDGE_RUN_ID"],
                        ir_digest: &dc,
                        exit_code: exit_in,
                        passed: passed_in,
                        seed: 42,
                        fixtures: 1,
                        random_valid: 1,
                        failure_code: None,
                        case_file: None,
                    },
                );
                CommandCaptureResult {
                    status_code: Some(101),
                    timed_out: false,
                    spawn_error: None,
                    stdout: "[lean-bridge exit=4] fixture invalid\n".to_owned(),
                    stderr: String::new(),
                }
            }));
            assert_eq!(
                run_verify_with_runner(
                    &VerifyOptions {
                        config_path: cfg_path.clone(),
                        format: VerifyFormat::Json,
                        seed_override: None,
                    },
                    &s5,
                )
                .exit_code,
                expected_out
            );
        }

        // Contradiction: exit_code=0 when process exited 101, AND exit_code=4/7 when process exited 0
        for (c_code, c_passed, p_code) in [(0, true, 101), (4, false, 0), (7, false, 0)] {
            let dc = d.clone();
            *s5.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                write_comp(
                    art_dir,
                    CompSpec {
                        run_id: &envs["LEAN_BRIDGE_RUN_ID"],
                        ir_digest: &dc,
                        exit_code: c_code,
                        passed: c_passed,
                        seed: 42,
                        fixtures: 1,
                        random_valid: 10,
                        failure_code: None,
                        case_file: None,
                    },
                );
                CommandCaptureResult {
                    status_code: Some(p_code),
                    timed_out: false,
                    spawn_error: None,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            }));
            assert_eq!(
                run_verify_with_runner(
                    &VerifyOptions {
                        config_path: cfg_path.clone(),
                        format: VerifyFormat::Json,
                        seed_override: None,
                    },
                    &s5,
                )
                .exit_code,
                ExitCode::RuntimeOrIpcError
            );
        }

        // Drift variants: missing scaffold & extra managed file -> Exit 1 with distinct diagnostics
        fs::remove_file(tmp.path().join("spec/Models/Counter.lean")).unwrap();
        fs::write(
            tmp.path().join("tests/stale_generated.rs"),
            "// @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=00)\n",
        )
        .unwrap();
        let drift_extra = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path,
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(drift_extra.exit_code, ExitCode::Drift);
        assert!(drift_extra
            .report
            .diagnostics
            .iter()
            .any(|d| d.code == "MISSING_SCAFFOLD_FILE"));
        assert!(drift_extra
            .report
            .diagnostics
            .iter()
            .any(|d| d.code == "EXTRA_MANAGED_FILE"));
    }

    #[test]
    fn system_runner_timeout_reaps_cleanly_and_extracts_multiple_artifact_errors() {
        let tmp = TestTempDir::new("p1-6a-sysrunner");
        let sys = SystemVerifyRunner;
        assert!(sys
            .probe_version("definitely-missing-tool-xyz", &["--version"], None)
            .is_none());

        #[cfg(unix)]
        {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 2"]);
            let res = run_command_captured(cmd, Some(Duration::from_millis(50)), 1024);
            assert!(res.timed_out);
            assert!(res.status_code.is_none());

            // A wrapper can exit before a background process has closed its output pipes.
            let mut wrapper = Command::new("sh");
            wrapper.args(["-c", "sleep 0.2 & exit 0"]);
            let res = run_command_captured(wrapper, Some(Duration::from_millis(20)), 1024);
            assert!(res.timed_out, "{res:?}");

            let warmup_err = sys
                .warm_oracle_bin(tmp.path(), Path::new("/nonexistent/oracle-bin"), 50)
                .unwrap_err();
            assert!(warmup_err.contains("failed to execute oracle binary"));
        }

        // extract_test_executable rejects >1 matching distinct executables
        let mpath = tmp.path().join("Cargo.toml");
        let art1 = serde_json::json!({
            "reason": "compiler-artifact",
            "manifest_path": mpath,
            "target": { "kind": ["test"], "name": "t" },
            "executable": tmp.path().join("bin1")
        });
        let art2 = serde_json::json!({
            "reason": "compiler-artifact",
            "manifest_path": mpath,
            "target": { "kind": ["test"], "name": "t" },
            "executable": tmp.path().join("bin2")
        });
        let err = extract_test_executable(&format!("{art1}\n{art2}\n"), &mpath, "t").unwrap_err();
        assert!(err.contains("multiple (2)"));
    }

    #[test]
    fn verifies_cargo_executable_metadata_and_preserves_diagnostics() {
        let root = TestTempDir::new("cargo-output");
        let manifest = root.path().join("Cargo.toml");
        let executable = root.path().join("conformance");
        let mut lines = [
            serde_json::json!({"reason": "compiler-artifact"}),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "conformance", "kind": ["bin"]},
                "executable": root.path().join("wrong-kind")
            }),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "conformance", "kind": ["test"]},
                "manifest_path": root.path().join("other/Cargo.toml"),
                "executable": root.path().join("wrong-package")
            }),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "conformance", "kind": ["test"]},
                "manifest_path": manifest
            }),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "conformance", "kind": ["test"]},
                "executable": executable
            }),
        ]
        .map(|line| line.to_string())
        .join("\n");
        lines.push_str("\ncompilation finished");
        assert_eq!(
            extract_test_executable(&lines, &manifest, "conformance").unwrap(),
            executable
        );

        let silent = ok_capture(" \n", "");
        assert_eq!(
            extract_test_failure_detail(&silent),
            "no diagnostic output from test binary"
        );
        let prefix = "a".repeat(1023);
        assert_eq!(
            compact_stderr(&format!("  {prefix}é  ")),
            format!("{prefix}...")
        );
        assert_eq!(drain_capped(std::io::Cursor::new(b"123456"), 3), "123");
        assert_eq!(drain_capped(std::io::Cursor::new(b"123456"), 0), "");

        let lock = root.path().join("Cargo.lock");
        fs::write(
            &lock,
            r#"
[[package]]
name = "proptest"
source = "registry+https://example.invalid"
version = "1.2.3"
[[package]]
name = "unrelated"
version = "9.9.9"
"#,
        )
        .unwrap();
        assert_eq!(
            extract_cargo_lock_package_version(&lock, "proptest").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(extract_cargo_lock_package_version(&lock, "missing"), None);
    }

    #[test]
    fn fails_closed_when_audit_build_or_test_process_cannot_complete() {
        let (_temp, config_path, _) = setup_synced_counter_project("verify-process-errors");
        let opts = VerifyOptions {
            config_path,
            format: VerifyFormat::Json,
            seed_override: None,
        };
        for status_code in [None, Some(0)] {
            let mut runner = MockRunner::healthy(true);
            runner.lake_build.status_code = status_code;
            runner.lake_build.timed_out = status_code.is_some();
            let out = run_verify_with_runner(&opts, &runner);
            assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
            assert_eq!(out.report.failed_stage.as_deref(), Some("audit"));

            let mut runner = MockRunner::healthy(false);
            runner.cargo_build.status_code = status_code;
            runner.cargo_build.timed_out = status_code.is_some();
            let out = run_verify_with_runner(&opts, &runner);
            assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
            assert_eq!(out.report.failed_stage.as_deref(), Some("rust_build"));

            let runner = MockRunner::healthy(true);
            *runner.run_action.borrow_mut() = Some(Box::new(move |_, _| CommandCaptureResult {
                status_code,
                timed_out: status_code.is_some(),
                spawn_error: None,
                stdout: String::new(),
                stderr: String::new(),
            }));
            let out = run_verify_with_runner(&opts, &runner);
            assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
            assert_eq!(
                out.report.diagnostics[0].code,
                "CONFORMANCE_ABNORMAL_TERMINATION"
            );
        }

        let mut runner = MockRunner::healthy(false);
        runner.cargo_build.spawn_error = Some("cargo missing".to_owned());
        let out = run_verify_with_runner(&opts, &runner);
        assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
        assert_eq!(out.report.failed_stage.as_deref(), Some("rust_build"));
    }

    #[test]
    fn verify_covers_exhaustive_and_auto_modes_and_contradictions() {
        use lean_bridge_runtime::coverage::{
            CoverageDimension, CoverageReport, DomainScope, ExecutionMode,
            VerificationMode as RuntimeVerificationMode,
        };
        use lean_bridge_runtime::record::{CompletionRecord, ResultCounts, RECORD_SCHEMA_VERSION};

        let (tmp, cfg_path, ir_digest) = setup_synced_counter_project("p2-7-verify-exh");
        let runner = MockRunner::healthy(true);

        // Configure `mode = "exhaustive"` and regenerate tests
        let orig_toml = fs::read_to_string(&cfg_path).unwrap();
        let exh_toml = orig_toml.replacen(
            "[verification]\n",
            "[verification]\nmode = \"exhaustive\"\nexhaustive_threshold = 100\n",
            1,
        );
        fs::write(&cfg_path, &exh_toml).unwrap();
        run_gen_tests(&GenTestsOptions {
            config_path: cfg_path.clone(),
            check: false,
        })
        .unwrap();

        let make_cov = |configured: RuntimeVerificationMode,
                        executed: ExecutionMode,
                        fallback: Option<&str>| {
            CoverageReport {
                total_valid_cases_executed: 8,
                unique_states: 4,
                unique_inputs: 8,
                states: CoverageDimension::new(4, Some(4)),
                events: CoverageDimension::new(2, Some(2)),
                transitions: CoverageDimension::new(8, Some(8)),
                errors: CoverageDimension::new(2, Some(2)),
                boundaries: CoverageDimension::new(4, Some(4)),
                error_counts: BTreeMap::from([("Full".to_owned(), 1), ("Empty".to_owned(), 1)]),
                domain_scope: DomainScope {
                    requested_mode: configured,
                    effective_mode: executed,
                    exhaustive_threshold: 100,
                    fallback_reason: fallback.map(ToOwned::to_owned),
                    configured_state_space: Some("4".to_owned()),
                    configured_event_space: Some("2".to_owned()),
                    configured_input_space: Some("8".to_owned()),
                    valid_state_space_in_domain: Some("4".to_owned()),
                    valid_input_space_in_domain: Some("8".to_owned()),
                    configured_ranges: BTreeMap::from([(
                        "State.count".to_owned(),
                        ["0".to_owned(), "3".to_owned()],
                    )]),
                    unbounded_fields: Vec::new(),
                    exhaustive_within_configured_domain: executed == ExecutionMode::Exhaustive,
                    scope_disclaimer: "test disclaimer".to_owned(),
                },
            }
        };

        // 1. Healthy exhaustive run -> Exit 0
        let cov_ok = make_cov(
            RuntimeVerificationMode::Exhaustive,
            ExecutionMode::Exhaustive,
            None,
        );
        let exhaustive_run = |change: fn(&mut CompletionRecord), format| {
            let d_ok = ir_digest.clone();
            let cov_ok = cov_ok.clone();
            *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                let rid = &envs["LEAN_BRIDGE_RUN_ID"];
                let mut rec = CompletionRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: "Counter".to_owned(),
                    run_id: rid.clone(),
                    ir_digest: d_ok.clone(),
                    exit_code: 0,
                    passed: true,
                    fixture_cases_executed: 1,
                    random_valid_cases_executed: 0,
                    random_rejected_cases: 0,
                    exhaustive_valid_cases_executed: 8,
                    exhaustive_rejected_cases: 0,
                    event_counts: BTreeMap::from([("Inc".to_owned(), 4), ("Dec".to_owned(), 4)]),
                    result_counts: ResultCounts {
                        ok: 6,
                        err: 2,
                        panic: 0,
                    },
                    duration_ms: 12,
                    seed: 42,
                    rng_algorithm: "ChaCha".to_owned(),
                    failure_code: None,
                    case_file: None,
                    coverage: Some(cov_ok.clone()),
                };
                change(&mut rec);
                write_json_atomic(&completion_json_path(art_dir, rid).unwrap(), &rec).unwrap();
                ok_capture("test lean_bridge_conformance ... ok\n", "")
            }));
            run_verify_with_runner(
                &VerifyOptions {
                    config_path: cfg_path.clone(),
                    format,
                    seed_override: None,
                },
                &runner,
            )
        };
        let out_ok = exhaustive_run(|_| {}, VerifyFormat::Human);
        assert_eq!(out_ok.exit_code, ExitCode::Success, "{}", out_ok.stdout);
        assert!(out_ok.stdout.contains(
            "Coverage: mode=exhaustive (requested=exhaustive), exhaustive_within_domain=true"
        ));
        assert!(out_ok.stdout.contains("transitions=8/8 (100.00%)"));
        assert!(out_ok.stdout.contains("Scope: test disclaimer"));

        type Change = fn(&mut CompletionRecord);
        let cases: &[(&str, ExitCode, &str, Change)] = &[
            (
                "unexpected failure code",
                ExitCode::RuntimeOrIpcError,
                "COMPLETION_CONTRADICTION",
                |r| r.failure_code = Some(HarnessFailureCode::RustPanic),
            ),
            (
                "unexpected counterexample",
                ExitCode::RuntimeOrIpcError,
                "COMPLETION_CONTRADICTION",
                |r| r.case_file = Some("case.json".to_owned()),
            ),
            (
                "wrong execution mode",
                ExitCode::RuntimeOrIpcError,
                "COMPLETION_CONTRADICTION",
                |r| {
                    r.coverage.as_mut().unwrap().domain_scope.effective_mode = ExecutionMode::Random
                },
            ),
            (
                "exhaustive coverage claims an incomplete domain",
                ExitCode::RuntimeOrIpcError,
                "COMPLETION_CONTRADICTION",
                |r| {
                    r.coverage
                        .as_mut()
                        .unwrap()
                        .domain_scope
                        .exhaustive_within_configured_domain = false
                },
            ),
            (
                "too many inputs scanned",
                ExitCode::RuntimeOrIpcError,
                "COMPLETION_CONTRADICTION",
                |r| r.exhaustive_valid_cases_executed = 9,
            ),
            (
                "no fixtures",
                ExitCode::InsufficientCases,
                "INSUFFICIENT_CASES",
                |r| r.fixture_cases_executed = 0,
            ),
            (
                "all inputs rejected",
                ExitCode::InsufficientCases,
                "INSUFFICIENT_CASES",
                |r| {
                    r.exhaustive_valid_cases_executed = 0;
                    r.exhaustive_rejected_cases = 8;
                },
            ),
            (
                "domain only partly scanned",
                ExitCode::InsufficientCases,
                "INSUFFICIENT_CASES",
                |r| r.exhaustive_valid_cases_executed = 7,
            ),
        ];
        for &(scenario, code, diagnostic, change) in cases {
            let out = exhaustive_run(change, VerifyFormat::Json);
            assert_eq!(out.exit_code, code, "{scenario}");
            assert_eq!(out.report.diagnostics[0].code, diagnostic, "{scenario}");
        }

        // 2. Contradiction in exhaustive mode: random_valid > 0 -> Exit 6
        let d_bad = ir_digest.clone();
        let cov_bad = make_cov(
            RuntimeVerificationMode::Exhaustive,
            ExecutionMode::Exhaustive,
            None,
        );
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let rid = &envs["LEAN_BRIDGE_RUN_ID"];
            let rec = CompletionRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: "Counter".to_owned(),
                run_id: rid.clone(),
                ir_digest: d_bad.clone(),
                exit_code: 0,
                passed: true,
                fixture_cases_executed: 1,
                random_valid_cases_executed: 3,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 8,
                exhaustive_rejected_cases: 0,
                event_counts: BTreeMap::new(),
                result_counts: ResultCounts::default(),
                duration_ms: 5,
                seed: 42,
                rng_algorithm: "ChaCha".to_owned(),
                failure_code: None,
                case_file: None,
                coverage: Some(cov_bad.clone()),
            };
            write_json_atomic(&completion_json_path(art_dir, rid).unwrap(), &rec).unwrap();
            ok_capture("", "")
        }));
        let out_contra = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out_contra.exit_code, ExitCode::RuntimeOrIpcError);

        // 3. Exhaustive incomplete (Exit 7 when all inputs invalid) -> preserves Exit 7
        let d_inc = ir_digest.clone();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let rid = &envs["LEAN_BRIDGE_RUN_ID"];
            let rec = CompletionRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: "Counter".to_owned(),
                run_id: rid.clone(),
                ir_digest: d_inc.clone(),
                exit_code: 7,
                passed: false,
                fixture_cases_executed: 1,
                random_valid_cases_executed: 0,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 0,
                exhaustive_rejected_cases: 8,
                event_counts: BTreeMap::new(),
                result_counts: ResultCounts::default(),
                duration_ms: 5,
                seed: 42,
                rng_algorithm: "ChaCha".to_owned(),
                failure_code: None,
                case_file: None,
                coverage: None,
            };
            write_json_atomic(&completion_json_path(art_dir, rid).unwrap(), &rec).unwrap();
            CommandCaptureResult {
                status_code: Some(101),
                timed_out: false,
                spawn_error: None,
                stdout: "[lean-bridge exit=7] exhaustive incomplete".to_owned(),
                stderr: String::new(),
            }
        }));
        let out_inc = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path.clone(),
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out_inc.exit_code, ExitCode::InsufficientCases);

        // 4. Auto mode exceeding threshold -> falls back to random and succeeds Exit 0
        let auto_toml = orig_toml.replacen(
            "[verification]\n",
            "[verification]\nmode = \"auto\"\nexhaustive_threshold = 5\n",
            1,
        );
        fs::write(&cfg_path, &auto_toml).unwrap();
        run_gen_tests(&GenTestsOptions {
            config_path: cfg_path.clone(),
            check: false,
        })
        .unwrap();
        let d_auto = ir_digest;
        let cov_auto = make_cov(
            RuntimeVerificationMode::Auto,
            ExecutionMode::Random,
            Some("configured input space (8) exceeds exhaustive_threshold (5)"),
        );
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let rid = &envs["LEAN_BRIDGE_RUN_ID"];
            let rec = CompletionRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: "Counter".to_owned(),
                run_id: rid.clone(),
                ir_digest: d_auto.clone(),
                exit_code: 0,
                passed: true,
                fixture_cases_executed: 1,
                random_valid_cases_executed: 10,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 0,
                exhaustive_rejected_cases: 0,
                event_counts: BTreeMap::from([("Inc".to_owned(), 5), ("Dec".to_owned(), 5)]),
                result_counts: ResultCounts {
                    ok: 8,
                    err: 2,
                    panic: 0,
                },
                duration_ms: 9,
                seed: 42,
                rng_algorithm: "ChaCha".to_owned(),
                failure_code: None,
                case_file: None,
                coverage: Some(cov_auto.clone()),
            };
            write_json_atomic(&completion_json_path(art_dir, rid).unwrap(), &rec).unwrap();
            ok_capture("", "")
        }));
        let out_auto = run_verify_with_runner(
            &VerifyOptions {
                config_path: cfg_path,
                format: VerifyFormat::Json,
                seed_override: None,
            },
            &runner,
        );
        assert_eq!(out_auto.exit_code, ExitCode::Success);
        assert!(out_auto
            .report
            .conformance
            .unwrap()
            .coverage
            .unwrap()
            .domain_scope
            .fallback_reason
            .is_some());
        drop(tmp);
    }
}
