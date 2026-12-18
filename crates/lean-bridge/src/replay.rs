//! `lean-bridge replay` 6-stage pipeline and single-JSON / human reporting (`docs/SPEC.md` §7.2 / §8).

use crate::config::{ConfigError, LoadedConfig};
use crate::verify::{
    abs_path, abs_path_string, build_base_test_envs, build_replay_strings,
    extract_test_failure_detail, generate_run_id, init_execution_record, render_diagnostics,
    stage_audit, stage_drift, stage_rust_build, stage_target_config, AuditSummary,
    CommandCaptureResult, ConformanceSummary, CounterexampleDetail, ExecutionRecord,
    FailureSummary, StageAuditOk, StageConfigOk, StageStatus, SystemVerifyRunner, VerifyDiagnostic,
    VerifyFormat, VerifyRunner, VERIFY_SCHEMA_VERSION,
};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::{
    case_json_path, completion_json_path, load_counterexample_record, validate_safe_artifact_id,
    verify_completion_record, verify_counterexample_record, write_json_atomic, CaseStage,
    CompletionRecord, CounterexampleRecord, HarnessFailureCode, RecordError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

/// Current schema version for `replay --format json` and `replay.json`.
pub const REPLAY_SCHEMA_VERSION: u32 = VERIFY_SCHEMA_VERSION;

const DEFAULT_RNG_ALGORITHM: &str = "ChaCha";

/// Options for `lean-bridge replay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOptions {
    pub case_file: PathBuf,
    pub config_path: PathBuf,
    pub format: VerifyFormat,
}

/// Complete replay outcome with CLI exit code, report, and streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOutcome {
    pub exit_code: ExitCode,
    pub report: ReplayReport,
    pub stdout: String,
    pub stderr: String,
}

/// Stage breakdown for all 6 replay pipeline stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayStagesReport {
    pub config: StageStatus,
    pub drift: StageStatus,
    pub audit: StageStatus,
    pub case_load: StageStatus,
    pub rust_build: StageStatus,
    pub replay: StageStatus,
}

impl ReplayStagesReport {
    fn all_skipped() -> Self {
        Self {
            config: StageStatus::Skipped,
            drift: StageStatus::Skipped,
            audit: StageStatus::Skipped,
            case_load: StageStatus::Skipped,
            rust_build: StageStatus::Skipped,
            replay: StageStatus::Skipped,
        }
    }
}

/// Complete `replay --format json` (`schema_version = 1`) report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayReport {
    pub schema_version: u32,
    pub target: Option<String>,
    pub run_id: String,
    pub source_run_id: Option<String>,
    pub source_case_file: String,
    pub source_failure_code: Option<HarnessFailureCode>,
    pub same_failure_classification: Option<bool>,
    pub ir_digest: Option<String>,
    pub exit_code: i32,
    pub passed: bool,
    pub resolved: bool,
    pub failed_stage: Option<String>,
    pub stages: ReplayStagesReport,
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

/// Runs `lean-bridge replay` using the real system toolchain runner.
pub fn run_replay(opts: &ReplayOptions) -> ReplayOutcome {
    let runner = SystemVerifyRunner;
    run_replay_with_runner(opts, &runner)
}

/// Runs all 6 replay stages sequentially using an injectable command runner.
pub fn run_replay_with_runner<R: VerifyRunner>(opts: &ReplayOptions, runner: &R) -> ReplayOutcome {
    run_replay_target(
        opts,
        runner,
        LoadedConfig::load_from_file(&opts.config_path),
        None,
    )
}

pub(crate) fn run_replay_target<R: VerifyRunner>(
    opts: &ReplayOptions,
    runner: &R,
    loaded: Result<LoadedConfig, ConfigError>,
    known_tests: Option<&BTreeSet<String>>,
) -> ReplayOutcome {
    let started = Instant::now();
    let run_id = generate_run_id();
    let source_case_display = if opts.case_file.as_os_str().is_empty() {
        String::new()
    } else {
        abs_path_string(&opts.case_file)
    };

    let mut report = ReplayReport {
        schema_version: REPLAY_SCHEMA_VERSION,
        target: None,
        run_id: run_id.clone(),
        source_run_id: None,
        source_case_file: source_case_display,
        source_failure_code: None,
        same_failure_classification: None,
        ir_digest: None,
        exit_code: ExitCode::RuntimeOrIpcError.as_i32(),
        passed: false,
        resolved: false,
        failed_stage: Some("config".to_owned()),
        stages: ReplayStagesReport::all_skipped(),
        duration_ms: 0,
        seed: None,
        rng_algorithm: DEFAULT_RNG_ALGORITHM.to_owned(),
        audit: None,
        conformance: None,
        failure: None,
        counterexample: None,
        diagnostics: Vec::new(),
        execution_record: init_execution_record(runner),
    };

    // Stage 1: Config & Lock
    report.stages.config = StageStatus::Failed;
    let cfg = match stage_target_config(
        loaded,
        known_tests,
        &mut report.target,
        &mut report.ir_digest,
        &mut report.execution_record.hashes,
        &mut report.diagnostics,
    ) {
        Ok(ok) => ok,
        Err((code, art_dir)) => {
            return finalize_replay(opts, started, report, art_dir.as_deref(), code);
        }
    };

    let ir_digest = cfg.extracted.ir_digest.clone();
    report.seed = Some(cfg.loaded.config.verification.seed.to_string());
    report.stages.config = StageStatus::Passed;
    let artifact_dir = Some(cfg.artifact_dir.as_path());

    // Stage 2: Extract + IR + Drift check
    report.stages.drift = StageStatus::Failed;
    report.failed_stage = Some("drift".to_owned());
    if let Err(code) = stage_drift(
        &cfg,
        &mut report.execution_record.hashes,
        &mut report.diagnostics,
    ) {
        return finalize_replay(opts, started, report, artifact_dir, code);
    }
    report.stages.drift = StageStatus::Passed;

    // Stage 3: Lean build + Proof/Axiom audit
    report.stages.audit = StageStatus::Failed;
    report.failed_stage = Some("audit".to_owned());
    let audit_ok: StageAuditOk = match stage_audit(
        runner,
        &cfg,
        &run_id,
        &mut report.execution_record.hashes,
        &mut report.execution_record.tool_versions,
        &mut report.audit,
        &mut report.diagnostics,
    ) {
        Ok(ok) => ok,
        Err(code) => {
            return finalize_replay(opts, started, report, artifact_dir, code);
        }
    };
    report.stages.audit = StageStatus::Passed;

    // Stage 4: Counterexample Load & Validation
    report.stages.case_load = StageStatus::Failed;
    report.failed_stage = Some("case_load".to_owned());
    let (saved, abs_case_str) = match stage_case_load(
        &opts.case_file,
        &cfg,
        &run_id,
        &ir_digest,
        &mut report.diagnostics,
    ) {
        Ok(ok) => ok,
        Err(code) => {
            return finalize_replay(opts, started, report, artifact_dir, code);
        }
    };
    report.stages.case_load = StageStatus::Passed;
    report.source_run_id = Some(saved.run_id.clone());
    report.source_case_file = abs_case_str.clone();
    report.source_failure_code = Some(saved.failure_code);
    report.seed = Some(saved.seed.to_string());
    report.rng_algorithm = saved.rng_algorithm.clone();

    // Stage 5: Rust test build
    report.stages.rust_build = StageStatus::Failed;
    report.failed_stage = Some("rust_build".to_owned());
    let test_exe = match stage_rust_build(runner, &cfg, &mut report.diagnostics) {
        Ok(exe) => exe,
        Err(code) => {
            return finalize_replay(opts, started, report, artifact_dir, code);
        }
    };
    report.stages.rust_build = StageStatus::Passed;

    // Stage 6: Single-case Replay
    let mut envs = build_base_test_envs(&cfg, &audit_ok, &run_id, saved.seed);
    envs.insert("LEAN_BRIDGE_REPLAY_FILE".to_owned(), abs_case_str);

    let timeout_ms = cfg.loaded.config.verification.test_timeout_ms;
    let run = runner.run_test_binary(&test_exe, &cfg.loaded.base_dir, &envs, timeout_ms);
    let verdict = reconcile_stage6(
        opts,
        &cfg,
        &run_id,
        &ir_digest,
        &saved,
        &run,
        &mut report.diagnostics,
    );

    report.stages.replay = verdict.stage_status;
    report.passed = verdict.passed;
    report.resolved = verdict.resolved;
    report.same_failure_classification = verdict.same_failure_classification;
    report.failed_stage = verdict.failed_stage;
    report.conformance = verdict.conformance;
    report.failure = verdict.failure;
    report.counterexample = verdict.counterexample;
    finalize_replay(opts, started, report, artifact_dir, verdict.exit_code)
}

fn stage_case_load(
    case_file: &Path,
    cfg: &StageConfigOk,
    run_id: &str,
    ir_digest: &str,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<(CounterexampleRecord, String), ExitCode> {
    if case_file.as_os_str().is_empty() {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "REPLAY_CASE_PATH_EMPTY".to_owned(),
            reason: "counterexample case file path must not be empty".to_owned(),
            hint: Some(
                "pass a valid path to `case.json` produced by `lean-bridge verify` or `replay`"
                    .to_owned(),
            ),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    let abs_case = abs_path(case_file);
    let Some(abs_case_str) = abs_case.to_str().map(str::to_owned) else {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: Some(abs_case.display().to_string()),
            line: None,
            column: None,
            code: "REPLAY_CASE_PATH_NON_UTF8".to_owned(),
            reason: "counterexample case file path must be valid UTF-8".to_owned(),
            hint: Some("move the `case.json` file to a valid UTF-8 path".to_owned()),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    };

    let current_case_path = match case_json_path(&cfg.artifact_dir, run_id) {
        Ok(p) => p,
        Err(err) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "case_load".to_owned(),
                path: Some(abs_case_str),
                line: None,
                column: None,
                code: "REPLAY_INVALID_RUN_ID".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            return Err(ExitCode::ConfigOrSyntaxError);
        }
    };
    if normalize_for_conflict(&abs_case) == normalize_for_conflict(&current_case_path) {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: Some(abs_case_str),
            line: None,
            column: None,
            code: "REPLAY_CASE_PATH_CONFLICT".to_owned(),
            reason: "input counterexample path collides with the current replay run's output `case.json` path".to_owned(),
            hint: Some("pass a saved `case.json` from a completed run".to_owned()),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    let saved = match load_counterexample_record(&abs_case) {
        Ok(rec) => rec,
        Err(err) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "case_load".to_owned(),
                path: Some(abs_case_str),
                line: None,
                column: None,
                code: "REPLAY_CASE_LOAD_FAILED".to_owned(),
                reason: err.to_string(),
                hint: Some("ensure the path points to a valid v1 `case.json` artifact".to_owned()),
            });
            return Err(ExitCode::ConfigOrSyntaxError);
        }
    };

    if saved.target_id != cfg.loaded.config.target.id {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: Some(abs_case_str),
            line: None,
            column: None,
            code: "REPLAY_TARGET_MISMATCH".to_owned(),
            reason: format!(
                "case target_id `{}` does not match configured target `{}`",
                saved.target_id, cfg.loaded.config.target.id
            ),
            hint: Some(
                "use the `lean-bridge.toml` configuration matching this counterexample's target"
                    .to_owned(),
            ),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    if saved.ir_digest != ir_digest {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: Some(abs_case_str),
            line: None,
            column: None,
            code: "REPLAY_IR_DIGEST_MISMATCH".to_owned(),
            reason: format!(
                "case ir_digest `{}` does not match current IR digest `{ir_digest}`",
                saved.ir_digest
            ),
            hint: Some(
                "saved counterexample belongs to an older contract IR; run `lean-bridge verify` to generate a current counterexample"
                    .to_owned(),
            ),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    if let Err(err) = validate_safe_artifact_id("run_id", &saved.run_id) {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: Some(abs_case_str),
            line: None,
            column: None,
            code: "REPLAY_CASE_INVALID".to_owned(),
            reason: err.to_string(),
            hint: Some("saved `case.json` contains an unsafe `run_id`".to_owned()),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    if (saved.stage == CaseStage::Fixtures
        || saved.failure_code == HarnessFailureCode::FixtureModelMismatch)
        && saved.fixture_expected.is_none()
    {
        diagnostics.push(VerifyDiagnostic {
            stage: "case_load".to_owned(),
            path: Some(abs_case_str),
            line: None,
            column: None,
            code: "REPLAY_MISSING_FIXTURE_EXPECTED".to_owned(),
            reason: "fixture counterexample is missing required `fixture_expected` payload"
                .to_owned(),
            hint: Some("regenerate the counterexample using `lean-bridge verify`".to_owned()),
        });
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    Ok((saved, abs_case_str))
}

struct Stage6Verdict {
    exit_code: ExitCode,
    passed: bool,
    resolved: bool,
    same_failure_classification: Option<bool>,
    stage_status: StageStatus,
    failed_stage: Option<String>,
    conformance: Option<ConformanceSummary>,
    failure: Option<FailureSummary>,
    counterexample: Option<CounterexampleDetail>,
}

impl Stage6Verdict {
    fn failed_internal(conformance: Option<ConformanceSummary>) -> Self {
        Self {
            exit_code: ExitCode::RuntimeOrIpcError,
            passed: false,
            resolved: false,
            same_failure_classification: None,
            stage_status: StageStatus::Failed,
            failed_stage: Some("replay".to_owned()),
            conformance,
            failure: None,
            counterexample: None,
        }
    }
}

fn reconcile_stage6(
    opts: &ReplayOptions,
    cfg: &StageConfigOk,
    run_id: &str,
    ir_digest: &str,
    saved: &CounterexampleRecord,
    run: &CommandCaptureResult,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Stage6Verdict {
    if let Some(err) = &run.spawn_error {
        diagnostics.push(VerifyDiagnostic {
            stage: "replay".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "TEST_SPAWN_FAILED".to_owned(),
            reason: err.clone(),
            hint: Some("verify test binary permissions and environment".to_owned()),
        });
        return Stage6Verdict::failed_internal(None);
    }

    if run.timed_out {
        diagnostics.push(VerifyDiagnostic {
            stage: "replay".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "TEST_TIMEOUT".to_owned(),
            reason: "replay test binary execution timed out".to_owned(),
            hint: Some(
                "increase `[verification].test_timeout_ms` or check for infinite loops".to_owned(),
            ),
        });
        return Stage6Verdict::failed_internal(None);
    }

    let Some(status_code) = run.status_code else {
        diagnostics.push(VerifyDiagnostic {
            stage: "replay".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "TEST_TERMINATED_BY_SIGNAL".to_owned(),
            reason: extract_test_failure_detail(run),
            hint: Some(
                "inspect target crate or oracle binary for segfault/abort signals".to_owned(),
            ),
        });
        return Stage6Verdict::failed_internal(None);
    };

    let completion_path = match completion_json_path(&cfg.artifact_dir, run_id) {
        Ok(p) => p,
        Err(err) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "replay".to_owned(),
                path: None,
                line: None,
                column: None,
                code: "REPLAY_INVALID_ARTIFACT_PATH".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            return Stage6Verdict::failed_internal(None);
        }
    };

    let target_id = &cfg.loaded.config.target.id;
    let completion = match verify_completion_record(&completion_path, target_id, run_id, ir_digest)
    {
        Ok(c) => c,
        Err(err) => {
            let code = match err {
                RecordError::MissingCompletionRecord(_) => "MISSING_COMPLETION_RECORD",
                RecordError::Json(_) => "INVALID_COMPLETION_RECORD",
                _ => "COMPLETION_INCONSISTENT",
            };
            diagnostics.push(VerifyDiagnostic {
                stage: "replay".to_owned(),
                path: Some(completion_path.display().to_string()),
                line: None,
                column: None,
                code: code.to_owned(),
                reason: err.to_string(),
                hint: Some(extract_test_failure_detail(run)),
            });
            return Stage6Verdict::failed_internal(None);
        }
    };

    if completion.seed != saved.seed {
        diagnostics.push(VerifyDiagnostic {
            stage: "replay".to_owned(),
            path: Some(completion_path.display().to_string()),
            line: None,
            column: None,
            code: "REPLAY_COMPLETION_SEED_MISMATCH".to_owned(),
            reason: format!(
                "completion seed `{}` does not match saved counterexample seed `{}`",
                completion.seed, saved.seed
            ),
            hint: None,
        });
        return Stage6Verdict::failed_internal(None);
    }

    let conf = ConformanceSummary {
        fixture_cases_executed: completion.fixture_cases_executed,
        random_valid_cases_executed: completion.random_valid_cases_executed,
        random_rejected_cases: completion.random_rejected_cases,
        exhaustive_valid_cases_executed: completion.exhaustive_valid_cases_executed,
        exhaustive_rejected_cases: completion.exhaustive_rejected_cases,
        event_counts: completion.event_counts.clone(),
        result_counts: completion.result_counts.clone(),
        duration_ms: completion.duration_ms,
        coverage: completion.coverage.clone(),
    };

    let stage_aligned_count = match saved.stage {
        CaseStage::Fixtures => {
            completion.fixture_cases_executed == 1
                && completion.random_valid_cases_executed == 0
                && completion.exhaustive_valid_cases_executed == 0
        }
        CaseStage::Proptest | CaseStage::Trace => {
            completion.fixture_cases_executed == 0
                && completion.random_valid_cases_executed == 1
                && completion.exhaustive_valid_cases_executed == 0
        }
        CaseStage::Exhaustive => {
            completion.fixture_cases_executed == 0
                && completion.random_valid_cases_executed == 0
                && completion.exhaustive_valid_cases_executed == 1
        }
    };

    let case_path = match case_json_path(&cfg.artifact_dir, run_id) {
        Ok(p) => p,
        Err(err) => {
            diagnostics.push(VerifyDiagnostic {
                stage: "replay".to_owned(),
                path: None,
                line: None,
                column: None,
                code: "REPLAY_INVALID_ARTIFACT_PATH".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            return Stage6Verdict::failed_internal(Some(conf));
        }
    };

    let total_outcomes = completion
        .result_counts
        .ok
        .checked_add(completion.result_counts.err)
        .and_then(|count| count.checked_add(completion.result_counts.panic));
    let valid_outcome_count = if saved.stage == CaseStage::Trace {
        let length = saved.shrunk_input.event["events"]
            .as_array()
            .map_or(0, Vec::len);
        let total_events = completion
            .event_counts
            .values()
            .try_fold(0usize, |sum, n| sum.checked_add(*n));
        total_outcomes.is_some_and(|n| (1..=length).contains(&n)) && total_outcomes == total_events
    } else {
        total_outcomes == Some(1)
    };

    match completion.exit_code {
        0 => {
            let consistent = status_code == 0
                && completion.passed
                && completion.failure_code.is_none()
                && completion.case_file.is_none()
                && !case_path.exists()
                && stage_aligned_count
                && completion.random_rejected_cases == 0
                && completion.exhaustive_rejected_cases == 0
                && completion.result_counts.panic == 0
                && valid_outcome_count;

            if !consistent {
                diagnostics.push(VerifyDiagnostic {
                    stage: "replay".to_owned(),
                    path: Some(completion_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_INCONSISTENT".to_owned(),
                    reason: format!(
                        "completion reported exit 0 but violated single-case replay invariants (status={status_code}, passed={}, fixtures={}, random_valid={}, rejected={}, counts={{ok:{},err:{},panic:{}}})",
                        completion.passed,
                        completion.fixture_cases_executed,
                        completion.random_valid_cases_executed,
                        completion.random_rejected_cases,
                        completion.result_counts.ok,
                        completion.result_counts.err,
                        completion.result_counts.panic,
                    ),
                    hint: None,
                });
                return Stage6Verdict::failed_internal(Some(conf));
            }

            Stage6Verdict {
                exit_code: ExitCode::Success,
                passed: true,
                resolved: true,
                same_failure_classification: None,
                stage_status: StageStatus::Passed,
                failed_stage: None,
                conformance: Some(conf),
                failure: None,
                counterexample: None,
            }
        }
        3 => {
            let consistent_prefix = status_code != 0
                && !completion.passed
                && completion.failure_code.is_some()
                && completion.case_file.is_some()
                && stage_aligned_count
                && completion.random_rejected_cases == 0
                && completion.exhaustive_rejected_cases == 0
                && valid_outcome_count;

            if !consistent_prefix {
                diagnostics.push(VerifyDiagnostic {
                    stage: "replay".to_owned(),
                    path: Some(completion_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_INCONSISTENT".to_owned(),
                    reason: format!(
                        "completion reported exit 3 but violated single-case replay invariants (status={status_code}, passed={}, fixtures={}, random_valid={}, rejected={}, total_outcomes={total_outcomes:?})",
                        completion.passed,
                        completion.fixture_cases_executed,
                        completion.random_valid_cases_executed,
                        completion.random_rejected_cases,
                    ),
                    hint: None,
                });
                return Stage6Verdict::failed_internal(Some(conf));
            }

            let rec = match load_and_verify_replayed_case(
                &case_path,
                &completion,
                target_id,
                run_id,
                ir_digest,
                saved,
            ) {
                Ok(r) => r,
                Err((code, reason)) => {
                    diagnostics.push(VerifyDiagnostic {
                        stage: "replay".to_owned(),
                        path: Some(case_path.display().to_string()),
                        line: None,
                        column: None,
                        code: code.to_owned(),
                        reason,
                        hint: Some(extract_test_failure_detail(run)),
                    });
                    return Stage6Verdict::failed_internal(Some(conf));
                }
            };

            let (replay_file, replay_command) = build_replay_strings(&opts.config_path, &case_path);
            let failure = FailureSummary {
                stage: rec.stage,
                code: rec.failure_code,
                input: rec.shrunk_input.clone(),
                expected: rec.expected.clone(),
                actual: rec.actual.clone(),
                invariant_passed: rec.invariant_passed,
                postcondition_passed: rec.postcondition_passed,
                replay_file,
                replay_command,
            };
            let counterexample = CounterexampleDetail {
                original_input: rec.original_input.clone(),
                shrink_steps: rec.shrink_steps,
                fixture_expected: rec.fixture_expected.clone(),
            };

            Stage6Verdict {
                exit_code: ExitCode::ConformanceFailure,
                passed: false,
                resolved: false,
                same_failure_classification: Some(rec.failure_code == saved.failure_code),
                stage_status: StageStatus::Failed,
                failed_stage: Some("replay".to_owned()),
                conformance: Some(conf),
                failure: Some(failure),
                counterexample: Some(counterexample),
            }
        }
        4 => {
            if status_code == 0 {
                diagnostics.push(VerifyDiagnostic {
                    stage: "replay".to_owned(),
                    path: Some(completion_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_INCONSISTENT".to_owned(),
                    reason: "completion reported exit 4 while test process exited 0".to_owned(),
                    hint: None,
                });
                return Stage6Verdict::failed_internal(Some(conf));
            }
            diagnostics.push(VerifyDiagnostic {
                stage: "replay".to_owned(),
                path: Some(completion_path.display().to_string()),
                line: None,
                column: None,
                code: "REPLAY_HARNESS_INPUT_ERROR".to_owned(),
                reason: extract_test_failure_detail(run),
                hint: Some("check `case.json` schema and replay configuration".to_owned()),
            });
            Stage6Verdict {
                exit_code: ExitCode::ConfigOrSyntaxError,
                passed: false,
                resolved: false,
                same_failure_classification: None,
                stage_status: StageStatus::Failed,
                failed_stage: Some("replay".to_owned()),
                conformance: Some(conf),
                failure: None,
                counterexample: None,
            }
        }
        6 => {
            if status_code == 0 {
                diagnostics.push(VerifyDiagnostic {
                    stage: "replay".to_owned(),
                    path: Some(completion_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "COMPLETION_CONTRADICTION".to_owned(),
                    reason: "completion reported exit 6 while test process exited 0".to_owned(),
                    hint: None,
                });
                return Stage6Verdict::failed_internal(Some(conf));
            }
            diagnostics.push(VerifyDiagnostic {
                stage: "replay".to_owned(),
                path: Some(completion_path.display().to_string()),
                line: None,
                column: None,
                code: "REPLAY_RUNTIME_ERROR".to_owned(),
                reason: extract_test_failure_detail(run),
                hint: Some("inspect Lean oracle binary logs and completion.json".to_owned()),
            });
            Stage6Verdict::failed_internal(Some(conf))
        }
        other => {
            diagnostics.push(VerifyDiagnostic {
                stage: "replay".to_owned(),
                path: Some(completion_path.display().to_string()),
                line: None,
                column: None,
                code: "REPLAY_RUNTIME_ERROR".to_owned(),
                reason: format!(
                    "unexpected completion exit code {other}: {}",
                    extract_test_failure_detail(run)
                ),
                hint: Some("inspect Lean oracle binary logs and completion.json".to_owned()),
            });
            Stage6Verdict::failed_internal(Some(conf))
        }
    }
}

fn normalize_for_conflict(path: &Path) -> PathBuf {
    let abs = abs_path(path);
    let mut lexical = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other.as_os_str()),
        }
    }
    if let Ok(canon) = fs::canonicalize(&lexical) {
        return canon;
    }
    let mut existing = lexical.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    let mut out = fs::canonicalize(&existing).unwrap_or(existing);
    for comp in tail.into_iter().rev() {
        out.push(comp);
    }
    out
}

fn load_and_verify_replayed_case(
    case_path: &Path,
    completion: &CompletionRecord,
    target_id: &str,
    run_id: &str,
    ir_digest: &str,
    saved: &CounterexampleRecord,
) -> Result<CounterexampleRecord, (&'static str, String)> {
    if let Some(reported) = &completion.case_file {
        let norm_reported = normalize_for_conflict(Path::new(reported));
        if norm_reported != normalize_for_conflict(case_path) {
            return Err((
                "COMPLETION_INCONSISTENT",
                format!(
                    "completion case_file `{reported}` does not match expected `{}`",
                    case_path.display()
                ),
            ));
        }
    }

    let rec =
        verify_counterexample_record(case_path, target_id, run_id, ir_digest).map_err(|e| {
            let code = match e {
                RecordError::MissingCounterexampleRecord(_) => "MISSING_CASE_RECORD",
                _ => "REPLAY_RECORD_INVALID",
            };
            (code, e.to_string())
        })?;

    if completion.failure_code != Some(rec.failure_code) {
        return Err((
            "COMPLETION_INCONSISTENT",
            format!(
                "completion failure_code `{:?}` != replayed case failure_code `{}`",
                completion.failure_code, rec.failure_code
            ),
        ));
    }
    if rec.seed != saved.seed {
        return Err((
            "REPLAY_RECORD_INVALID",
            format!(
                "replayed case seed `{}` != saved seed `{}`",
                rec.seed, saved.seed
            ),
        ));
    }
    if rec.stage != saved.stage {
        return Err((
            "REPLAY_RECORD_INVALID",
            format!(
                "replayed case stage `{:?}` != saved stage `{:?}`",
                rec.stage, saved.stage
            ),
        ));
    }
    if rec.stage == CaseStage::Trace {
        use lean_bridge_runtime::record::TraceInput;
        let trace = |input: &serde_json::Value| -> TraceInput<serde_json::Value> {
            serde_json::from_value(input.clone()).expect("trace envelope was validated on load")
        };
        let produced = trace(&rec.shrunk_input.event);
        let requested = trace(&saved.shrunk_input.event);
        if rec.shrunk_input.state != saved.shrunk_input.state
            || produced.events != requested.events
            || produced.on_error != requested.on_error
        {
            return Err((
                "REPLAY_RECORD_INVALID",
                "replayed trace changes the starting state, event sequence, or error policy"
                    .to_owned(),
            ));
        }
        let steps = completion
            .result_counts
            .ok
            .checked_add(completion.result_counts.err)
            .and_then(|count| count.checked_add(completion.result_counts.panic));
        if steps != Some(produced.failed_step + 1) {
            return Err((
                "COMPLETION_INCONSISTENT",
                "replayed trace step count disagrees with its failure index".to_owned(),
            ));
        }
    }
    Ok(rec)
}

fn finalize_replay(
    opts: &ReplayOptions,
    started_at: Instant,
    mut report: ReplayReport,
    artifact_dir: Option<&Path>,
    mut exit_code: ExitCode,
) -> ReplayOutcome {
    report.duration_ms = started_at.elapsed().as_millis() as u64;
    report.exit_code = exit_code.as_i32();

    if let Some(dir) = artifact_dir {
        let replay_path = dir.join(format!("run-{}/replay.json", report.run_id));
        if let Err(err) = write_json_atomic(&replay_path, &report) {
            report.diagnostics.push(VerifyDiagnostic {
                stage: report
                    .failed_stage
                    .clone()
                    .unwrap_or_else(|| "replay".to_owned()),
                path: Some(replay_path.display().to_string()),
                line: None,
                column: None,
                code: "REPLAY_RECORD_WRITE_FAILED".to_owned(),
                reason: err.to_string(),
                hint: None,
            });
            if exit_code == ExitCode::Success {
                exit_code = ExitCode::RuntimeOrIpcError;
                report.exit_code = exit_code.as_i32();
                report.passed = false;
                report.resolved = false;
                report.stages.replay = StageStatus::Failed;
                report.failed_stage = Some("replay".to_owned());
            }
        }
    }

    match opts.format {
        VerifyFormat::Json => {
            let json = serde_json::to_string_pretty(&report).unwrap_or_else(|e| {
                format!(
                    "{{\"schema_version\":1,\"exit_code\":6,\"passed\":false,\"resolved\":false,\"error\":{:?}}}",
                    e.to_string()
                )
            });
            ReplayOutcome {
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
            ReplayOutcome {
                exit_code,
                report,
                stdout,
                stderr,
            }
        }
    }
}

fn render_human_report(report: &ReplayReport) -> String {
    let mut out = String::new();
    let target = report.target.as_deref().unwrap_or("<unknown>");
    let _ = writeln!(
        out,
        "Lean-Rust-Bridge replay (target={target}, run_id={}, exit_code={}, resolved={}, duration={}ms)",
        report.run_id, report.exit_code, report.resolved, report.duration_ms
    );
    let _ = writeln!(
        out,
        "Source case: {} (run_id={}, failure={})",
        report.source_case_file,
        report.source_run_id.as_deref().unwrap_or("<none>"),
        report
            .source_failure_code
            .map(|c| c.as_str())
            .unwrap_or("<none>")
    );
    let _ = writeln!(
        out,
        "Stages: config={:?}, drift={:?}, audit={:?}, case_load={:?}, rust_build={:?}, replay={:?}",
        report.stages.config,
        report.stages.drift,
        report.stages.audit,
        report.stages.case_load,
        report.stages.rust_build,
        report.stages.replay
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
            "Replay conformance: fixtures={}, random_valid={}, random_rejected={}, exhaustive_valid={}, exhaustive_rejected={}, results={{ok:{}, err:{}, panic:{}}}",
            conf.fixture_cases_executed,
            conf.random_valid_cases_executed,
            conf.random_rejected_cases,
            conf.exhaustive_valid_cases_executed,
            conf.exhaustive_rejected_cases,
            conf.result_counts.ok,
            conf.result_counts.err,
            conf.result_counts.panic
        );
    }
    if let Some(failure) = &report.failure {
        let _ = writeln!(
            out,
            "Failure ({:?}): {} | invariant_passed={} | postcondition_passed={} | same_classification={:?} | replay: {}",
            failure.stage,
            failure.code,
            failure.invariant_passed,
            failure.postcondition_passed,
            report.same_failure_classification,
            failure.replay_command
        );
    }
    render_diagnostics(&mut out, &report.diagnostics);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gen_tests::{run_gen_tests, GenTestsOptions};
    use crate::sync::{run_sync, SyncOptions};
    use lean_bridge_runtime::record::{
        PanicDetail, RecordedActual, ResultCounts, RECORD_SCHEMA_VERSION,
    };
    use lean_bridge_runtime::test_support::TestTempDir;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;

    type RunAction = Box<dyn FnMut(&Path, &BTreeMap<String, String>) -> CommandCaptureResult>;

    struct MockRunner {
        lake_ok: bool,
        audit_json: String,
        rust_build_exit: Option<i32>,
        run_action: RefCell<Option<RunAction>>,
    }

    impl MockRunner {
        fn passing(target: &str) -> Self {
            Self {
                lake_ok: true,
                audit_json: sample_audit_json(target, true),
                rust_build_exit: Some(0),
                run_action: RefCell::new(None),
            }
        }
    }

    impl VerifyRunner for MockRunner {
        fn lake_build_audit_oracle(&self, lean_dir: &Path) -> CommandCaptureResult {
            if self.lake_ok {
                let bin_dir = lean_dir.join(".lake/build/bin");
                fs::create_dir_all(&bin_dir).unwrap();
                fs::write(bin_dir.join("audit"), b"").unwrap();
                fs::write(bin_dir.join("oracle"), b"").unwrap();
                ok_capture("", "")
            } else {
                CommandCaptureResult {
                    status_code: Some(1),
                    timed_out: false,
                    spawn_error: None,
                    stdout: String::new(),
                    stderr: "lake build failed".to_owned(),
                }
            }
        }

        fn run_lake_audit_bin(&self, _lean_dir: &Path, _audit_bin: &Path) -> CommandCaptureResult {
            CommandCaptureResult {
                status_code: Some(if self.audit_json.contains("\"passed\":true") {
                    0
                } else {
                    2
                }),
                timed_out: false,
                spawn_error: None,
                stdout: self.audit_json.clone(),
                stderr: String::new(),
            }
        }

        fn warm_oracle_bin(
            &self,
            _lean_dir: &Path,
            _oracle_bin: &Path,
            _timeout_ms: u64,
        ) -> Result<(), String> {
            Ok(())
        }

        fn cargo_build_test(
            &self,
            rust_manifest: &Path,
            test_target: &str,
        ) -> CommandCaptureResult {
            if self.rust_build_exit != Some(0) {
                return CommandCaptureResult {
                    status_code: self.rust_build_exit,
                    timed_out: false,
                    spawn_error: None,
                    stdout: String::new(),
                    stderr: "error[E0308]: mismatched types".to_owned(),
                };
            }
            let exe = rust_manifest
                .parent()
                .expect("manifest parent")
                .join("target/debug/deps/mock_test_bin");
            if let Some(parent) = exe.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&exe, b"").unwrap();
            let canon = fs::canonicalize(rust_manifest)
                .unwrap_or_else(|_| rust_manifest.to_path_buf())
                .display()
                .to_string();
            let line = serde_json::json!({
                "reason": "compiler-artifact",
                "manifest_path": canon,
                "target": { "kind": ["test"], "name": test_target },
                "executable": exe.display().to_string(),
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
        let root = tmp.path().to_path_buf();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"counter-replay-unit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/counter.rs\"\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            "# lock\n[[package]]\nname = \"proptest\"\nversion = \"1.12.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/counter.rs"),
            r#"
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State { pub count: u8 }
/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event { Inc, Dec }
/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error { Full, Empty }
/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc => if s.count < 3 { Ok(State { count: s.count + 1 }) } else { Err(Error::Full) },
        Event::Dec => if s.count > 0 { Ok(State { count: s.count - 1 }) } else { Err(Error::Empty) },
    }
}
"#,
        )
        .unwrap();

        fs::create_dir_all(root.join("spec/Models")).unwrap();
        fs::create_dir_all(root.join("spec/Proofs")).unwrap();
        fs::write(
            root.join("spec/lean-toolchain"),
            "leanprover/lean4:v4.34.1\n",
        )
        .unwrap();
        fs::write(
            root.join("spec/Models/Counter.lean"),
            "namespace Models\nend Models\n",
        )
        .unwrap();
        fs::write(
            root.join("spec/Proofs/Counter.lean"),
            "namespace Proofs\nend Proofs\n",
        )
        .unwrap();
        fs::write(
            root.join("spec/lake-manifest.json"),
            "{\"version\":\"1.1.0\",\"packages\":[]}\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("cases")).unwrap();
        fs::write(
            root.join("cases/counter.jsonl"),
            "{\"name\":\"inc\",\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}\n",
        )
        .unwrap();

        let toml_path = root.join("lean-bridge.toml");
        fs::write(
            &toml_path,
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

        let sync_res = run_sync(&SyncOptions {
            check: false,
            config_path: toml_path.clone(),
        })
        .unwrap();
        run_gen_tests(&GenTestsOptions {
            check: false,
            config_path: toml_path,
        })
        .unwrap();

        (tmp, root, format!("Counter|{}", sync_res.ir_digest))
    }

    fn parse_meta(meta: &str) -> (&str, &str) {
        meta.split_once('|').unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn write_sample_case(
        path: &Path,
        target_id: &str,
        run_id: &str,
        ir_digest: &str,
        stage: CaseStage,
        failure_code: HarnessFailureCode,
        fixture_expected: Option<serde_json::Value>,
        seed: u64,
    ) {
        let mut deps = BTreeMap::new();
        deps.insert("lean".to_owned(), "4.34.1".to_owned());
        deps.insert("proptest".to_owned(), "1.12.0".to_owned());
        let rec = CounterexampleRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: target_id.to_owned(),
            run_id: run_id.to_owned(),
            ir_digest: ir_digest.to_owned(),
            stage,
            failure_code,
            original_input: lean_bridge_runtime::record::CaseInput {
                state: serde_json::json!({ "count": "3" }),
                event: serde_json::json!("Inc"),
            },
            shrunk_input: lean_bridge_runtime::record::CaseInput {
                state: serde_json::json!({ "count": "3" }),
                event: serde_json::json!("Inc"),
            },
            shrink_steps: 2,
            expected: Some(serde_json::json!({ "err": "Full" })),
            fixture_expected,
            actual: RecordedActual::Ok(serde_json::json!({ "count": "0" })),
            invariant_passed: true,
            postcondition_passed: false,
            seed,
            rng_algorithm: "CustomTestRng".to_owned(),
            dependency_versions: deps,
        };
        write_json_atomic(path, &rec).unwrap();
    }

    #[test]
    fn trace_replay_rejects_changed_case_or_inconsistent_step_count() {
        let temp = TestTempDir::new("trace-replay-record");
        let case_path = temp.path().join("case.json");
        write_sample_case(
            &case_path,
            "Counter",
            "current",
            "digest",
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            42,
        );
        let mut saved = load_counterexample_record(&case_path).unwrap();
        saved.stage = CaseStage::Trace;
        saved.shrunk_input.event = serde_json::json!({
            "events": [{"tag": "Dec"}, {"tag": "Inc"}],
            "on_error": "keep_state",
            "failed_step": 1,
            "step_state": {"count": "2"}
        });
        saved.original_input = saved.shrunk_input.clone();

        let mut completion = CompletionRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            run_id: "current".to_owned(),
            ir_digest: "digest".to_owned(),
            exit_code: 3,
            passed: false,
            fixture_cases_executed: 0,
            random_valid_cases_executed: 1,
            random_rejected_cases: 0,
            exhaustive_valid_cases_executed: 0,
            exhaustive_rejected_cases: 0,
            event_counts: BTreeMap::from([("Dec".to_owned(), 1), ("Inc".to_owned(), 1)]),
            result_counts: ResultCounts {
                ok: 1,
                err: 1,
                panic: 0,
            },
            duration_ms: 1,
            seed: saved.seed,
            rng_algorithm: saved.rng_algorithm.clone(),
            failure_code: Some(saved.failure_code),
            case_file: Some(case_path.display().to_string()),
            coverage: None,
        };
        let verify = |completion: &CompletionRecord| {
            load_and_verify_replayed_case(
                &case_path, completion, "Counter", "current", "digest", &saved,
            )
        };
        write_json_atomic(&case_path, &saved).unwrap();
        assert!(verify(&completion).is_ok());

        for (reported_path, failure_code, diagnostic) in [
            (None, completion.failure_code, None),
            (
                Some(temp.path().join("wrong.json").display().to_string()),
                completion.failure_code,
                Some("COMPLETION_INCONSISTENT"),
            ),
            (
                completion.case_file.clone(),
                Some(HarnessFailureCode::RustPanic),
                Some("COMPLETION_INCONSISTENT"),
            ),
        ] {
            let mut candidate = completion.clone();
            candidate.case_file = reported_path;
            candidate.failure_code = failure_code;
            assert_eq!(verify(&candidate).err().map(|(code, _)| code), diagnostic);
        }

        let mut changed = saved.clone();
        changed.seed += 1;
        write_json_atomic(&case_path, &changed).unwrap();
        assert_eq!(verify(&completion).unwrap_err().0, "REPLAY_RECORD_INVALID");

        changed.seed = saved.seed;
        changed.stage = CaseStage::Proptest;
        write_json_atomic(&case_path, &changed).unwrap();
        assert_eq!(verify(&completion).unwrap_err().0, "REPLAY_RECORD_INVALID");

        changed.stage = CaseStage::Trace;
        changed.shrunk_input.state = serde_json::json!({"count": "1"});
        write_json_atomic(&case_path, &changed).unwrap();
        assert_eq!(verify(&completion).unwrap_err().0, "REPLAY_RECORD_INVALID");

        changed.shrunk_input = saved.shrunk_input.clone();
        changed.shrunk_input.event["on_error"] = "stop".into();
        changed.original_input = changed.shrunk_input.clone();
        write_json_atomic(&case_path, &changed).unwrap();
        assert_eq!(verify(&completion).unwrap_err().0, "REPLAY_RECORD_INVALID");
        write_json_atomic(&case_path, &saved).unwrap();

        completion.result_counts.ok = 0;
        assert_eq!(
            verify(&completion).unwrap_err().0,
            "COMPLETION_INCONSISTENT"
        );

        let mut changed = saved.clone();
        changed.shrunk_input.event["events"][0]["tag"] = "Inc".into();
        write_json_atomic(&case_path, &changed).unwrap();
        assert_eq!(verify(&completion).unwrap_err().0, "REPLAY_RECORD_INVALID");
    }

    #[test]
    fn replay_rejects_contradictory_process_results_and_completion_records() {
        let (_temp, root, meta) = setup_synced_counter_project("replay-contradictions");
        let (target_id, digest) = parse_meta(&meta);
        let config_path = root.join("lean-bridge.toml");
        let cfg = crate::verify::stage_config(
            &config_path,
            &mut None,
            &mut None,
            &mut crate::verify::ExecutionHashes::default(),
            &mut Vec::new(),
        )
        .unwrap();
        let run_id = "current";
        let case_file = case_json_path(&cfg.artifact_dir, run_id).unwrap();
        write_sample_case(
            &case_file,
            target_id,
            run_id,
            digest,
            CaseStage::Fixtures,
            HarnessFailureCode::ResultTagMismatch,
            Some(serde_json::json!({"ok": {"count": "2"}})),
            42,
        );
        let saved = load_counterexample_record(&case_file).unwrap();
        std::fs::remove_file(&case_file).unwrap();
        let opts = ReplayOptions {
            case_file: root.join("saved.json"),
            config_path,
            format: VerifyFormat::Json,
        };
        let success = CompletionRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: target_id.to_owned(),
            run_id: run_id.to_owned(),
            ir_digest: digest.to_owned(),
            exit_code: 0,
            passed: true,
            fixture_cases_executed: 1,
            random_valid_cases_executed: 0,
            random_rejected_cases: 0,
            exhaustive_valid_cases_executed: 0,
            exhaustive_rejected_cases: 0,
            event_counts: BTreeMap::new(),
            result_counts: ResultCounts {
                ok: 1,
                ..ResultCounts::default()
            },
            duration_ms: 1,
            seed: saved.seed,
            rng_algorithm: saved.rng_algorithm.clone(),
            failure_code: None,
            case_file: None,
            coverage: None,
        };
        let mut failure = success.clone();
        failure.exit_code = 3;
        failure.passed = false;
        failure.failure_code = Some(saved.failure_code);
        failure.case_file = Some(case_file.display().to_string());
        type Change = fn(&mut CompletionRecord);
        let cases: &[(&str, &CompletionRecord, i32, Change)] = &[
            (
                "successful record with failing process",
                &success,
                101,
                |_| {},
            ),
            (
                "successful record with a failure code",
                &success,
                0,
                |rec| rec.failure_code = Some(HarnessFailureCode::RustPanic),
            ),
            ("successful record with a case file", &success, 0, |rec| {
                rec.case_file = Some("other.json".to_owned())
            }),
            ("no fixture replayed", &success, 0, |rec| {
                rec.fixture_cases_executed = 0
            }),
            ("extra random input", &success, 0, |rec| {
                rec.random_valid_cases_executed = 1
            }),
            ("random input rejected", &success, 0, |rec| {
                rec.random_rejected_cases = 1
            }),
            ("exhaustive input rejected", &success, 0, |rec| {
                rec.exhaustive_rejected_cases = 1
            }),
            ("panic reported as success", &success, 0, |rec| {
                rec.result_counts = ResultCounts {
                    panic: 1,
                    ..ResultCounts::default()
                }
            }),
            (
                "failure record with successful process",
                &failure,
                0,
                |_| {},
            ),
            ("failure record without a reason", &failure, 101, |rec| {
                rec.failure_code = None
            }),
            ("failure record without a case file", &failure, 101, |rec| {
                rec.case_file = None
            }),
            (
                "failure record with no replayed fixture",
                &failure,
                101,
                |rec| rec.fixture_cases_executed = 0,
            ),
            (
                "failed replay with random rejection",
                &failure,
                101,
                |rec| rec.random_rejected_cases = 1,
            ),
            (
                "failed replay with exhaustive rejection",
                &failure,
                101,
                |rec| rec.exhaustive_rejected_cases = 1,
            ),
            (
                "invalid input with successful process",
                &failure,
                0,
                |rec| rec.exit_code = 4,
            ),
        ];

        for &(scenario, baseline, status, change) in cases {
            let mut record = baseline.clone();
            change(&mut record);
            write_json_atomic(
                &completion_json_path(&cfg.artifact_dir, run_id).unwrap(),
                &record,
            )
            .unwrap();
            let mut run = ok_capture("", "");
            run.status_code = Some(status);
            let mut diagnostics = Vec::new();
            let verdict =
                reconcile_stage6(&opts, &cfg, run_id, digest, &saved, &run, &mut diagnostics);
            assert_eq!(verdict.exit_code, ExitCode::RuntimeOrIpcError, "{scenario}");
            assert_eq!(diagnostics[0].code, "COMPLETION_INCONSISTENT", "{scenario}");
            assert!(!verdict.resolved, "{scenario}");
        }
    }

    #[test]
    fn exit0_fix_verified_and_envs_forwarded() {
        let (_tmp, root, meta) = setup_synced_counter_project("replay-exit0");
        let (target_id, ir_digest) = parse_meta(&meta);
        let saved_path = root.join("target/lean-bridge/run-prev/case.json");
        write_sample_case(
            &saved_path,
            target_id,
            "prev",
            ir_digest,
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            424242,
        );

        let target_owned = target_id.to_owned();
        let digest_owned = ir_digest.to_owned();
        let saved_str = abs_path_string(&saved_path);
        let runner = MockRunner::passing(target_id);
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            assert_eq!(envs.get("LEAN_BRIDGE_REPLAY_FILE").unwrap(), &saved_str);
            assert_eq!(envs.get("LEAN_BRIDGE_SEED").unwrap(), "424242");
            assert_eq!(envs.get("LEAN_BRIDGE_LEAN_VERSION").unwrap(), "4.34.1");
            assert_eq!(envs.get("LEAN_BRIDGE_PROPTEST_VERSION").unwrap(), "1.12.0");

            let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
            let comp = CompletionRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: target_owned.clone(),
                run_id: run_id.clone(),
                ir_digest: digest_owned.clone(),
                exit_code: 0,
                passed: true,
                fixture_cases_executed: 0,
                random_valid_cases_executed: 1,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 0,
                exhaustive_rejected_cases: 0,
                event_counts: BTreeMap::from([("Inc".to_owned(), 1)]),
                result_counts: ResultCounts {
                    ok: 0,
                    err: 1,
                    panic: 0,
                },
                duration_ms: 5,
                seed: 424242,
                rng_algorithm: "CustomTestRng".to_owned(),
                failure_code: None,
                case_file: None,
                coverage: None,
            };
            write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
            ok_capture("test lean_bridge_conformance ... ok\n", "")
        }));

        let out = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path.clone(),
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );

        assert_eq!(out.exit_code, ExitCode::Success);
        assert!(out.report.passed);
        assert!(out.report.resolved);
        assert_eq!(out.report.source_run_id.as_deref(), Some("prev"));
        assert_eq!(
            out.report.source_failure_code,
            Some(HarnessFailureCode::ResultTagMismatch)
        );
        assert_eq!(out.report.same_failure_classification, None);
        assert_eq!(out.report.seed.as_deref(), Some("424242"));
        assert_eq!(out.report.rng_algorithm, "CustomTestRng");
        assert_eq!(out.report.stages.replay, StageStatus::Passed);
        let replay_artifact = root
            .join("target/lean-bridge")
            .join(format!("run-{}/replay.json", out.report.run_id));
        assert!(replay_artifact.exists());

        let out_human = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Human,
            },
            &runner,
        );
        assert_eq!(out_human.exit_code, ExitCode::Success);
        assert!(out_human.stdout.contains("resolved=true"));
        assert!(out_human.stderr.is_empty());
    }

    #[test]
    fn exit3_reproduced_same_and_different_classification() {
        let (_tmp, root, meta) = setup_synced_counter_project("replay-exit3");
        let (target_id, ir_digest) = parse_meta(&meta);
        let saved_path = root.join("target/lean-bridge/run-prev/case.json");
        write_sample_case(
            &saved_path,
            target_id,
            "prev",
            ir_digest,
            CaseStage::Fixtures,
            HarnessFailureCode::FixtureModelMismatch,
            Some(serde_json::json!({ "err": "Full" })),
            999,
        );

        for (replayed_code, expected_same) in [
            (HarnessFailureCode::FixtureModelMismatch, true),
            (HarnessFailureCode::RustPanic, false),
        ] {
            let target_owned = target_id.to_owned();
            let digest_owned = ir_digest.to_owned();
            let runner = MockRunner::passing(target_id);
            *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
                let new_case_path = case_json_path(art_dir, run_id).unwrap();
                let actual = if replayed_code == HarnessFailureCode::RustPanic {
                    RecordedActual::Panic(PanicDetail {
                        message: "boom".to_owned(),
                    })
                } else {
                    RecordedActual::Ok(serde_json::json!({ "count": "0" }))
                };
                let counts = if replayed_code == HarnessFailureCode::RustPanic {
                    ResultCounts {
                        ok: 0,
                        err: 0,
                        panic: 1,
                    }
                } else {
                    ResultCounts {
                        ok: 1,
                        err: 0,
                        panic: 0,
                    }
                };
                let rec = CounterexampleRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: target_owned.clone(),
                    run_id: run_id.clone(),
                    ir_digest: digest_owned.clone(),
                    stage: CaseStage::Fixtures,
                    failure_code: replayed_code,
                    original_input: lean_bridge_runtime::record::CaseInput {
                        state: serde_json::json!({ "count": "3" }),
                        event: serde_json::json!("Inc"),
                    },
                    shrunk_input: lean_bridge_runtime::record::CaseInput {
                        state: serde_json::json!({ "count": "3" }),
                        event: serde_json::json!("Inc"),
                    },
                    shrink_steps: 0,
                    expected: Some(serde_json::json!({ "err": "Full" })),
                    fixture_expected: Some(serde_json::json!({ "err": "Full" })),
                    actual,
                    invariant_passed: true,
                    postcondition_passed: false,
                    seed: 999,
                    rng_algorithm: "CustomTestRng".to_owned(),
                    dependency_versions: BTreeMap::new(),
                };
                write_json_atomic(&new_case_path, &rec).unwrap();
                let comp = CompletionRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: target_owned.clone(),
                    run_id: run_id.clone(),
                    ir_digest: digest_owned.clone(),
                    exit_code: 3,
                    passed: false,
                    fixture_cases_executed: 1,
                    random_valid_cases_executed: 0,
                    random_rejected_cases: 0,
                    exhaustive_valid_cases_executed: 0,
                    exhaustive_rejected_cases: 0,
                    event_counts: BTreeMap::from([("Inc".to_owned(), 1)]),
                    result_counts: counts,
                    duration_ms: 4,
                    seed: 999,
                    rng_algorithm: "CustomTestRng".to_owned(),
                    failure_code: Some(replayed_code),
                    case_file: Some(new_case_path.display().to_string()),
                    coverage: None,
                };
                write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
                CommandCaptureResult {
                    status_code: Some(101),
                    timed_out: false,
                    spawn_error: None,
                    stdout: String::new(),
                    stderr: format!("[lean-bridge exit=3] {replayed_code}"),
                }
            }));

            let out = run_replay_with_runner(
                &ReplayOptions {
                    case_file: saved_path.clone(),
                    config_path: root.join("lean-bridge.toml"),
                    format: VerifyFormat::Human,
                },
                &runner,
            );
            assert_eq!(out.exit_code, ExitCode::ConformanceFailure);
            assert!(!out.report.passed);
            assert!(!out.report.resolved);
            assert_eq!(out.report.same_failure_classification, Some(expected_same));
            let failure = out.report.failure.as_ref().unwrap();
            assert_eq!(failure.code, replayed_code);
            assert!(failure.replay_file.contains(&out.report.run_id));
            assert!(out.stderr.contains("resolved=false"));
        }
    }

    #[test]
    fn exit1_exit2_exit4_exit5_early_stage_failures() {
        let (_tmp, root, meta) = setup_synced_counter_project("replay-early-exits");
        let (target_id, ir_digest) = parse_meta(&meta);
        let saved_path = root.join("target/lean-bridge/run-prev/case.json");
        write_sample_case(
            &saved_path,
            target_id,
            "prev",
            ir_digest,
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            1,
        );

        let runner = MockRunner::passing(target_id);
        let out4_cfg = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path.clone(),
                config_path: root.join("nonexistent.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out4_cfg.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(out4_cfg.report.stages.config, StageStatus::Failed);

        let mut runner2 = MockRunner::passing(target_id);
        runner2.audit_json = sample_audit_json(target_id, false);
        let out2 = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path.clone(),
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner2,
        );
        assert_eq!(out2.exit_code, ExitCode::ProofAuditFailure);
        assert_eq!(out2.report.stages.audit, StageStatus::Failed);

        let out_empty = run_replay_with_runner(
            &ReplayOptions {
                case_file: PathBuf::new(),
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out_empty.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(out_empty.report.stages.audit, StageStatus::Passed);
        assert_eq!(out_empty.report.stages.case_load, StageStatus::Failed);
        assert_eq!(
            out_empty.report.diagnostics[0].code,
            "REPLAY_CASE_PATH_EMPTY"
        );

        let out_missing = run_replay_with_runner(
            &ReplayOptions {
                case_file: root.join("missing_case.json"),
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out_missing.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(
            out_missing.report.diagnostics[0].code,
            "REPLAY_CASE_LOAD_FAILED"
        );

        let wrong_ir_path = root.join("target/lean-bridge/wrong_ir.json");
        write_sample_case(
            &wrong_ir_path,
            target_id,
            "prev",
            "0000000000000000000000000000000000000000000000000000000000000000",
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            1,
        );
        let out_wrong_ir = run_replay_with_runner(
            &ReplayOptions {
                case_file: wrong_ir_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out_wrong_ir.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(
            out_wrong_ir.report.diagnostics[0].code,
            "REPLAY_IR_DIGEST_MISMATCH"
        );

        let wrong_target_path = root.join("target/lean-bridge/wrong_target.json");
        write_sample_case(
            &wrong_target_path,
            "other-target",
            "prev",
            ir_digest,
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            1,
        );
        let out_wrong_target = run_replay_with_runner(
            &ReplayOptions {
                case_file: wrong_target_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out_wrong_target.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(
            out_wrong_target.report.diagnostics[0].code,
            "REPLAY_TARGET_MISMATCH"
        );

        let bad_run_id_path = root.join("target/lean-bridge/bad_run_id.json");
        write_sample_case(
            &bad_run_id_path,
            target_id,
            "../evil",
            ir_digest,
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            1,
        );
        let out_bad_run_id = run_replay_with_runner(
            &ReplayOptions {
                case_file: bad_run_id_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out_bad_run_id.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(
            out_bad_run_id.report.diagnostics[0].code,
            "REPLAY_CASE_INVALID"
        );

        let bad_fixture_path = root.join("target/lean-bridge/bad_fixture.json");
        write_sample_case(
            &bad_fixture_path,
            target_id,
            "prev",
            ir_digest,
            CaseStage::Fixtures,
            HarnessFailureCode::FixtureModelMismatch,
            None,
            1,
        );
        let out_bad_fix = run_replay_with_runner(
            &ReplayOptions {
                case_file: bad_fixture_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out_bad_fix.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(
            out_bad_fix.report.diagnostics[0].code,
            "REPLAY_MISSING_FIXTURE_EXPECTED"
        );

        let mut runner5 = MockRunner::passing(target_id);
        runner5.rust_build_exit = Some(101);
        let out5 = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path.clone(),
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner5,
        );
        assert_eq!(out5.exit_code, ExitCode::RustCompileError);
        assert_eq!(out5.report.stages.case_load, StageStatus::Passed);
        assert_eq!(out5.report.stages.rust_build, StageStatus::Failed);

        fs::write(
            root.join("src/counter.rs"),
            "/// @lean_bridge model\n#[derive(Clone, Debug)]\npub struct State { pub count: u16 }\n/// @lean_bridge model\n#[derive(Clone, Debug)]\npub enum Event { Inc }\n/// @lean_bridge model\n#[derive(Clone, Debug)]\npub enum Error { Full }\n/// @lean_bridge transition\npub fn step(s: State, _e: Event) -> Result<State, Error> { Ok(s) }\n",
        )
        .unwrap();
        let out1 = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out1.exit_code, ExitCode::Drift);
        assert_eq!(out1.report.stages.drift, StageStatus::Failed);
    }

    #[test]
    fn exit6_stage6_contradictions_and_persist_failure() {
        let (_tmp, root, meta) = setup_synced_counter_project("replay-exit6");
        let (target_id, ir_digest) = parse_meta(&meta);
        let saved_path = root.join("target/lean-bridge/run-prev/case.json");
        write_sample_case(
            &saved_path,
            target_id,
            "prev",
            ir_digest,
            CaseStage::Proptest,
            HarnessFailureCode::ResultTagMismatch,
            None,
            55,
        );

        for (spawn_err, timed_out, status_code, expected_code) in [
            (Some("enoent".to_owned()), false, None, "TEST_SPAWN_FAILED"),
            (None, true, None, "TEST_TIMEOUT"),
            (None, false, None, "TEST_TERMINATED_BY_SIGNAL"),
        ] {
            let runner = MockRunner::passing(target_id);
            *runner.run_action.borrow_mut() = Some(Box::new(move |_, _| CommandCaptureResult {
                status_code,
                timed_out,
                spawn_error: spawn_err.clone(),
                stdout: String::new(),
                stderr: "crashed".to_owned(),
            }));
            let out = run_replay_with_runner(
                &ReplayOptions {
                    case_file: saved_path.clone(),
                    config_path: root.join("lean-bridge.toml"),
                    format: VerifyFormat::Json,
                },
                &runner,
            );
            assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
            assert_eq!(out.report.diagnostics[0].code, expected_code);
        }

        for wrong_count in [true, false] {
            let target_owned = target_id.to_owned();
            let digest_owned = ir_digest.to_owned();
            let runner = MockRunner::passing(target_id);
            *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
                let comp = CompletionRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: target_owned.clone(),
                    run_id: run_id.clone(),
                    ir_digest: digest_owned.clone(),
                    exit_code: 0,
                    passed: true,
                    fixture_cases_executed: usize::from(wrong_count),
                    random_valid_cases_executed: if wrong_count { 0 } else { 1 },
                    random_rejected_cases: 0,
                    exhaustive_valid_cases_executed: 0,
                    exhaustive_rejected_cases: 0,
                    event_counts: BTreeMap::new(),
                    result_counts: ResultCounts {
                        ok: 1,
                        err: 0,
                        panic: 0,
                    },
                    duration_ms: 1,
                    seed: if wrong_count { 55 } else { 77 },
                    rng_algorithm: "CustomTestRng".to_owned(),
                    failure_code: None,
                    case_file: None,
                    coverage: None,
                };
                write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
                ok_capture("", "")
            }));
            let out = run_replay_with_runner(
                &ReplayOptions {
                    case_file: saved_path.clone(),
                    config_path: root.join("lean-bridge.toml"),
                    format: VerifyFormat::Json,
                },
                &runner,
            );
            assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
            assert_eq!(out.report.stages.replay, StageStatus::Failed);
        }

        for (comp_code, expected_exit) in [
            (4, ExitCode::ConfigOrSyntaxError),
            (6, ExitCode::RuntimeOrIpcError),
        ] {
            let target_owned = target_id.to_owned();
            let digest_owned = ir_digest.to_owned();
            let runner = MockRunner::passing(target_id);
            *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
                let comp = CompletionRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: target_owned.clone(),
                    run_id: run_id.clone(),
                    ir_digest: digest_owned.clone(),
                    exit_code: comp_code,
                    passed: false,
                    fixture_cases_executed: 0,
                    random_valid_cases_executed: 0,
                    random_rejected_cases: 0,
                    exhaustive_valid_cases_executed: 0,
                    exhaustive_rejected_cases: 0,
                    event_counts: BTreeMap::new(),
                    result_counts: ResultCounts::default(),
                    duration_ms: 1,
                    seed: 55,
                    rng_algorithm: "CustomTestRng".to_owned(),
                    failure_code: None,
                    case_file: None,
                    coverage: None,
                };
                write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
                CommandCaptureResult {
                    status_code: Some(101),
                    timed_out: false,
                    spawn_error: None,
                    stdout: String::new(),
                    stderr: format!("[lean-bridge exit={comp_code}] failed"),
                }
            }));
            let out = run_replay_with_runner(
                &ReplayOptions {
                    case_file: saved_path.clone(),
                    config_path: root.join("lean-bridge.toml"),
                    format: VerifyFormat::Json,
                },
                &runner,
            );
            assert_eq!(out.exit_code, expected_exit);
            assert!(!out.report.resolved);
            assert!(out.report.conformance.is_some());
        }

        // Exit 6 completion with status_code 0 is rejected as COMPLETION_CONTRADICTION.
        {
            let target_owned = target_id.to_owned();
            let digest_owned = ir_digest.to_owned();
            let runner = MockRunner::passing(target_id);
            *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
                let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
                let comp = CompletionRecord {
                    schema_version: RECORD_SCHEMA_VERSION,
                    target_id: target_owned.clone(),
                    run_id: run_id.clone(),
                    ir_digest: digest_owned.clone(),
                    exit_code: 6,
                    passed: false,
                    fixture_cases_executed: 0,
                    random_valid_cases_executed: 0,
                    random_rejected_cases: 0,
                    exhaustive_valid_cases_executed: 0,
                    exhaustive_rejected_cases: 0,
                    event_counts: BTreeMap::new(),
                    result_counts: ResultCounts::default(),
                    duration_ms: 1,
                    seed: 55,
                    rng_algorithm: "CustomTestRng".to_owned(),
                    failure_code: None,
                    case_file: None,
                    coverage: None,
                };
                write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
                ok_capture("", "")
            }));
            let out = run_replay_with_runner(
                &ReplayOptions {
                    case_file: saved_path.clone(),
                    config_path: root.join("lean-bridge.toml"),
                    format: VerifyFormat::Json,
                },
                &runner,
            );
            assert_eq!(out.exit_code, ExitCode::RuntimeOrIpcError);
            assert_eq!(out.report.diagnostics[0].code, "COMPLETION_CONTRADICTION");
            assert!(out.report.conformance.is_some());
        }

        // Stage 4 path conflict detects equivalent relative/parent/nonexistent paths.
        {
            let mut target = None;
            let mut digest = None;
            let mut hashes = crate::verify::ExecutionHashes::default();
            let mut diags = Vec::new();
            let mut cfg_ok = crate::verify::stage_config(
                &root.join("lean-bridge.toml"),
                &mut target,
                &mut digest,
                &mut hashes,
                &mut diags,
            )
            .ok()
            .unwrap();
            cfg_ok.artifact_dir = PathBuf::from("./target/lean-bridge");
            let err = stage_case_load(
                Path::new("target/lean-bridge/run-r1/../run-r1/case.json"),
                &cfg_ok,
                "r1",
                ir_digest,
                &mut diags,
            )
            .unwrap_err();
            assert_eq!(err, ExitCode::ConfigOrSyntaxError);
            assert_eq!(diags[0].code, "REPLAY_CASE_PATH_CONFLICT");
        }

        // Persist failure on Exit 0 flips report to Exit 6, passed = false, resolved = false.
        let blocking_artifact_dir = root.join("not-a-dir");
        fs::write(&blocking_artifact_dir, b"file").unwrap();
        let runner = MockRunner::passing(target_id);
        let outcome = finalize_replay(
            &ReplayOptions {
                case_file: saved_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            Instant::now(),
            ReplayReport {
                schema_version: REPLAY_SCHEMA_VERSION,
                target: Some(target_id.to_owned()),
                run_id: "persist-fail".to_owned(),
                source_run_id: Some("prev".to_owned()),
                source_case_file: "case.json".to_owned(),
                source_failure_code: Some(HarnessFailureCode::ResultTagMismatch),
                same_failure_classification: None,
                ir_digest: Some(ir_digest.to_owned()),
                exit_code: ExitCode::Success.as_i32(),
                passed: true,
                resolved: true,
                failed_stage: None,
                stages: ReplayStagesReport {
                    config: StageStatus::Passed,
                    drift: StageStatus::Passed,
                    audit: StageStatus::Passed,
                    case_load: StageStatus::Passed,
                    rust_build: StageStatus::Passed,
                    replay: StageStatus::Passed,
                },
                duration_ms: 1,
                seed: Some("55".to_owned()),
                rng_algorithm: "CustomTestRng".to_owned(),
                audit: None,
                conformance: None,
                failure: None,
                counterexample: None,
                diagnostics: Vec::new(),
                execution_record: init_execution_record(&runner),
            },
            Some(&blocking_artifact_dir),
            ExitCode::Success,
        );
        assert_eq!(outcome.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(!outcome.report.passed);
        assert!(!outcome.report.resolved);
        assert_eq!(outcome.report.stages.replay, StageStatus::Failed);
        assert_eq!(outcome.report.failed_stage.as_deref(), Some("replay"));
        assert_eq!(
            outcome.report.diagnostics[0].code,
            "REPLAY_RECORD_WRITE_FAILED"
        );
    }

    #[test]
    fn replay_supports_exhaustive_stage_and_rejects_rejected_cases() {
        let (_tmp, root, meta) = setup_synced_counter_project("p2-7-replay-exh");
        let (target_id, ir_digest) = parse_meta(&meta);
        let saved_path = root.join("target/lean-bridge/run-prev/case.json");
        write_sample_case(
            &saved_path,
            target_id,
            "prev",
            ir_digest,
            CaseStage::Exhaustive,
            HarnessFailureCode::ResultTagMismatch,
            None,
            55,
        );

        // 1. Healthy exhaustive replay (exhaustive_valid == 1, rejected == 0) -> Exit 0
        let runner = MockRunner::passing(target_id);
        let td1 = target_id.to_owned();
        let dg1 = ir_digest.to_owned();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
            let comp = CompletionRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: td1.clone(),
                run_id: run_id.clone(),
                ir_digest: dg1.clone(),
                exit_code: 0,
                passed: true,
                fixture_cases_executed: 0,
                random_valid_cases_executed: 0,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 1,
                exhaustive_rejected_cases: 0,
                event_counts: BTreeMap::new(),
                result_counts: ResultCounts {
                    ok: 1,
                    err: 0,
                    panic: 0,
                },
                duration_ms: 1,
                seed: 55,
                rng_algorithm: "CustomTestRng".to_owned(),
                failure_code: None,
                case_file: None,
                coverage: None,
            };
            write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
            ok_capture("", "")
        }));
        let ok_out = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path.clone(),
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Human,
            },
            &runner,
        );
        assert_eq!(ok_out.exit_code, ExitCode::Success, "{}", ok_out.stdout);
        assert!(ok_out.report.resolved);

        // 2. Contradiction: exhaustive_rejected_cases != 0 on Exit 0 -> Exit 6
        let td2 = target_id.to_owned();
        let dg2 = ir_digest.to_owned();
        *runner.run_action.borrow_mut() = Some(Box::new(move |art_dir, envs| {
            let run_id = &envs["LEAN_BRIDGE_RUN_ID"];
            let comp = CompletionRecord {
                schema_version: RECORD_SCHEMA_VERSION,
                target_id: td2.clone(),
                run_id: run_id.clone(),
                ir_digest: dg2.clone(),
                exit_code: 0,
                passed: true,
                fixture_cases_executed: 0,
                random_valid_cases_executed: 0,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 1,
                exhaustive_rejected_cases: 1,
                event_counts: BTreeMap::new(),
                result_counts: ResultCounts::default(),
                duration_ms: 1,
                seed: 55,
                rng_algorithm: "CustomTestRng".to_owned(),
                failure_code: None,
                case_file: None,
                coverage: None,
            };
            write_json_atomic(&completion_json_path(art_dir, run_id).unwrap(), &comp).unwrap();
            ok_capture("", "")
        }));
        let bad_out = run_replay_with_runner(
            &ReplayOptions {
                case_file: saved_path,
                config_path: root.join("lean-bridge.toml"),
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(bad_out.exit_code, ExitCode::RuntimeOrIpcError);
        assert_eq!(
            bad_out.report.diagnostics[0].code,
            "COMPLETION_INCONSISTENT"
        );
    }
}
