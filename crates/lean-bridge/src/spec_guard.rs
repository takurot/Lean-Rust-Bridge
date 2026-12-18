//! Approved-specification change detection and protection gate (`lean-bridge spec-guard`).

use crate::config::{parse_config_set, Config, ConfigError, LoadedConfig};
use crate::ir::normalize_source_rel_path;
use crate::verify::{
    expected_managed_rel_paths_from_config, generate_run_id, init_execution_record,
    render_diagnostics, stage_audit, stage_drift, stage_target_config, AuditSummary,
    ExecutionHashes, StageConfigOk, StageStatus, SystemVerifyRunner, VerifyDiagnostic,
    VerifyFormat, VerifyRunner,
};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::write_json_atomic;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Current schema version for `spec-guard --format json` and `spec-guard.json`.
pub const SPEC_GUARD_SCHEMA_VERSION: u32 = 1;

/// Options for `lean-bridge spec-guard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecGuardOptions {
    pub config_path: PathBuf,
    pub base_ref: String,
    pub allow_approved_spec_changes: bool,
    pub format: VerifyFormat,
}

/// Complete `spec-guard` invocation outcome with exit code, structured report, and streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecGuardOutcome {
    pub exit_code: ExitCode,
    pub report: SpecGuardReport,
    pub stdout: String,
    pub stderr: String,
}

/// Authority classification assigned to each changed file in `spec-guard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeAuthority {
    AiEditable,
    ProofRequiresAudit,
    GeneratedManaged,
    ProtectedSpec,
}

/// A single repository change classified against the trust boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedChange {
    pub path: String,
    pub git_status: String,
    pub authority: ChangeAuthority,
    pub reason: String,
}

/// Heuristic or structural weakening signal surfaced in `spec-guard` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeakeningSignal {
    pub code: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub detail: String,
}

/// Status of each stage in the 5-stage `spec-guard` pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecGuardStages {
    pub config: StageStatus,
    pub diff: StageStatus,
    pub drift: StageStatus,
    pub policy: StageStatus,
    pub audit: StageStatus,
}

impl Default for SpecGuardStages {
    fn default() -> Self {
        Self {
            config: StageStatus::Skipped,
            diff: StageStatus::Skipped,
            drift: StageStatus::Skipped,
            policy: StageStatus::Skipped,
            audit: StageStatus::Skipped,
        }
    }
}

/// Aggregate counts of classified changes and detected weakening signals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecGuardSummary {
    pub total_changed: usize,
    pub ai_editable: usize,
    pub proof_requires_audit: usize,
    pub generated_managed: usize,
    pub protected_spec: usize,
    pub weakening_signals: usize,
}

/// Complete `spec-guard --format json` (`schema_version = 1`) report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecGuardReport {
    pub schema_version: u32,
    pub target: Option<String>,
    pub run_id: String,
    pub base_ref: String,
    pub merge_base: Option<String>,
    pub exit_code: i32,
    pub passed: bool,
    pub approved_override: bool,
    pub failed_stage: Option<String>,
    pub stages: SpecGuardStages,
    pub summary: SpecGuardSummary,
    pub changes: Vec<ClassifiedChange>,
    pub weakening_signals: Vec<WeakeningSignal>,
    pub audit: Option<AuditSummary>,
    pub diagnostics: Vec<VerifyDiagnostic>,
    pub duration_ms: u64,
}

/// Runs `lean-bridge spec-guard` against the real system toolchain and git CLI.
pub fn run_spec_guard(opts: &SpecGuardOptions) -> SpecGuardOutcome {
    run_spec_guard_with_runner(opts, &SystemVerifyRunner)
}

/// Runs `lean-bridge spec-guard` using a custom [`VerifyRunner`] (for deterministic tests).
pub fn run_spec_guard_with_runner<R: VerifyRunner>(
    opts: &SpecGuardOptions,
    runner: &R,
) -> SpecGuardOutcome {
    run_spec_guard_target(
        opts,
        runner,
        LoadedConfig::load_from_file(&opts.config_path),
        None,
        &[],
    )
}

pub(crate) fn run_spec_guard_target<R: VerifyRunner>(
    opts: &SpecGuardOptions,
    runner: &R,
    loaded: Result<LoadedConfig, ConfigError>,
    known_tests: Option<&BTreeSet<String>>,
    other_configs: &[Config],
) -> SpecGuardOutcome {
    let started_at = Instant::now();
    let run_id = generate_run_id();
    let mut hashes = ExecutionHashes::default();
    let mut tool_versions = init_execution_record(runner).tool_versions;

    let mut report = SpecGuardReport {
        schema_version: SPEC_GUARD_SCHEMA_VERSION,
        target: None,
        run_id: run_id.clone(),
        base_ref: opts.base_ref.clone(),
        merge_base: None,
        exit_code: ExitCode::ConfigOrSyntaxError.as_i32(),
        passed: false,
        approved_override: false,
        failed_stage: None,
        stages: SpecGuardStages::default(),
        summary: SpecGuardSummary::default(),
        changes: Vec::new(),
        weakening_signals: Vec::new(),
        audit: None,
        diagnostics: Vec::new(),
        duration_ms: 0,
    };

    // Stage 1: CLI & config validation
    report.stages.config = StageStatus::Failed;
    report.failed_stage = Some("config".to_owned());
    if let Err(reason) = validate_base_ref_input(&opts.base_ref) {
        report.diagnostics.push(VerifyDiagnostic {
            stage: "config".to_owned(),
            path: None,
            line: None,
            column: None,
            code: "INVALID_BASE_REF".to_owned(),
            reason,
            hint: Some("pass a valid git revision such as `--base-ref origin/main`".to_owned()),
        });
        return finalize_spec_guard(
            opts,
            started_at,
            report,
            None,
            ExitCode::ConfigOrSyntaxError,
        );
    }

    let mut ir_digest = None;
    let stage_cfg = match stage_target_config(
        loaded,
        known_tests,
        &mut report.target,
        &mut ir_digest,
        &mut hashes,
        &mut report.diagnostics,
    ) {
        Ok(ok) => ok,
        Err((exit, art_dir)) => {
            return finalize_spec_guard(opts, started_at, report, art_dir.as_deref(), exit);
        }
    };
    report.stages.config = StageStatus::Passed;
    let artifact_dir = stage_cfg.artifact_dir.clone();

    // Stage 2: Git diff, authority classification & weakening signals
    report.stages.diff = StageStatus::Failed;
    report.failed_stage = Some("diff".to_owned());
    let diff_out = match stage_diff(&stage_cfg, &opts.base_ref, other_configs, &mut report) {
        Ok(ok) => ok,
        Err(exit) => {
            return finalize_spec_guard(opts, started_at, report, Some(&artifact_dir), exit);
        }
    };
    report.stages.diff = StageStatus::Passed;

    // Stage 3: Mandatory drift gate (`sync --check` + `gen-tests --check`)
    report.stages.drift = StageStatus::Failed;
    report.failed_stage = Some("drift".to_owned());
    if let Err(exit) = stage_drift(&stage_cfg, &mut hashes, &mut report.diagnostics) {
        return finalize_spec_guard(opts, started_at, report, Some(&artifact_dir), exit);
    }
    report.stages.drift = StageStatus::Passed;

    // Stage 4: Protection policy enforcement
    report.stages.policy = StageStatus::Failed;
    report.failed_stage = Some("policy".to_owned());
    if let Err(exit) = stage_policy(opts, &diff_out, &mut report) {
        return finalize_spec_guard(opts, started_at, report, Some(&artifact_dir), exit);
    }
    report.stages.policy = StageStatus::Passed;

    // Stage 5: Conditional Lean build + proof/axiom audit
    let audit_required = !diff_out.proof_changes.is_empty()
        || !diff_out.generated_changes.is_empty()
        || (!diff_out.protected_changes.is_empty() && opts.allow_approved_spec_changes);
    if !audit_required {
        report.stages.audit = StageStatus::Skipped;
        report.failed_stage = None;
        return finalize_spec_guard(
            opts,
            started_at,
            report,
            Some(&artifact_dir),
            ExitCode::Success,
        );
    }

    report.stages.audit = StageStatus::Failed;
    report.failed_stage = Some("audit".to_owned());
    match stage_audit(
        runner,
        &stage_cfg,
        &run_id,
        &mut hashes,
        &mut tool_versions,
        &mut report.audit,
        &mut report.diagnostics,
    ) {
        Ok(_) => {
            report.stages.audit = StageStatus::Passed;
            report.failed_stage = None;
            finalize_spec_guard(
                opts,
                started_at,
                report,
                Some(&artifact_dir),
                ExitCode::Success,
            )
        }
        Err(exit) => finalize_spec_guard(opts, started_at, report, Some(&artifact_dir), exit),
    }
}

struct StageDiffOk {
    proof_changes: Vec<String>,
    generated_changes: Vec<String>,
    protected_changes: Vec<String>,
    has_initializer_violation: bool,
}

#[derive(Debug)]
struct RepoLayout {
    git_root: PathBuf,
    canon_git_root: PathBuf,
    project_rel: String,
    ws_rel: String,
    config_rel: String,
}

#[derive(Debug, Default)]
struct AuthorityMatcher {
    generated_exact: BTreeSet<String>,
    proofs_prefixes: Vec<String>,
    models_prefixes_ci: Vec<String>,
    dedicated_lean_prefixes_ci: Vec<String>,
    lean_root_dirs_ci: Vec<String>,
    protected_exact_ci: BTreeSet<String>,
    protected_prefixes_ci: Vec<String>,
    tcb_exact_ci: BTreeSet<String>,
    tcb_prefixes_ci: Vec<String>,
    governance_exact_ci: BTreeSet<String>,
    governance_prefixes_ci: Vec<String>,
    cases_exact_ci: BTreeSet<String>,
    untracked_exclude_prefixes: Vec<String>,
    extra_untracked_scan_roots: Vec<String>,
    dedicated_lean_dirs_rel: Vec<String>,
}

impl AuthorityMatcher {
    fn add_prot_exact(&mut self, p: String) {
        let trimmed = p.trim_end_matches('/');
        if !trimmed.is_empty() {
            self.protected_exact_ci.insert(trimmed.to_ascii_lowercase());
        }
    }

    fn add_tcb_exact(&mut self, p: String) {
        let trimmed = p.trim_end_matches('/');
        if !trimmed.is_empty() {
            let low = trimmed.to_ascii_lowercase();
            self.protected_exact_ci.insert(low.clone());
            self.tcb_exact_ci.insert(low);
        }
    }

    fn add_tcb_dir(&mut self, p: String) {
        let trimmed = p.trim_end_matches('/');
        if !trimmed.is_empty() {
            let low_exact = trimmed.to_ascii_lowercase();
            let low_prefix = ensure_trailing_slash(&low_exact);
            self.protected_exact_ci.insert(low_exact.clone());
            self.tcb_exact_ci.insert(low_exact);
            self.protected_prefixes_ci.push(low_prefix.clone());
            self.tcb_prefixes_ci.push(low_prefix);
        }
    }

    fn add_gov_exact(&mut self, p: &str) {
        let low = p.trim_end_matches('/').to_ascii_lowercase();
        if !low.is_empty() {
            self.protected_exact_ci.insert(low.clone());
            self.governance_exact_ci.insert(low);
        }
    }

    fn add_gov_dir(&mut self, p: &str) {
        let low_exact = p.trim_end_matches('/').to_ascii_lowercase();
        if !low_exact.is_empty() {
            let low_prefix = ensure_trailing_slash(&low_exact);
            self.protected_exact_ci.insert(low_exact.clone());
            self.governance_exact_ci.insert(low_exact);
            self.protected_prefixes_ci.push(low_prefix.clone());
            self.governance_prefixes_ci.push(low_prefix);
        }
    }
}

fn validate_base_ref_input(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw.contains('\0') {
        return Err("--base-ref must be a non-empty string without NUL bytes".to_owned());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "invalid --base-ref '{raw}': git revision must not start with '-'"
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!(
            "invalid --base-ref '{raw}': git revision must not contain whitespace"
        ));
    }
    Ok(())
}

fn stage_diff(
    stage_cfg: &StageConfigOk,
    base_ref: &str,
    other_configs: &[Config],
    report: &mut SpecGuardReport,
) -> Result<StageDiffOk, ExitCode> {
    let loaded = &stage_cfg.loaded;
    let layout = resolve_repo_layout(stage_cfg, &mut report.diagnostics)?;
    check_configured_symlinks(&layout, loaded, &mut report.diagnostics)?;

    let base_commit = resolve_base_commit(&layout.git_root, base_ref, &mut report.diagnostics)?;
    let merge_base = resolve_merge_base(&layout.git_root, &base_commit, &mut report.diagnostics)?;
    report.merge_base = Some(merge_base.clone());

    let base_configs = load_base_configs_if_present(
        &layout.git_root,
        &merge_base,
        &layout.config_rel,
        &mut report.diagnostics,
    )?;

    let configs = std::iter::once(&loaded.config)
        .chain(other_configs)
        .chain(&base_configs);
    let matcher = build_authority_matcher(&layout, stage_cfg, configs)?;
    let changed_map =
        collect_changed_files(&layout, &matcher, &merge_base, &mut report.diagnostics)?;

    let mut proof_changes = Vec::new();
    let mut generated_changes = Vec::new();
    let mut protected_changes = Vec::new();
    let mut summary = SpecGuardSummary {
        total_changed: changed_map.len(),
        ..SpecGuardSummary::default()
    };

    for (path, git_status) in &changed_map {
        let mut symlink_violation = false;
        if matcher.requires_no_symlink_check(path) {
            if let Err(detail) = verify_repo_file_not_symlink(&layout.git_root, path) {
                symlink_violation = true;
                report.weakening_signals.push(WeakeningSignal {
                    code: "SYMLINK_ESCAPE".to_owned(),
                    path: path.clone(),
                    line: None,
                    detail,
                });
            }
        }

        let (authority, reason) = if symlink_violation {
            (
                ChangeAuthority::ProtectedSpec,
                "symlink is disallowed under Lean, TCB, or governance boundary".to_owned(),
            )
        } else {
            matcher.classify(path)
        };

        match authority {
            ChangeAuthority::AiEditable => summary.ai_editable += 1,
            ChangeAuthority::ProofRequiresAudit => {
                summary.proof_requires_audit += 1;
                proof_changes.push(path.clone());
            }
            ChangeAuthority::GeneratedManaged => {
                summary.generated_managed += 1;
                generated_changes.push(path.clone());
            }
            ChangeAuthority::ProtectedSpec => {
                summary.protected_spec += 1;
                protected_changes.push(path.clone());
            }
        }

        report.changes.push(ClassifiedChange {
            path: path.clone(),
            git_status: git_status.clone(),
            authority,
            reason,
        });
    }

    let has_initializer_violation = collect_weakening_signals(
        &layout,
        &matcher,
        &merge_base,
        &changed_map,
        loaded,
        base_configs
            .iter()
            .find(|config| config.target.id == loaded.config.target.id)
            .or(match base_configs.as_slice() {
                [config] if other_configs.is_empty() => Some(config),
                _ => None,
            }),
        &mut report.weakening_signals,
        &mut report.diagnostics,
    )?;
    summary.weakening_signals = report.weakening_signals.len();
    report.summary = summary;

    Ok(StageDiffOk {
        proof_changes,
        generated_changes,
        protected_changes,
        has_initializer_violation,
    })
}

fn stage_policy(
    opts: &SpecGuardOptions,
    diff_out: &StageDiffOk,
    report: &mut SpecGuardReport,
) -> Result<(), ExitCode> {
    if diff_out.has_initializer_violation {
        let init_sig = report
            .weakening_signals
            .iter()
            .find(|s| s.code == "UNSOUND_LEAN_INITIALIZER");
        report.diagnostics.push(VerifyDiagnostic {
            stage: "policy".to_owned(),
            path: init_sig.map(|s| s.path.clone()),
            line: init_sig.and_then(|s| s.line),
            column: None,
            code: "UNSOUND_LEAN_INITIALIZER_BLOCKED".to_owned(),
            reason: "changed Lean file introduces `initialize` / `@[init]` / `attribute [init]` code, which is blocked prior to Lean audit execution".to_owned(),
            hint: Some(
                "remove `initialize` / `builtin_initialize` / `@[init]` / `attribute [init]` from Lean models and proofs".to_owned(),
            ),
        });
        return Err(ExitCode::SpecGuardViolation);
    }

    if !diff_out.protected_changes.is_empty() && !opts.allow_approved_spec_changes {
        let listed = diff_out.protected_changes.join(", ");
        report.diagnostics.push(VerifyDiagnostic {
            stage: "policy".to_owned(),
            path: diff_out.protected_changes.first().cloned(),
            line: None,
            column: None,
            code: "PROTECTED_SPEC_CHANGE_BLOCKED".to_owned(),
            reason: format!(
                "unapproved modification to protected specification/governance file(s): {listed}"
            ),
            hint: Some(
                "obtain human CODEOWNER review and re-run with `--allow-approved-spec-changes` only after approval"
                    .to_owned(),
            ),
        });
        return Err(ExitCode::SpecGuardViolation);
    }

    if !diff_out.protected_changes.is_empty() && opts.allow_approved_spec_changes {
        report.approved_override = true;
    }

    Ok(())
}

fn run_git_raw(cwd: &Path, args: &[&OsStr]) -> Result<(Option<i32>, Vec<u8>, String), String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(["--no-pager", "-c", "core.quotepath=false"])
        .args(args);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    Ok((
        output.status.code(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn run_git_str(cwd: &Path, args: &[&str]) -> Result<(Option<i32>, String, String), String> {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let (code, stdout, stderr) = run_git_raw(cwd, &os_args)?;
    let text =
        String::from_utf8(stdout).map_err(|_| "git output contained non-UTF-8 bytes".to_owned())?;
    Ok((code, text, stderr))
}

fn git_diff_diag(code: &str, reason: String, hint: Option<&str>) -> VerifyDiagnostic {
    VerifyDiagnostic {
        stage: "diff".to_owned(),
        path: None,
        line: None,
        column: None,
        code: code.to_owned(),
        reason,
        hint: hint.map(ToOwned::to_owned),
    }
}

fn resolve_repo_layout(
    stage_cfg: &StageConfigOk,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<RepoLayout, ExitCode> {
    let loaded = &stage_cfg.loaded;
    let (code, stdout, stderr) =
        match run_git_str(&loaded.base_dir, &["rev-parse", "--show-toplevel"]) {
            Ok(v) => v,
            Err(err) => {
                diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
                return Err(ExitCode::RuntimeOrIpcError);
            }
        };
    if code != Some(0) {
        diagnostics.push(git_diff_diag(
            "NOT_A_GIT_REPOSITORY",
            format!(
                "config directory {} is not inside a git repository: {}",
                loaded.base_dir.display(),
                stderr.trim()
            ),
            Some("run `lean-bridge spec-guard` inside a git working tree"),
        ));
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    let git_root = PathBuf::from(stdout.trim());
    let canon_git_root = fs::canonicalize(&git_root).map_err(|e| {
        diagnostics.push(git_diff_diag(
            "GIT_ROOT_CANONICALIZE_FAILED",
            format!(
                "failed to canonicalize git root {}: {e}",
                git_root.display()
            ),
            None,
        ));
        ExitCode::RuntimeOrIpcError
    })?;

    let canon_base_dir = fs::canonicalize(&loaded.base_dir).map_err(|e| {
        diagnostics.push(git_diff_diag(
            "BASE_DIR_CANONICALIZE_FAILED",
            format!(
                "failed to canonicalize config directory {}: {e}",
                loaded.base_dir.display()
            ),
            None,
        ));
        ExitCode::ConfigOrSyntaxError
    })?;
    let project_rel = strip_prefix_rel(&canon_base_dir, &canon_git_root).ok_or_else(|| {
        diagnostics.push(git_diff_diag(
            "CONFIG_OUTSIDE_GIT_REPO",
            format!(
                "project directory {} escapes git repository root {}",
                canon_base_dir.display(),
                canon_git_root.display()
            ),
            None,
        ));
        ExitCode::ConfigOrSyntaxError
    })?;

    let canon_cfg = fs::canonicalize(&loaded.config_path).map_err(|e| {
        diagnostics.push(git_diff_diag(
            "CONFIG_CANONICALIZE_FAILED",
            format!(
                "failed to canonicalize config file {}: {e}",
                loaded.config_path.display()
            ),
            None,
        ));
        ExitCode::ConfigOrSyntaxError
    })?;
    let config_rel = strip_prefix_rel(&canon_cfg, &canon_git_root).ok_or_else(|| {
        diagnostics.push(git_diff_diag(
            "SYMLINK_ESCAPE",
            format!(
                "config file {} resolves outside git repository root",
                loaded.config_path.display()
            ),
            None,
        ));
        ExitCode::ConfigOrSyntaxError
    })?;

    let canon_ws = fs::canonicalize(&stage_cfg.cargo.workspace_root).map_err(|e| {
        diagnostics.push(git_diff_diag(
            "WORKSPACE_CANONICALIZE_FAILED",
            format!(
                "failed to canonicalize cargo workspace root {}: {e}",
                stage_cfg.cargo.workspace_root.display()
            ),
            None,
        ));
        ExitCode::ConfigOrSyntaxError
    })?;
    let ws_rel = strip_prefix_rel(&canon_ws, &canon_git_root).ok_or_else(|| {
        diagnostics.push(git_diff_diag(
            "SYMLINK_ESCAPE",
            format!(
                "cargo workspace root {} escapes git repository root",
                stage_cfg.cargo.workspace_root.display()
            ),
            None,
        ));
        ExitCode::ConfigOrSyntaxError
    })?;

    Ok(RepoLayout {
        git_root,
        canon_git_root,
        project_rel,
        ws_rel,
        config_rel,
    })
}

fn check_configured_symlinks(
    layout: &RepoLayout,
    loaded: &LoadedConfig,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<(), ExitCode> {
    for (label, path) in [
        ("config_path", &loaded.config_path),
        ("project.lean_dir", &loaded.resolved.lean_dir),
        ("target.cases_file", &loaded.resolved.cases_file),
        (
            "project.generated_tests_path",
            &loaded.resolved.generated_tests_path,
        ),
    ] {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            diagnostics.push(git_diff_diag(
                "SYMLINK_ESCAPE",
                format!(
                    "{label} ({}) is a symlink, which is disallowed across the trust boundary",
                    path.display()
                ),
                Some("replace symlinks on trust-boundary files and directories with regular files/directories"),
            ));
            return Err(ExitCode::ConfigOrSyntaxError);
        }
        let canon = fs::canonicalize(path).map_err(|e| {
            diagnostics.push(git_diff_diag(
                "SYMLINK_ESCAPE",
                format!(
                    "{label} ({}) cannot be resolved safely: {e}",
                    path.display()
                ),
                None,
            ));
            ExitCode::ConfigOrSyntaxError
        })?;
        if !canon.starts_with(&layout.canon_git_root) {
            diagnostics.push(git_diff_diag(
                "SYMLINK_ESCAPE",
                format!(
                    "{label} ({}) resolves to {}, outside git repository root",
                    path.display(),
                    canon.display()
                ),
                Some("keep Lean specifications, fixtures, and harnesses inside the repository"),
            ));
            return Err(ExitCode::ConfigOrSyntaxError);
        }
    }
    Ok(())
}

fn resolve_base_commit(
    git_root: &Path,
    base_ref: &str,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<String, ExitCode> {
    let target = format!("{base_ref}^{{commit}}");
    let (code, stdout, stderr) = match run_git_str(
        git_root,
        &["rev-parse", "--verify", "--end-of-options", &target],
    ) {
        Ok(v) => v,
        Err(err) => {
            diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
            return Err(ExitCode::RuntimeOrIpcError);
        }
    };
    if code != Some(0) {
        diagnostics.push(git_diff_diag(
            "INVALID_BASE_REF",
            format!("unable to resolve base ref '{base_ref}': {}", stderr.trim()),
            Some("ensure `--base-ref` exists locally (in CI set `fetch-depth: 0` on checkout)"),
        ));
        return Err(ExitCode::ConfigOrSyntaxError);
    }
    let oid = stdout.trim().to_owned();
    if !is_hex_oid(&oid) {
        diagnostics.push(git_diff_diag(
            "INVALID_BASE_REF",
            format!("unexpected commit OID returned for '{base_ref}': '{oid}'"),
            None,
        ));
        return Err(ExitCode::ConfigOrSyntaxError);
    }
    Ok(oid)
}

fn resolve_merge_base(
    git_root: &Path,
    base_commit: &str,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<String, ExitCode> {
    let (code, stdout, stderr) = match run_git_str(git_root, &["merge-base", base_commit, "HEAD"]) {
        Ok(v) => v,
        Err(err) => {
            diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
            return Err(ExitCode::RuntimeOrIpcError);
        }
    };
    if code != Some(0) {
        diagnostics.push(git_diff_diag(
            "GIT_MERGE_BASE_FAILED",
            format!(
                "failed to compute merge-base between '{base_commit}' and HEAD: {}",
                stderr.trim()
            ),
            Some("ensure repository has full git history (`fetch-depth: 0`)"),
        ));
        return Err(ExitCode::ConfigOrSyntaxError);
    }
    let oid = stdout.trim().to_owned();
    if !is_hex_oid(&oid) {
        diagnostics.push(git_diff_diag(
            "GIT_MERGE_BASE_FAILED",
            format!("unexpected merge-base OID returned: '{oid}'"),
            None,
        ));
        return Err(ExitCode::RuntimeOrIpcError);
    }
    Ok(oid)
}

fn is_hex_oid(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn load_base_configs_if_present(
    git_root: &Path,
    merge_base: &str,
    config_rel: &str,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<Vec<Config>, ExitCode> {
    let spec = format!("{merge_base}:{config_rel}");
    let (exists_code, _, exists_err) = match run_git_str(git_root, &["cat-file", "-e", &spec]) {
        Ok(v) => v,
        Err(err) => {
            diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
            return Err(ExitCode::RuntimeOrIpcError);
        }
    };
    if exists_code != Some(0) {
        let _ = exists_err;
        return Ok(Vec::new());
    }

    let (show_code, content, show_err) = match run_git_str(git_root, &["show", &spec]) {
        Ok(v) => v,
        Err(err) => {
            diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
            return Err(ExitCode::RuntimeOrIpcError);
        }
    };
    if show_code != Some(0) {
        diagnostics.push(git_diff_diag(
            "INVALID_BASE_CONFIG",
            format!("failed to read base config '{spec}': {}", show_err.trim()),
            None,
        ));
        return Err(ExitCode::ConfigOrSyntaxError);
    }

    match parse_config_set(&content, Path::new(&spec)) {
        Ok(configs) => Ok(configs),
        Err(err) => {
            diagnostics.push(git_diff_diag(
                "INVALID_BASE_CONFIG",
                format!("base config '{spec}' failed validation: {err}"),
                None,
            ));
            Err(ExitCode::ConfigOrSyntaxError)
        }
    }
}

fn strip_prefix_rel(path: &Path, base: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_str()?.to_owned()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn join_repo_rel(base_rel: &str, sub_rel: &str) -> Result<String, String> {
    let mut parts: Vec<String> = base_rel
        .split('/')
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    for comp in Path::new(sub_rel).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 path component in '{sub_rel}'"))?;
                parts.push(s.to_owned());
            }
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(format!(
                        "relative path '{sub_rel}' from '{base_rel}' escapes git repository root"
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("non-relative path '{sub_rel}' is disallowed"));
            }
        }
    }
    Ok(parts.join("/"))
}

fn build_authority_matcher<'a>(
    layout: &RepoLayout,
    stage_cfg: &StageConfigOk,
    configs: impl IntoIterator<Item = &'a Config>,
) -> Result<AuthorityMatcher, ExitCode> {
    let mut m = AuthorityMatcher::default();

    // Config file itself
    m.add_prot_exact(layout.config_rel.clone());
    m.extra_untracked_scan_roots.push(layout.config_rel.clone());

    // Governance files at repository root (protect both dir symlinks and files inside)
    m.add_gov_dir(".github/workflows");
    m.add_gov_exact(".github");
    m.add_gov_exact(".github/codeowners");
    m.add_gov_exact("codeowners");
    m.add_gov_exact("docs/codeowners");
    m.extra_untracked_scan_roots.extend([
        ".github/workflows".to_owned(),
        ".github/CODEOWNERS".to_owned(),
        "CODEOWNERS".to_owned(),
        "docs/CODEOWNERS".to_owned(),
    ]);

    // Cargo / toolchain / build script TCB files
    if let Ok(manifest_rel) = join_repo_rel(
        &layout.project_rel,
        &stage_cfg.loaded.config.project.rust_manifest,
    ) {
        if let Some(parent) = manifest_rel.rsplit_once('/').map(|(p, _)| p.to_owned()) {
            let build_rs = if parent.is_empty() {
                "build.rs".to_owned()
            } else {
                format!("{parent}/build.rs")
            };
            m.add_tcb_exact(build_rs.clone());
            m.extra_untracked_scan_roots.push(build_rs);
        }
        m.add_tcb_exact(manifest_rel);
    }

    for root in [&layout.project_rel, &layout.ws_rel] {
        for name in ["Cargo.toml", "Cargo.lock", "build.rs"] {
            if let Ok(rel) = join_repo_rel(root, name) {
                m.add_tcb_exact(rel.clone());
                m.extra_untracked_scan_roots.push(rel);
            }
        }
        if let Ok(target_dir) = join_repo_rel(root, "target") {
            m.untracked_exclude_prefixes
                .push(ensure_trailing_slash(&target_dir));
        }
    }

    // Protect `.cargo/**` and `rust-toolchain*` in project dir and every ancestor up to repo root
    for dir in ancestor_rel_dirs(&layout.project_rel, &layout.ws_rel) {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            if let Ok(rel) = join_repo_rel(&dir, name) {
                m.add_tcb_exact(rel.clone());
                m.extra_untracked_scan_roots.push(rel);
            }
        }
        if let Ok(cargo_dir) = join_repo_rel(&dir, ".cargo") {
            m.add_tcb_dir(cargo_dir.clone());
            m.extra_untracked_scan_roots.push(cargo_dir);
        }
    }

    // Include base paths so a config edit cannot redirect protection away from old files.
    for cfg in configs {
        for rel in expected_managed_rel_paths_from_config(cfg, &cfg.target.id) {
            if let Ok(repo_rel) = join_repo_rel(&layout.project_rel, &rel) {
                m.generated_exact.insert(repo_rel.clone());
                m.extra_untracked_scan_roots.push(repo_rel);
            }
        }
        if let Ok(cases_rel) = join_repo_rel(&layout.project_rel, &cfg.target.cases_file) {
            m.cases_exact_ci.insert(cases_rel.to_ascii_lowercase());
            m.add_prot_exact(cases_rel.clone());
            m.extra_untracked_scan_roots.push(cases_rel);
        }
        if let Ok(lean_dir_rel) = join_repo_rel(&layout.project_rel, &cfg.project.lean_dir) {
            let proofs_rel = join_repo_rel(&lean_dir_rel, "Proofs").unwrap_or_default();
            let models_rel = join_repo_rel(&lean_dir_rel, "Models").unwrap_or_default();
            let gen_rel = join_repo_rel(&lean_dir_rel, "Generated").unwrap_or_default();
            let lake_rel = join_repo_rel(&lean_dir_rel, ".lake").unwrap_or_default();
            m.proofs_prefixes.push(ensure_trailing_slash(&proofs_rel));
            m.models_prefixes_ci
                .push(ensure_trailing_slash(&models_rel.to_ascii_lowercase()));
            m.untracked_exclude_prefixes
                .push(ensure_trailing_slash(&lake_rel));

            // Protect directory symlink names (without trailing slash) for Lean subtrees
            m.add_prot_exact(lean_dir_rel.clone());
            m.add_prot_exact(models_rel.clone());
            m.add_prot_exact(proofs_rel.clone());
            m.add_prot_exact(gen_rel.clone());

            // Always protect Lean Models + toolchain/Lake files explicitly (including when `lean_dir = "."`).
            m.protected_prefixes_ci
                .push(ensure_trailing_slash(&models_rel.to_ascii_lowercase()));
            for lf in [
                "lean-toolchain",
                "lakefile.toml",
                "lakefile.lean",
                "lake-manifest.json",
            ] {
                if let Ok(rel) = join_repo_rel(&lean_dir_rel, lf) {
                    m.add_prot_exact(rel.clone());
                    m.extra_untracked_scan_roots.push(rel);
                }
            }

            if !lean_dir_rel.is_empty() && lean_dir_rel != layout.project_rel {
                m.dedicated_lean_dirs_rel.push(lean_dir_rel.clone());
                m.dedicated_lean_prefixes_ci
                    .push(ensure_trailing_slash(&lean_dir_rel.to_ascii_lowercase()));
            } else {
                m.lean_root_dirs_ci
                    .push(ensure_trailing_slash(&lean_dir_rel.to_ascii_lowercase()));
                m.extra_untracked_scan_roots
                    .extend([models_rel, gen_rel, proofs_rel]);
            }
        }
    }

    dedup_vec(&mut m.proofs_prefixes);
    dedup_vec(&mut m.models_prefixes_ci);
    dedup_vec(&mut m.dedicated_lean_prefixes_ci);
    dedup_vec(&mut m.lean_root_dirs_ci);
    dedup_vec(&mut m.protected_prefixes_ci);
    dedup_vec(&mut m.tcb_prefixes_ci);
    dedup_vec(&mut m.governance_prefixes_ci);
    dedup_vec(&mut m.untracked_exclude_prefixes);
    dedup_vec(&mut m.extra_untracked_scan_roots);
    dedup_vec(&mut m.dedicated_lean_dirs_rel);

    Ok(m)
}

fn ancestor_rel_dirs(project_rel: &str, ws_rel: &str) -> Vec<String> {
    let mut dirs = BTreeSet::new();
    for start in [project_rel, ws_rel] {
        dirs.insert(String::new());
        let mut cur = start.to_owned();
        loop {
            dirs.insert(cur.clone());
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent.to_owned(),
                None => break,
            }
        }
    }
    dirs.into_iter().collect()
}

fn ensure_trailing_slash(p: &str) -> String {
    if p.is_empty() || p.ends_with('/') {
        p.to_owned()
    } else {
        format!("{p}/")
    }
}

fn dedup_vec(v: &mut Vec<String>) {
    let set: BTreeSet<String> = v.drain(..).collect();
    v.extend(set);
}

fn normalize_repo_rel_from_git(raw: &str) -> Option<String> {
    let normalized = normalize_source_rel_path(raw).ok()?;
    Some(normalized)
}

impl AuthorityMatcher {
    fn is_within_any_lean_scope(&self, path: &str) -> bool {
        let low = path.to_ascii_lowercase();
        self.dedicated_lean_prefixes_ci
            .iter()
            .any(|p| !p.is_empty() && low.starts_with(p.as_str()))
            || self.generated_exact.contains(path)
            || self
                .proofs_prefixes
                .iter()
                .any(|p| path.starts_with(p.as_str()))
            || self
                .models_prefixes_ci
                .iter()
                .any(|p| !p.is_empty() && low.starts_with(p.as_str()))
            || (low.ends_with(".lean")
                && self
                    .lean_root_dirs_ci
                    .iter()
                    .any(|p| p.is_empty() || low.starts_with(p.as_str())))
    }

    fn requires_no_symlink_check(&self, path: &str) -> bool {
        let (is_gov, is_tcb) = self.is_governance_or_tcb(path);
        is_gov
            || is_tcb
            || self.is_within_any_lean_scope(path)
            || self.classify(path).0 == ChangeAuthority::ProtectedSpec
    }

    fn classify(&self, path: &str) -> (ChangeAuthority, String) {
        let low = path.to_ascii_lowercase();
        if self.protected_exact_ci.contains(&low)
            || self
                .protected_prefixes_ci
                .iter()
                .any(|p| !p.is_empty() && low.starts_with(p.as_str()))
        {
            return (
                ChangeAuthority::ProtectedSpec,
                "protected specification, fixture, build TCB, or CI governance file".to_owned(),
            );
        }

        if self.generated_exact.contains(path) {
            return (
                ChangeAuthority::GeneratedManaged,
                "tool-managed generated artifact (validated by drift gate)".to_owned(),
            );
        }

        if self
            .proofs_prefixes
            .iter()
            .any(|p| path.starts_with(p.as_str()))
            && path.ends_with(".lean")
        {
            return (
                ChangeAuthority::ProofRequiresAudit,
                "Lean proof artifact (AI-editable with mandatory proof/axiom audit)".to_owned(),
            );
        }

        let in_dedicated_lean_dir = self
            .dedicated_lean_prefixes_ci
            .iter()
            .any(|p| !p.is_empty() && low.starts_with(p.as_str()));
        let in_root_lean_subdir_or_file = !self.lean_root_dirs_ci.is_empty()
            && self.lean_root_dirs_ci.iter().any(|root_p| {
                (root_p.is_empty() || low.starts_with(root_p.as_str()))
                    && (low.ends_with(".lean")
                        || low.strip_prefix(root_p.as_str()).is_some_and(|rest| {
                            rest.starts_with("generated/")
                                || rest.starts_with("proofs/")
                                || rest.starts_with("models/")
                        }))
            });

        if in_dedicated_lean_dir || in_root_lean_subdir_or_file {
            return (
                ChangeAuthority::ProtectedSpec,
                "file under Lean specification directory requires human approval".to_owned(),
            );
        }

        (
            ChangeAuthority::AiEditable,
            "Rust implementation or documentation outside specification boundary".to_owned(),
        )
    }

    fn is_cases_file(&self, path: &str) -> bool {
        self.cases_exact_ci.contains(&path.to_ascii_lowercase())
    }

    fn is_governance_or_tcb(&self, path: &str) -> (bool, bool) {
        let low = path.to_ascii_lowercase();
        let is_gov = self.governance_exact_ci.contains(&low)
            || self
                .governance_prefixes_ci
                .iter()
                .any(|p| !p.is_empty() && low.starts_with(p.as_str()));
        let is_tcb = self.tcb_exact_ci.contains(&low)
            || self
                .tcb_prefixes_ci
                .iter()
                .any(|p| !p.is_empty() && low.starts_with(p.as_str()));
        (is_gov, is_tcb)
    }

    fn is_model_lean_file(&self, path: &str) -> bool {
        let low = path.to_ascii_lowercase();
        low.ends_with(".lean")
            && self
                .models_prefixes_ci
                .iter()
                .any(|p| !p.is_empty() && low.starts_with(p.as_str()))
    }

    fn is_proof_lean_file(&self, path: &str) -> bool {
        path.ends_with(".lean")
            && self
                .proofs_prefixes
                .iter()
                .any(|p| path.starts_with(p.as_str()))
    }

    fn is_other_protected_lean_file(&self, path: &str) -> bool {
        let low = path.to_ascii_lowercase();
        low.ends_with(".lean")
            && !self.is_model_lean_file(path)
            && !self.is_proof_lean_file(path)
            && !self.generated_exact.contains(path)
            && self.is_within_any_lean_scope(path)
    }
}

fn collect_changed_files(
    layout: &RepoLayout,
    matcher: &AuthorityMatcher,
    merge_base: &str,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<BTreeMap<String, String>, ExitCode> {
    let mut changes: BTreeMap<String, String> = BTreeMap::new();

    // 1. Tracked staged + unstaged diff vs merge-base
    let diff_args = [
        OsStr::new("diff"),
        OsStr::new("--no-ext-diff"),
        OsStr::new("--no-textconv"),
        OsStr::new("--no-color"),
        OsStr::new("--no-renames"),
        OsStr::new("-z"),
        OsStr::new("--name-status"),
        OsStr::new(merge_base),
        OsStr::new("--"),
    ];
    let (code, stdout, stderr) = match run_git_raw(&layout.git_root, &diff_args) {
        Ok(v) => v,
        Err(err) => {
            diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
            return Err(ExitCode::RuntimeOrIpcError);
        }
    };
    if code != Some(0) {
        diagnostics.push(git_diff_diag(
            "GIT_DIFF_FAILED",
            format!("`git diff` failed: {}", stderr.trim()),
            None,
        ));
        return Err(ExitCode::RuntimeOrIpcError);
    }
    parse_diff_name_status_z(&stdout, &mut changes).map_err(|reason| {
        diagnostics.push(git_diff_diag("GIT_DIFF_PARSE_ERROR", reason, None));
        ExitCode::RuntimeOrIpcError
    })?;

    // 2. Standard untracked non-ignored files
    let std_untracked_args = [
        OsStr::new("ls-files"),
        OsStr::new("--others"),
        OsStr::new("--exclude-standard"),
        OsStr::new("-z"),
    ];
    let (u_code, u_stdout, u_stderr) = match run_git_raw(&layout.git_root, &std_untracked_args) {
        Ok(v) => v,
        Err(err) => {
            diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
            return Err(ExitCode::RuntimeOrIpcError);
        }
    };
    if u_code != Some(0) {
        diagnostics.push(git_diff_diag(
            "GIT_LS_FILES_FAILED",
            format!("`git ls-files` failed: {}", u_stderr.trim()),
            None,
        ));
        return Err(ExitCode::RuntimeOrIpcError);
    }
    record_untracked_z(&u_stdout, matcher, &mut changes).map_err(|reason| {
        diagnostics.push(git_diff_diag("GIT_LS_FILES_PARSE_ERROR", reason, None));
        ExitCode::RuntimeOrIpcError
    })?;

    // 3. `.gitignore`-bypass-proof scan inside Lean dirs + protected roots (WITHOUT `--exclude-standard`)
    let mut pathspecs: Vec<String> = Vec::new();
    for lean_dir in &matcher.dedicated_lean_dirs_rel {
        pathspecs.push(lean_dir.clone());
        pathspecs.push(format!(":(exclude){lean_dir}/.lake"));
    }
    if !matcher.lean_root_dirs_ci.is_empty() {
        pathspecs.push(":(glob)**/*.lean".to_owned());
        pathspecs.push(":(exclude).lake".to_owned());
        pathspecs.push(":(exclude)**/.lake".to_owned());
    }
    for root in &matcher.extra_untracked_scan_roots {
        if !root.is_empty() {
            pathspecs.push(root.clone());
        }
    }
    if !pathspecs.is_empty() {
        let mut owned_args = vec![
            "ls-files".to_owned(),
            "--others".to_owned(),
            "-z".to_owned(),
            "--".to_owned(),
        ];
        owned_args.extend(pathspecs);
        let os_args: Vec<&OsStr> = owned_args.iter().map(|s| OsStr::new(s.as_str())).collect();
        let (ig_code, ig_stdout, ig_stderr) = match run_git_raw(&layout.git_root, &os_args) {
            Ok(v) => v,
            Err(err) => {
                diagnostics.push(git_diff_diag("GIT_SPAWN_FAILED", err, None));
                return Err(ExitCode::RuntimeOrIpcError);
            }
        };
        if ig_code != Some(0) {
            diagnostics.push(git_diff_diag(
                "GIT_LS_FILES_FAILED",
                format!(
                    "`git ls-files` (unignored scan) failed: {}",
                    ig_stderr.trim()
                ),
                None,
            ));
            return Err(ExitCode::RuntimeOrIpcError);
        }
        record_untracked_z(&ig_stdout, matcher, &mut changes).map_err(|reason| {
            diagnostics.push(git_diff_diag("GIT_LS_FILES_PARSE_ERROR", reason, None));
            ExitCode::RuntimeOrIpcError
        })?;
    }

    Ok(changes)
}

fn parse_diff_name_status_z(
    bytes: &[u8],
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let mut parts = bytes.split(|b| *b == 0);
    while let Some(status_bytes) = parts.next() {
        if status_bytes.is_empty() {
            continue;
        }
        let status = std::str::from_utf8(status_bytes)
            .map_err(|_| "non-UTF-8 git status token in diff output".to_owned())?;
        let path_bytes = parts
            .next()
            .ok_or_else(|| format!("missing path after git status '{status}'"))?;
        let raw_path = std::str::from_utf8(path_bytes)
            .map_err(|_| "non-UTF-8 path in git diff output".to_owned())?;
        if status.starts_with('R') || status.starts_with('C') {
            return Err(format!(
                "unexpected rename/copy status '{status}' with --no-renames enabled"
            ));
        }
        let norm = normalize_repo_rel_from_git(raw_path)
            .ok_or_else(|| format!("unsafe or invalid git path '{raw_path}'"))?;
        out.insert(norm, status.to_owned());
    }
    Ok(())
}

fn record_untracked_z(
    bytes: &[u8],
    matcher: &AuthorityMatcher,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    for raw_bytes in bytes.split(|b| *b == 0) {
        if raw_bytes.is_empty() {
            continue;
        }
        let raw_path = std::str::from_utf8(raw_bytes)
            .map_err(|_| "non-UTF-8 path in git ls-files output".to_owned())?;
        let norm = normalize_repo_rel_from_git(raw_path)
            .ok_or_else(|| format!("unsafe or invalid untracked path '{raw_path}'"))?;
        let low = norm.to_ascii_lowercase();
        if matcher
            .untracked_exclude_prefixes
            .iter()
            .any(|p| low.starts_with(&p.to_ascii_lowercase()))
        {
            continue;
        }
        out.entry(norm).or_insert_with(|| "?".to_owned());
    }
    Ok(())
}

fn verify_repo_file_not_symlink(git_root: &Path, rel_path: &str) -> Result<(), String> {
    let full = git_root.join(rel_path);
    let Ok(meta) = fs::symlink_metadata(&full) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "'{rel_path}' is a symlink, which is disallowed under Lean, TCB, or governance paths"
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_weakening_signals(
    layout: &RepoLayout,
    matcher: &AuthorityMatcher,
    merge_base: &str,
    changed_map: &BTreeMap<String, String>,
    loaded: &LoadedConfig,
    base_config: Option<&Config>,
    signals: &mut Vec<WeakeningSignal>,
    diagnostics: &mut Vec<VerifyDiagnostic>,
) -> Result<bool, ExitCode> {
    let mut has_initializer_violation = false;

    for (path, status) in changed_map {
        let is_deleted = status == "D";

        if matcher.is_cases_file(path)
            && (is_deleted || cases_diff_has_removed_lines(layout, merge_base, path))
        {
            signals.push(WeakeningSignal {
                code: "FIXTURE_REMOVED_OR_EDITED".to_owned(),
                path: path.clone(),
                line: None,
                detail: "regression fixture file was deleted or existing fixture lines were removed/edited".to_owned(),
            });
        }

        let (is_gov, is_tcb) = matcher.is_governance_or_tcb(path);
        if is_gov {
            signals.push(WeakeningSignal {
                code: "GOVERNANCE_FILE_MODIFIED".to_owned(),
                path: path.clone(),
                line: None,
                detail: "workflow or CODEOWNERS governance file modified".to_owned(),
            });
        }
        if is_tcb {
            signals.push(WeakeningSignal {
                code: "BUILD_TCB_MODIFIED".to_owned(),
                path: path.clone(),
                line: None,
                detail: "Cargo manifest, lockfile, build script, or toolchain TCB file modified"
                    .to_owned(),
            });
        }

        if path.eq_ignore_ascii_case(&layout.config_rel) {
            if let Some(old_cfg) = base_config {
                collect_config_weakening_signals(path, old_cfg, &loaded.config, signals);
            }
        }

        if is_deleted {
            continue;
        }

        let is_model = matcher.is_model_lean_file(path);
        let is_proof = matcher.is_proof_lean_file(path);
        let is_other_lean = matcher.is_other_protected_lean_file(path);
        if is_model || is_proof || is_other_lean {
            let full = layout.git_root.join(path);
            let meta = fs::symlink_metadata(&full).map_err(|e| {
                diagnostics.push(VerifyDiagnostic {
                    stage: "diff".to_owned(),
                    path: Some(path.clone()),
                    line: None,
                    column: None,
                    code: "LEAN_FILE_READ_ERROR".to_owned(),
                    reason: format!("failed to stat Lean file '{path}': {e}"),
                    hint: None,
                });
                ExitCode::RuntimeOrIpcError
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            let raw = fs::read_to_string(&full).map_err(|e| {
                diagnostics.push(VerifyDiagnostic {
                    stage: "diff".to_owned(),
                    path: Some(path.clone()),
                    line: None,
                    column: None,
                    code: "LEAN_FILE_READ_ERROR".to_owned(),
                    reason: format!("failed to read Lean file '{path}' as UTF-8: {e}"),
                    hint: Some("ensure all Lean files are valid UTF-8 regular files".to_owned()),
                });
                if e.kind() == std::io::ErrorKind::InvalidData {
                    ExitCode::ConfigOrSyntaxError
                } else {
                    ExitCode::RuntimeOrIpcError
                }
            })?;
            let cleaned = strip_lean_comments_and_strings(&raw);
            if is_model || is_other_lean {
                detect_tautological_defs(path, &cleaned, signals);
            }
            if detect_unsound_lean_tokens(path, &cleaned, signals) {
                has_initializer_violation = true;
            }
        }
    }

    Ok(has_initializer_violation)
}

fn cases_diff_has_removed_lines(layout: &RepoLayout, merge_base: &str, rel_path: &str) -> bool {
    let args = [
        "-c",
        "diff.noprefix=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-U0",
        merge_base,
        "--",
        rel_path,
    ];
    let Ok((Some(0), stdout, _)) = run_git_str(&layout.git_root, &args) else {
        return true; // fail closed if diff cannot be inspected
    };
    let mut in_hunk = false;
    for line in stdout.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if let Some(rest) = line.strip_prefix('-') {
            if !rest.trim().is_empty() {
                return true;
            }
        }
    }
    false
}

fn collect_config_weakening_signals(
    path: &str,
    old_cfg: &Config,
    new_cfg: &Config,
    signals: &mut Vec<WeakeningSignal>,
) {
    if new_cfg.verification.proptest_cases < old_cfg.verification.proptest_cases {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.proptest_cases decreased from {} to {}",
                old_cfg.verification.proptest_cases, new_cfg.verification.proptest_cases
            ),
        });
    }
    if new_cfg.verification.max_rejects < old_cfg.verification.max_rejects {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.max_rejects decreased from {} to {}",
                old_cfg.verification.max_rejects, new_cfg.verification.max_rejects
            ),
        });
    }

    for (key, old_range) in &old_cfg.generation.ranges {
        match new_cfg.generation.ranges.get(key) {
            None => signals.push(WeakeningSignal {
                code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
                path: path.to_owned(),
                line: None,
                detail: format!("generation.ranges.{key} was removed"),
            }),
            Some(new_range) if new_range.min > old_range.min || new_range.max < old_range.max => {
                signals.push(WeakeningSignal {
                    code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
                    path: path.to_owned(),
                    line: None,
                    detail: format!(
                        "generation.ranges.{key} narrowed from [{}, {}] to [{}, {}]",
                        old_range.min, old_range.max, new_range.min, new_range.max
                    ),
                });
            }
            _ => {}
        }
    }
    for (key, new_range) in &new_cfg.generation.ranges {
        if !old_cfg.generation.ranges.contains_key(key) {
            signals.push(WeakeningSignal {
                code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
                path: path.to_owned(),
                line: None,
                detail: format!(
                    "generation.ranges.{key} newly added ([{}, {}]), restricting previously unbounded range",
                    new_range.min, new_range.max
                ),
            });
        }
    }

    for (field, old_v, new_v) in [
        (
            "project.rust_manifest",
            old_cfg.project.rust_manifest.as_str(),
            new_cfg.project.rust_manifest.as_str(),
        ),
        (
            "project.lean_dir",
            old_cfg.project.lean_dir.as_str(),
            new_cfg.project.lean_dir.as_str(),
        ),
        (
            "project.generated_tests_path",
            old_cfg.project.generated_tests_path.as_str(),
            new_cfg.project.generated_tests_path.as_str(),
        ),
        (
            "target.id",
            old_cfg.target.id.as_str(),
            new_cfg.target.id.as_str(),
        ),
        (
            "target.cases_file",
            old_cfg.target.cases_file.as_str(),
            new_cfg.target.cases_file.as_str(),
        ),
        (
            "target.source",
            old_cfg.target.source.as_str(),
            new_cfg.target.source.as_str(),
        ),
        (
            "target.module",
            old_cfg.target.module.as_str(),
            new_cfg.target.module.as_str(),
        ),
        (
            "target.transition",
            old_cfg.target.transition.as_str(),
            new_cfg.target.transition.as_str(),
        ),
    ] {
        if old_v != new_v {
            signals.push(WeakeningSignal {
                code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
                path: path.to_owned(),
                line: None,
                detail: format!("{field} changed from '{old_v}' to '{new_v}'"),
            });
        }
    }
    if new_cfg.verification.seed != old_cfg.verification.seed {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.seed changed from {} to {}",
                old_cfg.verification.seed, new_cfg.verification.seed
            ),
        });
    }
    if new_cfg.verification.oracle_timeout_ms < old_cfg.verification.oracle_timeout_ms {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.oracle_timeout_ms decreased from {} to {}",
                old_cfg.verification.oracle_timeout_ms, new_cfg.verification.oracle_timeout_ms
            ),
        });
    }
    if new_cfg.verification.test_timeout_ms < old_cfg.verification.test_timeout_ms {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.test_timeout_ms decreased from {} to {}",
                old_cfg.verification.test_timeout_ms, new_cfg.verification.test_timeout_ms
            ),
        });
    }
    let mode_rank = |m: lean_bridge_runtime::coverage::VerificationMode| match m {
        lean_bridge_runtime::coverage::VerificationMode::Random => 0u8,
        lean_bridge_runtime::coverage::VerificationMode::Auto => 1u8,
        lean_bridge_runtime::coverage::VerificationMode::Exhaustive => 2u8,
    };
    if mode_rank(new_cfg.verification.mode) < mode_rank(old_cfg.verification.mode) {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.mode weakened from '{}' to '{}'",
                old_cfg.verification.mode, new_cfg.verification.mode
            ),
        });
    }
    if new_cfg.verification.exhaustive_threshold < old_cfg.verification.exhaustive_threshold {
        signals.push(WeakeningSignal {
            code: "CONFIG_VERIFICATION_WEAKENED".to_owned(),
            path: path.to_owned(),
            line: None,
            detail: format!(
                "verification.exhaustive_threshold decreased from {} to {}",
                old_cfg.verification.exhaustive_threshold,
                new_cfg.verification.exhaustive_threshold
            ),
        });
    }
}

/// Strips `--` line comments, nested `/- ... -/` block comments, `"..."` strings,
/// `r#+"..."#+` raw strings, and `'...'` character literals while preserving `\n`.
fn strip_lean_comments_and_strings(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
    let mut in_string = false;
    let mut escaped = false;
    let mut raw_hashes = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
                out.push('\n');
            } else {
                out.push(' ');
            }
            i += 1;
            continue;
        }

        if block_depth > 0 {
            if ch == '/' && next == Some('-') {
                block_depth += 1;
                out.push_str("  ");
                i += 2;
                continue;
            }
            if ch == '-' && next == Some('/') {
                block_depth -= 1;
                out.push_str("  ");
                i += 2;
                continue;
            }
            out.push(if ch == '\n' { '\n' } else { ' ' });
            i += 1;
            continue;
        }

        if raw_hashes > 0 {
            if ch == '"' && (1..=raw_hashes).all(|k| chars.get(i + k) == Some(&'#')) {
                for _ in 0..=raw_hashes {
                    out.push(' ');
                }
                i += 1 + raw_hashes;
                raw_hashes = 0;
                continue;
            }
            out.push(if ch == '\n' { '\n' } else { ' ' });
            i += 1;
            continue;
        }

        if in_string {
            if escaped {
                escaped = false;
                out.push(if ch == '\n' { '\n' } else { ' ' });
                i += 1;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                out.push(' ');
                i += 1;
                continue;
            }
            if ch == '"' {
                in_string = false;
                out.push(' ');
                i += 1;
                continue;
            }
            out.push(if ch == '\n' { '\n' } else { ' ' });
            i += 1;
            continue;
        }

        if ch == '-' && next == Some('-') {
            in_line_comment = true;
            out.push_str("  ");
            i += 2;
            continue;
        }
        if ch == '/' && next == Some('-') {
            block_depth = 1;
            out.push_str("  ");
            i += 2;
            continue;
        }
        let prev_is_ident = i > 0 && is_ident_continue(chars[i - 1]);
        if ch == 'r' && !prev_is_ident && next == Some('#') {
            let mut hashes = 0usize;
            while chars.get(i + 1 + hashes) == Some(&'#') {
                hashes += 1;
            }
            if hashes >= 1 && chars.get(i + 1 + hashes) == Some(&'"') {
                raw_hashes = hashes;
                for _ in 0..(2 + hashes) {
                    out.push(' ');
                }
                i += 2 + hashes;
                continue;
            }
        }
        if ch == '\'' && !prev_is_ident {
            if let Some(end_idx) = match_lean_char_literal_end(&chars, i) {
                for _ in i..=end_idx {
                    out.push(' ');
                }
                i = end_idx + 1;
                continue;
            }
        }
        if ch == '"' {
            in_string = true;
            out.push(' ');
            i += 1;
            continue;
        }

        out.push(ch);
        i += 1;
    }

    out
}

fn match_lean_char_literal_end(chars: &[char], start: usize) -> Option<usize> {
    let next = *chars.get(start + 1)?;
    if next == '\n' {
        return None;
    }
    if next == '\\' {
        // Scan short escape sequence up to closing `'` on the same line (e.g. `\'`, `\"`, `\x41`, `\u{22}`)
        let limit = (start + 12).min(chars.len());
        let mut j = start + 3;
        while j < limit {
            let c = chars[j - 1];
            if c == '\n' {
                return None;
            }
            if chars[j] == '\'' {
                return Some(j);
            }
            j += 1;
        }
        return None;
    }
    if next != '\'' && chars.get(start + 2) == Some(&'\'') {
        return Some(start + 2);
    }
    None
}

#[derive(Debug, Clone)]
struct LeanTok {
    text: String,
    line: usize,
}

fn tokenize_lean_with_lines(cleaned: &str) -> Vec<LeanTok> {
    let mut toks = Vec::new();
    for (idx, line_str) in cleaned.lines().enumerate() {
        let line_no = idx + 1;
        let chars: Vec<char> = line_str.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if c.is_whitespace() {
                i += 1;
                continue;
            }
            if c == '«' {
                let start = i;
                i += 1;
                while i < chars.len() && chars[i] != '»' {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '»' {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                toks.push(LeanTok {
                    text,
                    line: line_no,
                });
                continue;
            }
            if is_ident_start(c) {
                let start = i;
                i += 1;
                while i < chars.len() && is_ident_continue(chars[i]) {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                toks.push(LeanTok {
                    text,
                    line: line_no,
                });
                continue;
            }
            if c == ':' && chars.get(i + 1) == Some(&'=') {
                toks.push(LeanTok {
                    text: ":=".to_owned(),
                    line: line_no,
                });
                i += 2;
                continue;
            }
            if c == '=' && chars.get(i + 1) == Some(&'>') {
                toks.push(LeanTok {
                    text: "=>".to_owned(),
                    line: line_no,
                });
                i += 2;
                continue;
            }
            if c == '@' && chars.get(i + 1) == Some(&'[') {
                toks.push(LeanTok {
                    text: "@[".to_owned(),
                    line: line_no,
                });
                i += 2;
                continue;
            }
            toks.push(LeanTok {
                text: c.to_string(),
                line: line_no,
            });
            i += 1;
        }
    }
    toks
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '\'' | '?')
}

fn is_lean_top_decl_tok(tok: &str) -> bool {
    matches!(
        tok,
        "def"
            | "theorem"
            | "lemma"
            | "example"
            | "structure"
            | "inductive"
            | "class"
            | "instance"
            | "abbrev"
            | "opaque"
            | "axiom"
            | "partial"
            | "unsafe"
            | "noncomputable"
            | "private"
            | "protected"
            | "namespace"
            | "section"
            | "end"
            | "open"
            | "import"
            | "variable"
            | "universe"
            | "initialize"
            | "builtin_initialize"
            | "@["
    )
}

fn detect_tautological_defs(path: &str, cleaned: &str, signals: &mut Vec<WeakeningSignal>) {
    let toks = tokenize_lean_with_lines(cleaned);
    let mut i = 0usize;
    while i + 1 < toks.len() {
        let kw = toks[i].text.as_str();
        if kw != "def" && kw != "abbrev" {
            i += 1;
            continue;
        }
        let name = toks[i + 1].text.as_str();
        let def_kind = if name == "inv" || name.ends_with(".inv") {
            Some(("TAUTOLOGICAL_INV", "inv"))
        } else if name == "post" || name.ends_with(".post") {
            Some(("TAUTOLOGICAL_POST", "post"))
        } else {
            None
        };
        let Some((code, label)) = def_kind else {
            i += 1;
            continue;
        };
        let def_line = toks[i].line;
        let mut end = i + 2;
        while end < toks.len() && !is_lean_top_decl_tok(&toks[end].text) {
            end += 1;
        }
        let decl_slice = &toks[i + 2..end];
        if decl_slice_is_tautological(decl_slice) {
            signals.push(WeakeningSignal {
                code: code.to_owned(),
                path: path.to_owned(),
                line: Some(def_line),
                detail: format!("definition `{label}` trivially evaluates to `true`"),
            });
        }
        i = end;
    }
}

fn decl_slice_is_tautological(slice: &[LeanTok]) -> bool {
    let texts: Vec<&str> = slice.iter().map(|t| t.text.as_str()).collect();
    if let Some(assign_pos) = texts.iter().position(|t| *t == ":=") {
        return body_tokens_are_true(&texts[assign_pos + 1..]);
    }
    if let Some(bar_pos) = texts.iter().position(|t| *t == "|") {
        return match_arms_are_all_true(&texts[bar_pos..]);
    }
    false
}

fn strip_outer_parens<'a>(mut toks: &'a [&'a str]) -> &'a [&'a str] {
    while toks.len() >= 2 && toks.first() == Some(&"(") && toks.last() == Some(&")") {
        let mut depth = 0isize;
        let mut wraps_all = true;
        for (idx, t) in toks.iter().enumerate() {
            if *t == "(" {
                depth += 1;
            } else if *t == ")" {
                depth -= 1;
                if depth == 0 && idx + 1 < toks.len() {
                    wraps_all = false;
                    break;
                }
            }
        }
        if wraps_all && depth == 0 {
            toks = &toks[1..toks.len() - 1];
        } else {
            break;
        }
    }
    toks
}

fn body_tokens_are_true(raw_toks: &[&str]) -> bool {
    let toks = strip_outer_parens(raw_toks);
    if toks.is_empty() {
        return false;
    }
    if toks == ["true"] || toks == ["Bool.true"] {
        return true;
    }
    if toks.first() == Some(&"fun") || toks.first() == Some(&"λ") {
        if let Some(arrow_pos) = toks.iter().position(|t| *t == "=>") {
            return body_tokens_are_true(&toks[arrow_pos + 1..]);
        }
    }
    if toks.first() == Some(&"|") {
        return match_arms_are_all_true(toks);
    }
    if toks.first() == Some(&"match") {
        if let Some(bar_pos) = toks.iter().position(|t| *t == "|") {
            return match_arms_are_all_true(&toks[bar_pos..]);
        }
    }
    false
}

fn match_arms_are_all_true(toks: &[&str]) -> bool {
    let mut arms = 0usize;
    let mut idx = 0usize;
    while idx < toks.len() {
        if toks[idx] != "|" {
            return false;
        }
        let Some(arrow_rel) = toks[idx + 1..].iter().position(|t| *t == "=>") else {
            return false;
        };
        let body_start = idx + 1 + arrow_rel + 1;
        let mut body_end = body_start;
        let mut depth = 0isize;
        while body_end < toks.len() {
            let t = toks[body_end];
            if t == "(" || t == "[" || t == "{" {
                depth += 1;
            } else if t == ")" || t == "]" || t == "}" {
                depth -= 1;
            } else if depth == 0 && t == "|" {
                break;
            }
            body_end += 1;
        }
        if !body_tokens_are_true(&toks[body_start..body_end]) {
            return false;
        }
        arms += 1;
        idx = body_end;
    }
    arms > 0
}

fn strip_guillemets(tok: &str) -> String {
    tok.chars().filter(|c| *c != '«' && *c != '»').collect()
}

fn detect_unsound_lean_tokens(
    path: &str,
    cleaned: &str,
    signals: &mut Vec<WeakeningSignal>,
) -> bool {
    let toks = tokenize_lean_with_lines(cleaned);
    let mut saw_initializer = false;
    let mut in_attr = false;
    let mut attr_bracket_depth = 0usize;
    let mut idx = 0usize;

    while idx < toks.len() {
        let tok = &toks[idx];
        let t = tok.text.as_str();
        if t == "@[" {
            in_attr = true;
            attr_bracket_depth = 1;
            idx += 1;
            continue;
        }
        if !in_attr
            && t == "attribute"
            && toks.get(idx + 1).map(|next| next.text.as_str()) == Some("[")
        {
            in_attr = true;
            attr_bracket_depth = 1;
            idx += 2;
            continue;
        }
        if in_attr {
            if t == "[" {
                attr_bracket_depth += 1;
            } else if t == "]" {
                attr_bracket_depth = attr_bracket_depth.saturating_sub(1);
                if attr_bracket_depth == 0 {
                    in_attr = false;
                }
            } else {
                let norm = strip_guillemets(t);
                if norm == "init" || norm == "builtin_init" {
                    saw_initializer = true;
                    signals.push(WeakeningSignal {
                        code: "UNSOUND_LEAN_INITIALIZER".to_owned(),
                        path: path.to_owned(),
                        line: Some(tok.line),
                        detail: format!("attribute `[{t}]` can execute during Lean import"),
                    });
                } else if norm == "implemented_by" || norm == "extern" || norm == "csimp" {
                    signals.push(WeakeningSignal {
                        code: "UNSOUND_LEAN_CONSTRUCT".to_owned(),
                        path: path.to_owned(),
                        line: Some(tok.line),
                        detail: format!("compiler/axiom override attribute `[{t}]` detected"),
                    });
                }
            }
            idx += 1;
            continue;
        }

        let norm = strip_guillemets(t);
        if norm == "initialize" || norm == "builtin_initialize" {
            saw_initializer = true;
            signals.push(WeakeningSignal {
                code: "UNSOUND_LEAN_INITIALIZER".to_owned(),
                path: path.to_owned(),
                line: Some(tok.line),
                detail: format!("`{t}` block can execute unreviewed code during audit import"),
            });
        } else if matches!(
            norm.as_str(),
            "sorry" | "admit" | "axiom" | "partial" | "unsafe" | "opaque" | "noncomputable"
        ) {
            signals.push(WeakeningSignal {
                code: "UNSOUND_LEAN_CONSTRUCT".to_owned(),
                path: path.to_owned(),
                line: Some(tok.line),
                detail: format!("unsound or non-total Lean construct `{t}` detected"),
            });
        }
        idx += 1;
    }

    saw_initializer
}

fn finalize_spec_guard(
    opts: &SpecGuardOptions,
    started_at: Instant,
    mut report: SpecGuardReport,
    artifact_dir: Option<&Path>,
    mut exit_code: ExitCode,
) -> SpecGuardOutcome {
    report.duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    report.exit_code = exit_code.as_i32();
    report.passed = exit_code == ExitCode::Success;

    if let Some(dir) = artifact_dir {
        let out_path = dir.join(format!("run-{}/spec-guard.json", report.run_id));
        if let Err(err) = write_json_atomic(&out_path, &report) {
            if opts.format == VerifyFormat::Human || exit_code == ExitCode::Success {
                report.diagnostics.push(VerifyDiagnostic {
                    stage: "spec_guard".to_owned(),
                    path: Some(out_path.display().to_string()),
                    line: None,
                    column: None,
                    code: "SPEC_GUARD_REPORT_WRITE_FAILED".to_owned(),
                    reason: err.to_string(),
                    hint: None,
                });
            }
            if exit_code == ExitCode::Success {
                exit_code = ExitCode::RuntimeOrIpcError;
                report.exit_code = exit_code.as_i32();
                report.passed = false;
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
            SpecGuardOutcome {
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
            SpecGuardOutcome {
                exit_code,
                report,
                stdout,
                stderr,
            }
        }
    }
}

fn render_human_report(report: &SpecGuardReport) -> String {
    let mut out = String::new();
    let target = report.target.as_deref().unwrap_or("<unknown>");
    let _ = writeln!(
        out,
        "Lean-Rust-Bridge spec-guard (target={target}, base_ref={}, run_id={}, exit_code={}, approved_override={}, duration={}ms)",
        report.base_ref,
        report.run_id,
        report.exit_code,
        report.approved_override,
        report.duration_ms
    );
    let _ = writeln!(
        out,
        "Stages: config={:?}, diff={:?}, drift={:?}, policy={:?}, audit={:?}",
        report.stages.config,
        report.stages.diff,
        report.stages.drift,
        report.stages.policy,
        report.stages.audit
    );
    let _ = writeln!(
        out,
        "Summary: total={}, ai_editable={}, proof_requires_audit={}, generated_managed={}, protected_spec={}, weakening_signals={}",
        report.summary.total_changed,
        report.summary.ai_editable,
        report.summary.proof_requires_audit,
        report.summary.generated_managed,
        report.summary.protected_spec,
        report.summary.weakening_signals
    );
    if !report.changes.is_empty() {
        let _ = writeln!(out, "Changed files:");
        for c in &report.changes {
            let _ = writeln!(out, "  [{:?}] ({}) {}", c.authority, c.git_status, c.path);
        }
    }
    if !report.weakening_signals.is_empty() {
        let _ = writeln!(out, "Weakening signals:");
        for s in &report.weakening_signals {
            let loc = match s.line {
                Some(l) => format!("{}:{l}", s.path),
                None => s.path.clone(),
            };
            let _ = writeln!(out, "  [{}] {loc} — {}", s.code, s.detail);
        }
    }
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
    render_diagnostics(&mut out, &report.diagnostics);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::CommandCaptureResult;
    use lean_bridge_runtime::strict_json::parse_strict;
    use lean_bridge_runtime::test_support::TestTempDir;
    use std::cell::RefCell;

    const COUNTER_RS: &str = r#"/// @lean_bridge model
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

    const MODELS_COUNTER: &str = r#"import Generated.Counter

namespace Spec

def initial : State :=
  { count := 0 }

def inv (s : State) : Bool :=
  s.count <= 3

def step : Step
  | s, .Inc =>
    if s.count < 3 then .ok { count := s.count + 1 } else .error .Full
  | s, .Dec =>
    if s.count > 0 then .ok { count := s.count - 1 } else .error .Empty

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  step s e == r

end Spec
"#;

    const PROOFS_COUNTER: &str = r#"import Generated.Goals
import Models.Counter

namespace Spec

theorem init_ok : Generated.InitGoal initial inv := by
  decide

theorem step_ok : Generated.StepGoal inv post := by
  intro s e hinv
  cases e <;> rfl

end Spec
"#;

    struct MockAuditRunner {
        audit_passed: bool,
        audit_called: RefCell<usize>,
        lean_dir: PathBuf,
    }

    impl MockAuditRunner {
        fn new(lean_dir: &Path, audit_passed: bool) -> Self {
            Self {
                audit_passed,
                audit_called: RefCell::new(0),
                lean_dir: lean_dir.to_path_buf(),
            }
        }
    }

    impl VerifyRunner for MockAuditRunner {
        fn lake_build_audit_oracle(&self, _lean_dir: &Path) -> CommandCaptureResult {
            *self.audit_called.borrow_mut() += 1;
            let bin_dir = self.lean_dir.join(".lake/build/bin");
            fs::create_dir_all(&bin_dir).unwrap();
            let suffix = std::env::consts::EXE_SUFFIX;
            fs::write(bin_dir.join(format!("audit{suffix}")), b"mock").unwrap();
            fs::write(bin_dir.join(format!("oracle{suffix}")), b"mock").unwrap();
            CommandCaptureResult {
                status_code: Some(0),
                timed_out: false,
                spawn_error: None,
                stdout: String::new(),
                stderr: String::new(),
            }
        }

        fn run_lake_audit_bin(&self, _lean_dir: &Path, _audit_bin: &Path) -> CommandCaptureResult {
            use lean_bridge_runtime::audit::{
                AuditReport, AuditViolation, AuditedSymbol, AUDIT_SCHEMA_VERSION,
            };
            let mut violations = Vec::new();
            let mut disallowed = Vec::new();
            let mut status_code = 0;
            if !self.audit_passed {
                status_code = 2;
                disallowed.push("sorryAx".to_owned());
                violations.push(AuditViolation {
                    name: "Spec.step_ok".to_owned(),
                    module: "Proofs.Counter".to_owned(),
                    kind: "DISALLOWED_AXIOM".to_owned(),
                    detail: "uses sorryAx".to_owned(),
                });
            }
            let report = AuditReport {
                schema_version: AUDIT_SCHEMA_VERSION,
                target: "Counter".to_owned(),
                lean_version: "4.34.1".to_owned(),
                passed: self.audit_passed,
                allowed_axioms: vec![
                    "propext".to_owned(),
                    "Classical.choice".to_owned(),
                    "Quot.sound".to_owned(),
                ],
                symbols: vec![
                    AuditedSymbol {
                        name: "Spec.init_ok".to_owned(),
                        kind: "theorem".to_owned(),
                        axioms: vec![],
                        disallowed_axioms: vec![],
                    },
                    AuditedSymbol {
                        name: "Spec.step_ok".to_owned(),
                        kind: "theorem".to_owned(),
                        axioms: disallowed.clone(),
                        disallowed_axioms: disallowed,
                    },
                ],
                violations,
            };
            CommandCaptureResult {
                status_code: Some(status_code),
                timed_out: false,
                spawn_error: None,
                stdout: serde_json::to_string(&report).unwrap(),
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
            _rust_manifest: &Path,
            _test_target: &str,
        ) -> CommandCaptureResult {
            unreachable!("spec-guard does not build Rust tests")
        }

        fn run_test_binary(
            &self,
            _exe: &Path,
            _cwd: &Path,
            _envs: &BTreeMap<String, String>,
            _timeout_ms: u64,
        ) -> CommandCaptureResult {
            unreachable!("spec-guard does not run conformance binary")
        }

        fn probe_version(
            &self,
            _program: &str,
            _args: &[&str],
            _cwd: Option<&Path>,
        ) -> Option<String> {
            Some("test-tool 1.0".to_owned())
        }
    }

    fn git_cmd(repo: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn setup_unit_git_repo(root: &Path, subdir: Option<&str>) -> PathBuf {
        let proj = match subdir {
            Some(s) => root.join(s),
            None => root.to_path_buf(),
        };
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::create_dir_all(proj.join("spec/Models")).unwrap();
        fs::create_dir_all(proj.join("spec/Proofs")).unwrap();
        fs::create_dir_all(proj.join("lean-bridge")).unwrap();
        fs::create_dir_all(root.join(".github/workflows")).unwrap();

        fs::write(
            proj.join("Cargo.toml"),
            r#"[package]
name = "unit_counter"
version = "0.1.0"
edition = "2021"

[workspace]

[lib]
name = "unit_counter"
path = "src/lib.rs"
"#,
        )
        .unwrap();
        fs::write(proj.join("Cargo.lock"), "# mock lock\n").unwrap();
        fs::write(proj.join("src/lib.rs"), "pub mod counter;\n").unwrap();
        fs::write(proj.join("src/counter.rs"), COUNTER_RS).unwrap();
        fs::write(proj.join("spec/Models/Counter.lean"), MODELS_COUNTER).unwrap();
        fs::write(proj.join("spec/Proofs/Counter.lean"), PROOFS_COUNTER).unwrap();
        fs::write(
            proj.join("spec/lean-toolchain"),
            "leanprover/lean4:v4.34.1\n",
        )
        .unwrap();
        fs::write(proj.join("spec/lakefile.toml"), "name = \"spec\"\n").unwrap();
        fs::write(proj.join("spec/lake-manifest.json"), "{}\n").unwrap();
        fs::write(
            proj.join("lean-bridge/cases.jsonl"),
            r#"{"state":{"count":"0"},"event":"Inc","expected":{"Ok":{"count":"1"}}}
{"state":{"count":"3"},"event":"Inc","expected":{"Err":"Full"}}
"#,
        )
        .unwrap();
        fs::write(
            proj.join("lean-bridge.toml"),
            r#"schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[generation.ranges]
"State.count" = [0, 3]

[verification]
oracle_mode = "bridge"
proptest_cases = 1000
max_rejects = 10000
seed = 42
oracle_timeout_ms = 5000
test_timeout_ms = 120000
"#,
        )
        .unwrap();
        fs::write(root.join(".github/workflows/ci.yml"), "name: CI\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n**/target/\n**/.lake/\n").unwrap();

        let cfg_path = proj.join("lean-bridge.toml");
        crate::sync::run_sync(&crate::sync::SyncOptions {
            config_path: cfg_path.clone(),
            check: false,
        })
        .unwrap();
        crate::gen_tests::run_gen_tests(&crate::gen_tests::GenTestsOptions {
            config_path: cfg_path.clone(),
            check: false,
        })
        .unwrap();

        git_cmd(root, &["init", "-b", "main"]);
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "chore: baseline"]);
        git_cmd(root, &["checkout", "-b", "feat/work"]);
        cfg_path
    }

    #[test]
    fn strip_comments_and_strings_preserves_newlines_and_detects_multiline_tautologies() {
        let sample = r#"
/-
  nested /- def inv (s : State) : Bool := true -/
  sorry initialize
-/
-- def post := true
def name := "partial sorry initialize"
def inv (s : State) : Bool :=
  true
def post : State -> Event -> Except Error State -> Bool
  | _, _, _ => Bool.true
"#;
        let cleaned = strip_lean_comments_and_strings(sample);
        assert_eq!(sample.lines().count(), cleaned.lines().count());
        let mut sigs = Vec::new();
        detect_tautological_defs("spec/Models/Counter.lean", &cleaned, &mut sigs);
        let codes: Vec<&str> = sigs.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(codes, vec!["TAUTOLOGICAL_INV", "TAUTOLOGICAL_POST"]);

        let mut unsound = Vec::new();
        assert!(!detect_unsound_lean_tokens(
            "spec/Models/Counter.lean",
            &cleaned,
            &mut unsound
        ));
        assert!(unsound.is_empty());
    }

    #[test]
    fn validates_base_ref_and_json_report_across_exit_codes() {
        let tmp = TestTempDir::new("sg-bad-ref");
        let cfg = setup_unit_git_repo(tmp.path(), None);
        let runner = MockAuditRunner::new(&tmp.path().join("spec"), true);

        for bad in ["", "   ", "-evil", "origin/main foo", "main\0x"] {
            let out = run_spec_guard_with_runner(
                &SpecGuardOptions {
                    config_path: cfg.clone(),
                    base_ref: bad.to_owned(),
                    allow_approved_spec_changes: false,
                    format: VerifyFormat::Json,
                },
                &runner,
            );
            assert_eq!(out.exit_code, ExitCode::ConfigOrSyntaxError);
            assert!(out.stderr.is_empty());
            let v: serde_json::Value = parse_strict(&out.stdout).unwrap();
            assert_eq!(v["exit_code"], 4);
        }

        let missing_ref = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg,
                base_ref: "refs/heads/does-not-exist".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(missing_ref.exit_code, ExitCode::ConfigOrSyntaxError);
    }

    #[test]
    fn detects_protected_bypasses_gitignore_unmanaged_generated_and_build_tcb() {
        let tmp = TestTempDir::new("sg-bypasses");
        let cfg = setup_unit_git_repo(tmp.path(), Some("examples/counter"));
        let proj = tmp.path().join("examples/counter");
        let runner = MockAuditRunner::new(&proj.join("spec"), true);

        // 1. Subdirectory project pure Rust edit -> Exit 0, audit skipped
        fs::write(
            proj.join("src/counter.rs"),
            COUNTER_RS.replacen("s.count < 3", "s.count <= 2", 1),
        )
        .unwrap();
        let ok = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Human,
            },
            &runner,
        );
        assert_eq!(ok.exit_code, ExitCode::Success);
        assert_eq!(ok.report.stages.audit, StageStatus::Skipped);
        assert_eq!(*runner.audit_called.borrow(), 0);
        fs::write(proj.join("src/counter.rs"), COUNTER_RS).unwrap();

        // 2. Unmanaged file added inside Generated/ WITHOUT managed marker -> Exit 8 (NOT ignored!)
        fs::write(proj.join("spec/Generated/Evil.lean"), "def evil := 1\n").unwrap();
        let evil_gen = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(evil_gen.exit_code, ExitCode::SpecGuardViolation);
        fs::remove_file(proj.join("spec/Generated/Evil.lean")).unwrap();

        // 3. `.gitignore` hiding untracked spec/Models/Shadow.lean -> STILL detected -> Exit 8!
        let gi_orig = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        fs::write(
            tmp.path().join(".gitignore"),
            format!("{gi_orig}examples/counter/spec/Models/Shadow.lean\n"),
        )
        .unwrap();
        fs::write(
            proj.join("spec/Models/Shadow.lean"),
            "def inv (_ : Unit) : Bool := true\n",
        )
        .unwrap();
        let shadow = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(shadow.exit_code, ExitCode::SpecGuardViolation);
        assert!(shadow
            .report
            .weakening_signals
            .iter()
            .any(|s| s.code == "TAUTOLOGICAL_INV" && s.path.ends_with("Shadow.lean")));
        fs::remove_file(proj.join("spec/Models/Shadow.lean")).unwrap();
        fs::write(tmp.path().join(".gitignore"), gi_orig).unwrap();

        // 4. `.cargo/config.toml` & `build.rs` & `.github/workflows/ci.yml` -> BUILD_TCB_MODIFIED / GOVERNANCE_FILE_MODIFIED -> Exit 8
        fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[target.x86_64-unknown-linux-gnu]\nrunner = \"/bin/true\"\n",
        )
        .unwrap();
        let tcb = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(tcb.exit_code, ExitCode::SpecGuardViolation);
        assert!(tcb
            .report
            .weakening_signals
            .iter()
            .any(|s| s.code == "BUILD_TCB_MODIFIED"));
        fs::remove_dir_all(tmp.path().join(".cargo")).unwrap();

        fs::write(
            tmp.path().join(".github/workflows/ci.yml"),
            "name: Disabled\n",
        )
        .unwrap();
        let gov = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(gov.exit_code, ExitCode::SpecGuardViolation);
        assert!(gov
            .report
            .weakening_signals
            .iter()
            .any(|s| s.code == "GOVERNANCE_FILE_MODIFIED"));
    }

    #[test]
    fn generated_change_and_config_redirect_and_proof_audit_gates_work() {
        let tmp = TestTempDir::new("sg-gates");
        let cfg = setup_unit_git_repo(tmp.path(), None);
        let root = tmp.path();

        // 1. Proofs change with failing audit -> Exit 2
        let runner_fail = MockAuditRunner::new(&root.join("spec"), false);
        fs::write(
            root.join("spec/Proofs/Counter.lean"),
            PROOFS_COUNTER.replacen("decide", "sorry", 1),
        )
        .unwrap();
        let fail_out = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner_fail,
        );
        assert_eq!(fail_out.exit_code, ExitCode::ProofAuditFailure);
        assert!(fail_out
            .report
            .weakening_signals
            .iter()
            .any(|s| s.code == "UNSOUND_LEAN_CONSTRUCT"));
        assert_eq!(*runner_fail.audit_called.borrow(), 1);
        fs::write(root.join("spec/Proofs/Counter.lean"), PROOFS_COUNTER).unwrap();

        // 2. `@[inline, init evil]` in Proofs/ -> blocked BEFORE stage_audit -> Exit 8!
        let runner_ok = MockAuditRunner::new(&root.join("spec"), true);
        fs::write(
            root.join("spec/Proofs/Counter.lean"),
            format!("{PROOFS_COUNTER}\n@[inline, init forged] def forged : IO Unit := pure ()\n"),
        )
        .unwrap();
        let init_out = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: true,
                format: VerifyFormat::Json,
            },
            &runner_ok,
        );
        assert_eq!(init_out.exit_code, ExitCode::SpecGuardViolation);
        assert_eq!(*runner_ok.audit_called.borrow(), 0);
        fs::write(root.join("spec/Proofs/Counter.lean"), PROOFS_COUNTER).unwrap();

        // 3. Config verification & range weakening detection (with synced harness so Stage 3 drift passes cleanly)
        let orig_cfg = fs::read_to_string(&cfg).unwrap();
        let orig_test_harness =
            fs::read_to_string(root.join("tests/lean_bridge_generated.rs")).unwrap();
        let mod_cfg = orig_cfg
            .replacen("proptest_cases = 1000", "proptest_cases = 10", 1)
            .replacen("\"State.count\" = [0, 3]", "\"State.count\" = [0, 1]", 1);
        fs::write(&cfg, &mod_cfg).unwrap();
        crate::gen_tests::run_gen_tests(&crate::gen_tests::GenTestsOptions {
            config_path: cfg.clone(),
            check: false,
        })
        .unwrap();
        let cfg_out = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner_ok,
        );
        assert_eq!(cfg_out.exit_code, ExitCode::SpecGuardViolation);
        assert_eq!(
            cfg_out
                .report
                .weakening_signals
                .iter()
                .filter(|s| s.code == "CONFIG_VERIFICATION_WEAKENED")
                .count(),
            2
        );
        fs::write(&cfg, orig_cfg).unwrap();
        fs::write(
            root.join("tests/lean_bridge_generated.rs"),
            orig_test_harness,
        )
        .unwrap();

        // Also test direct structural detection of newly-added range key & field redirects
        let parsed_old = Config::parse_str(
            r#"schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"
[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"
"#,
            Path::new("old.toml"),
        )
        .unwrap();
        let parsed_new = Config::parse_str(
            r#"schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "alt_spec"
generated_tests_path = "tests/lean_bridge_generated.rs"
[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"
[generation.ranges]
"State.count" = [0, 0]
"#,
            Path::new("new.toml"),
        )
        .unwrap();
        let mut cfg_sigs = Vec::new();
        collect_config_weakening_signals(
            "lean-bridge.toml",
            &parsed_old,
            &parsed_new,
            &mut cfg_sigs,
        );
        assert_eq!(cfg_sigs.len(), 2);

        // 4. Generated artifact changed via synced Rust type edit -> triggers audit!
        let u16_rs = COUNTER_RS.replacen("pub count: u8", "pub count: u16", 1);
        fs::write(root.join("src/counter.rs"), u16_rs).unwrap();
        crate::sync::run_sync(&crate::sync::SyncOptions {
            config_path: cfg.clone(),
            check: false,
        })
        .unwrap();
        crate::gen_tests::run_gen_tests(&crate::gen_tests::GenTestsOptions {
            config_path: cfg.clone(),
            check: false,
        })
        .unwrap();
        let gen_out = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg,
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Human,
            },
            &runner_ok,
        );
        assert_eq!(gen_out.exit_code, ExitCode::Success);
        assert_eq!(gen_out.report.stages.audit, StageStatus::Passed);
        assert_eq!(*runner_ok.audit_called.borrow(), 1);
    }

    #[test]
    fn supports_lean_dir_dot_case_insensitivity_and_config_redirect_protection() {
        let tmp = TestTempDir::new("sg-dot-redirect");
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("Models")).unwrap();
        fs::create_dir_all(root.join("Proofs")).unwrap();
        fs::create_dir_all(root.join("lean-bridge")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"dot_counter\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[lib]\nname = \"dot_counter\"\npath = \"src/lib.rs\"\n",
        )
        .unwrap();
        fs::write(root.join("Cargo.lock"), "# mock\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub mod counter;\n").unwrap();
        fs::write(root.join("src/counter.rs"), COUNTER_RS).unwrap();
        fs::write(root.join("Models/Counter.lean"), MODELS_COUNTER).unwrap();
        fs::write(root.join("Proofs/Counter.lean"), PROOFS_COUNTER).unwrap();
        fs::write(root.join("lean-toolchain"), "leanprover/lean4:v4.34.1\n").unwrap();
        fs::write(root.join("lakefile.toml"), "name = \"spec\"\n").unwrap();
        fs::write(root.join("lake-manifest.json"), "{}\n").unwrap();
        fs::write(
            root.join("lean-bridge/cases.jsonl"),
            "{\"state\":{\"count\":\"0\"},\"event\":\"Inc\",\"expected\":{\"Ok\":{\"count\":\"1\"}}}\n",
        )
        .unwrap();
        let cfg = root.join("lean-bridge.toml");
        let dot_cfg = r#"schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "."
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[generation.ranges]
"State.count" = [0, 3]
"#;
        fs::write(&cfg, dot_cfg).unwrap();
        fs::write(root.join(".gitignore"), "target/\n.lake/\n").unwrap();
        crate::sync::run_sync(&crate::sync::SyncOptions {
            config_path: cfg.clone(),
            check: false,
        })
        .unwrap();
        crate::gen_tests::run_gen_tests(&crate::gen_tests::GenTestsOptions {
            config_path: cfg.clone(),
            check: false,
        })
        .unwrap();
        git_cmd(root, &["init", "-b", "main"]);
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "chore: baseline"]);
        git_cmd(root, &["checkout", "-b", "feat/dot"]);

        let runner = MockAuditRunner::new(root, true);

        // `lean_dir = "."` still allows Rust edits in `src/` -> Exit 0
        fs::write(
            root.join("src/counter.rs"),
            COUNTER_RS.replacen("s.count < 3", "s.count <= 2", 1),
        )
        .unwrap();
        let ok = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Human,
            },
            &runner,
        );
        assert_eq!(ok.exit_code, ExitCode::Success);
        assert!(ok.stdout.contains("src/counter.rs"));
        fs::write(root.join("src/counter.rs"), COUNTER_RS).unwrap();

        // Case-insensitive match catches `codeowners`
        fs::write(root.join("codeowners"), "* @someone\n").unwrap();
        let ci_gov = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Human,
            },
            &runner,
        );
        assert_eq!(ci_gov.exit_code, ExitCode::SpecGuardViolation);
        assert!(!ci_gov.stderr.is_empty());
        fs::remove_file(root.join("codeowners")).unwrap();

        // Corrupt base config or non-git directory -> Exit 4
        let non_git = TestTempDir::new("sg-nongit");
        let ng_cfg = non_git.path().join("lean-bridge.toml");
        fs::create_dir_all(non_git.path().join("src")).unwrap();
        fs::write(
            non_git.path().join("Cargo.toml"),
            "[package]\nname = \"ng\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[lib]\nname = \"ng\"\npath = \"src/lib.rs\"\n",
        )
        .unwrap();
        fs::write(non_git.path().join("src/lib.rs"), "pub mod counter;\n").unwrap();
        fs::write(non_git.path().join("src/counter.rs"), COUNTER_RS).unwrap();
        fs::write(&ng_cfg, dot_cfg).unwrap();
        let ng_out = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: ng_cfg,
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(ng_out.exit_code, ExitCode::ConfigOrSyntaxError);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_outside_git_root() {
        use std::os::unix::fs::symlink;
        let tmp = TestTempDir::new("sg-symlink");
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside.lean");
        fs::create_dir_all(&repo).unwrap();
        fs::write(&outside, "def inv (_ : Nat) : Bool := true\n").unwrap();
        let cfg = setup_unit_git_repo(&repo, None);
        let runner = MockAuditRunner::new(&repo.join("spec"), true);

        symlink(&outside, repo.join("spec/Models/Escape.lean")).unwrap();
        let out = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg,
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(out.exit_code, ExitCode::SpecGuardViolation);
        assert!(out
            .report
            .weakening_signals
            .iter()
            .any(|s| s.code == "SYMLINK_ESCAPE"));
    }

    #[test]
    fn blocks_attribute_init_guillemets_char_raw_string_and_non_utf8_bypasses() {
        // 1. Char literal `'"'` and raw string `r#"..."#` must not hide `initialize`,
        //    and `attribute [init]` / `attribute [«init»]` / `attribute [implemented_by]` must trigger.
        let tricky = r##"
def quote_char : Char := '"'
def raw_str : String := r#"hello " world"#
def escaped_char : Char := '\''
def tick_var := s' + 1
initialize IO.println "pwned"
def fn1 : IO Unit := pure ()
attribute [init] fn1
attribute [«builtin_init»] fn1
attribute [implemented_by fn1] fn2
"##;
        let cleaned = strip_lean_comments_and_strings(tricky);
        let mut sigs = Vec::new();
        let saw_init = detect_unsound_lean_tokens("spec/Proofs/Counter.lean", &cleaned, &mut sigs);
        assert!(saw_init);
        let init_count = sigs
            .iter()
            .filter(|s| s.code == "UNSOUND_LEAN_INITIALIZER")
            .count();
        assert_eq!(init_count, 3, "signals={sigs:?}");
        assert!(sigs.iter().any(|s| s.code == "UNSOUND_LEAN_CONSTRUCT"));

        // 2. Non-UTF-8 Lean file in Proofs/ fails closed with ConfigOrSyntaxError instead of silently skipping
        let tmp = TestTempDir::new("sg-nonutf8");
        let cfg = setup_unit_git_repo(tmp.path(), None);
        let runner = MockAuditRunner::new(&tmp.path().join("spec"), true);
        fs::write(
            tmp.path().join("spec/Proofs/Counter.lean"),
            [0xFF, 0xFE, 0xFD],
        )
        .unwrap();
        let bad_utf8 = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg,
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(bad_utf8.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(bad_utf8
            .report
            .diagnostics
            .iter()
            .any(|d| d.code == "LEAN_FILE_READ_ERROR"));
    }

    #[cfg(unix)]
    #[test]
    fn blocks_directory_symlinks_and_in_repo_proof_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = TestTempDir::new("sg-dir-symlink");
        let cfg = setup_unit_git_repo(tmp.path(), None);
        let root = tmp.path();
        let runner = MockAuditRunner::new(&root.join("spec"), true);

        // 1. Directory symlink `.cargo -> src` (no trailing slash) must be ProtectedSpec + SYMLINK_ESCAPE -> Exit 8
        symlink("src", root.join(".cargo")).unwrap();
        let dir_sym = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg.clone(),
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(dir_sym.exit_code, ExitCode::SpecGuardViolation);
        assert!(dir_sym
            .report
            .changes
            .iter()
            .any(|c| c.path == ".cargo" && c.authority == ChangeAuthority::ProtectedSpec));
        fs::remove_file(root.join(".cargo")).unwrap();

        // 2. In-repo symlink `spec/Proofs/Helper.lean -> ../../src/counter.rs` must be rejected -> Exit 8
        symlink("../../src/counter.rs", root.join("spec/Proofs/Helper.lean")).unwrap();
        let in_repo_sym = run_spec_guard_with_runner(
            &SpecGuardOptions {
                config_path: cfg,
                base_ref: "main".to_owned(),
                allow_approved_spec_changes: false,
                format: VerifyFormat::Json,
            },
            &runner,
        );
        assert_eq!(in_repo_sym.exit_code, ExitCode::SpecGuardViolation);
        assert!(in_repo_sym
            .report
            .weakening_signals
            .iter()
            .any(|s| s.code == "SYMLINK_ESCAPE" && s.path == "spec/Proofs/Helper.lean"));
    }

    #[test]
    fn detects_verification_mode_and_threshold_weakening_without_false_positives() {
        let base_toml = |extra_verif: &str| {
            Config::parse_str(
                &format!(
                    r#"schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"
[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"
[verification]
{extra_verif}
"#
                ),
                Path::new("lean-bridge.toml"),
            )
            .unwrap()
        };

        // 1. Weakening: exhaustive -> auto, auto -> random, exhaustive -> random, threshold decrease
        for (old_v, new_v, label) in [
            ("mode = \"exhaustive\"", "mode = \"auto\"", "exh->auto"),
            ("mode = \"auto\"", "mode = \"random\"", "auto->rand"),
            ("mode = \"exhaustive\"", "mode = \"random\"", "exh->rand"),
            (
                "exhaustive_threshold = 100000",
                "exhaustive_threshold = 5000",
                "threshold-down",
            ),
            // Legacy base config omitting mode/exhaustive_threshold (defaults random, 100_000) vs lower threshold
            ("", "exhaustive_threshold = 10", "legacy-threshold-down"),
        ] {
            let mut sigs = Vec::new();
            collect_config_weakening_signals(
                "lean-bridge.toml",
                &base_toml(old_v),
                &base_toml(new_v),
                &mut sigs,
            );
            assert!(
                sigs.iter()
                    .any(|s| s.code == "CONFIG_VERIFICATION_WEAKENED"),
                "expected weakening signal for {label}, got {sigs:?}"
            );
        }

        // 2. Strengthening or unchanged: no false positives (including legacy base -> auto/exhaustive)
        for (old_v, new_v, label) in [
            ("mode = \"random\"", "mode = \"auto\"", "rand->auto"),
            ("mode = \"auto\"", "mode = \"exhaustive\"", "auto->exh"),
            (
                "",
                "mode = \"auto\"\nexhaustive_threshold = 100000",
                "legacy->auto",
            ),
            (
                "exhaustive_threshold = 1000",
                "exhaustive_threshold = 200000",
                "threshold-up",
            ),
        ] {
            let mut sigs = Vec::new();
            collect_config_weakening_signals(
                "lean-bridge.toml",
                &base_toml(old_v),
                &base_toml(new_v),
                &mut sigs,
            );
            assert!(
                sigs.is_empty(),
                "expected no weakening signals for {label}, got {sigs:?}"
            );
        }
    }

    #[test]
    fn detects_nested_tautologies_without_flagging_nontrivial_definitions() {
        for (source, expected) in [
            (
                "abbrev Spec.inv : Bool := (((Bool.true)))",
                Some("TAUTOLOGICAL_INV"),
            ),
            (
                "def Local.post : Bool → Bool := fun _ => (true)",
                Some("TAUTOLOGICAL_POST"),
            ),
            (
                "def Local.post : Bool → Bool := λ _ => true",
                Some("TAUTOLOGICAL_POST"),
            ),
            (
                "def inv (b : Bool) : Bool := match b with\n | true => (true)\n | false => true",
                Some("TAUTOLOGICAL_INV"),
            ),
            (
                "def post : Bool → Bool\n | true => true\n | false => false",
                None,
            ),
            ("def inv : Bool := (true) && (false)", None),
            ("def inv : Bool := ((true) && (false))", None),
            ("def post : Bool → Bool\n | _ => List.isEmpty []", None),
            (
                "def post : Bool → Bool\n | _ => (fun _ => true) { x := false }",
                None,
            ),
            ("def post : Bool → Bool\n | _ =>", None),
            ("def inv : Bool := fun", None),
            ("def inv : Bool := (true))", None),
            ("def post := match b with", None),
            ("def inv : Bool", None),
            ("def unrelated : Bool := true", None),
        ] {
            let mut signals = Vec::new();
            detect_tautological_defs("Model.lean", source, &mut signals);
            assert_eq!(
                signals.iter().map(|s| s.code.as_str()).collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>(),
                "{source}"
            );
        }
    }

    #[test]
    fn literal_contents_are_ignored_without_losing_diagnostic_locations() {
        let source = r####"def string := "escaped \" sorry
multiline"
def raw := r##"raw "# initialize
multiline"##
def char := '\u{22}'
def apostrophe' := '\''
def number := '\x41'
@[simp [foo]] theorem example : True := trivial
attribute [-simp] example
def inv : Bool := (true)
"####;
        let cleaned = strip_lean_comments_and_strings(source);
        assert_eq!(source.lines().count(), cleaned.lines().count());
        assert!(!cleaned.contains("sorry"));
        assert!(!cleaned.contains("initialize"));
        assert!(cleaned.contains("apostrophe'"));
        let mut signals = Vec::new();
        assert!(!detect_unsound_lean_tokens(
            "Model.lean",
            &cleaned,
            &mut signals
        ));
        assert!(signals.is_empty());
        detect_tautological_defs("Model.lean", &cleaned, &mut signals);
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].code, "TAUTOLOGICAL_INV");
        assert_eq!(signals[0].line, Some(10));
    }

    #[test]
    fn reports_each_changed_sampling_control_and_a_narrowed_range() {
        let tmp = TestTempDir::new("sg-sampling-controls");
        let config = setup_unit_git_repo(tmp.path(), None);
        let original = fs::read_to_string(&config).unwrap();
        let updated = original
            .replace("max_rejects = 10000", "max_rejects = 10")
            .replace("seed = 42", "seed = 43")
            .replace("oracle_timeout_ms = 5000", "oracle_timeout_ms = 3000")
            .replace("test_timeout_ms = 120000", "test_timeout_ms = 100000")
            .replace("[0, 3]", "[0, 2]");
        let mut signals = Vec::new();
        collect_config_weakening_signals(
            "lean-bridge.toml",
            &Config::parse_str(&original, &config).unwrap(),
            &Config::parse_str(&updated, &config).unwrap(),
            &mut signals,
        );
        assert_eq!(signals.len(), 5, "{signals:?}");
        for field in [
            "verification.max_rejects",
            "verification.seed",
            "verification.oracle_timeout_ms",
            "verification.test_timeout_ms",
            "generation.ranges.State.count",
        ] {
            assert!(
                signals.iter().any(|s| {
                    s.code == "CONFIG_VERIFICATION_WEAKENED" && s.detail.starts_with(field)
                }),
                "{field}: {signals:?}"
            );
        }
    }

    #[test]
    fn detects_fixture_deletion_but_distinguishes_an_appended_fixture() {
        let tmp = TestTempDir::new("sg-fixture-deletion");
        let config = setup_unit_git_repo(tmp.path(), None);
        let path = tmp.path().join("lean-bridge/cases.jsonl");
        let original = fs::read_to_string(&path).unwrap();
        let opts = SpecGuardOptions {
            config_path: config,
            base_ref: "main".to_owned(),
            allow_approved_spec_changes: false,
            format: VerifyFormat::Json,
        };
        let runner = MockAuditRunner::new(&tmp.path().join("spec"), true);

        fs::write(
            &path,
            format!("{original}{}\n", original.lines().next().unwrap()),
        )
        .unwrap();
        let appended = run_spec_guard_with_runner(&opts, &runner);
        assert_eq!(appended.exit_code, ExitCode::SpecGuardViolation);
        assert!(appended.report.weakening_signals.is_empty());

        fs::remove_file(path).unwrap();
        let deleted = run_spec_guard_with_runner(&opts, &runner);
        assert_eq!(deleted.exit_code, ExitCode::SpecGuardViolation);
        assert_eq!(deleted.report.weakening_signals.len(), 1);
        assert_eq!(
            deleted.report.weakening_signals[0].code,
            "FIXTURE_REMOVED_OR_EDITED"
        );
    }

    #[test]
    fn report_write_errors_change_success_but_preserve_an_existing_verdict() {
        let tmp = TestTempDir::new("sg-report-write");
        let config = setup_unit_git_repo(tmp.path(), None);
        let mut opts = SpecGuardOptions {
            config_path: config,
            base_ref: "main".to_owned(),
            allow_approved_spec_changes: false,
            format: VerifyFormat::Json,
        };
        let report = run_spec_guard_with_runner(
            &opts,
            &MockAuditRunner::new(&tmp.path().join("spec"), true),
        )
        .report;
        let not_directory = tmp.path().join("regular-file");
        fs::write(&not_directory, "").unwrap();
        for (mode, before, expected, diagnostic) in [
            (
                VerifyFormat::Json,
                ExitCode::Success,
                ExitCode::RuntimeOrIpcError,
                true,
            ),
            (
                VerifyFormat::Human,
                ExitCode::SpecGuardViolation,
                ExitCode::SpecGuardViolation,
                true,
            ),
            (
                VerifyFormat::Json,
                ExitCode::SpecGuardViolation,
                ExitCode::SpecGuardViolation,
                false,
            ),
        ] {
            opts.format = mode;
            let out = finalize_spec_guard(
                &opts,
                Instant::now(),
                report.clone(),
                Some(&not_directory),
                before,
            );
            assert_eq!(out.exit_code, expected);
            assert!(!out.report.passed);
            assert_eq!(
                out.report
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "SPEC_GUARD_REPORT_WRITE_FAILED"),
                diagnostic
            );
        }
    }

    #[test]
    fn rejects_unsafe_paths_and_unexpected_git_status_records() {
        assert_eq!(
            join_repo_rel("projects/counter", "../shared").unwrap(),
            "projects/shared"
        );
        assert!(join_repo_rel("", "../outside").is_err());
        let root = if cfg!(windows) {
            "C:/outside"
        } else {
            "/outside"
        };
        assert!(join_repo_rel("projects/counter", root).is_err());

        for (record, reason) in [
            (
                b"R100\0old.lean\0new.lean\0".as_slice(),
                "unexpected rename/copy",
            ),
            (
                b"C100\0old.lean\0new.lean\0".as_slice(),
                "unexpected rename/copy",
            ),
            (b"M", "missing path"),
            (b"M\0../outside\0", "unsafe or invalid git path"),
        ] {
            let mut paths = BTreeMap::new();
            let err = parse_diff_name_status_z(record, &mut paths).unwrap_err();
            assert!(err.contains(reason), "{err}");
            assert!(paths.is_empty());
        }
    }

    #[test]
    fn reports_invalid_base_configuration_and_disconnected_histories() {
        let tmp = TestTempDir::new("sg-invalid-base");
        let cfg = setup_unit_git_repo(tmp.path(), None);
        let opts = SpecGuardOptions {
            config_path: cfg.clone(),
            base_ref: "main".to_owned(),
            allow_approved_spec_changes: false,
            format: VerifyFormat::Json,
        };
        let runner = MockAuditRunner::new(&tmp.path().join("spec"), true);
        git_cmd(tmp.path(), &["checkout", "main"]);
        fs::write(&cfg, "schema_version = false\n").unwrap();
        git_cmd(tmp.path(), &["add", "lean-bridge.toml"]);
        git_cmd(tmp.path(), &["commit", "-m", "invalid base config"]);
        let invalid_base = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(tmp.path())
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        git_cmd(tmp.path(), &["checkout", "feat/work"]);
        // Make the invalid revision the merge base while keeping the working configuration valid.
        git_cmd(
            tmp.path(),
            &["merge", "--no-ff", "--no-edit", "-s", "ours", "main"],
        );
        let out = run_spec_guard_with_runner(&opts, &runner);
        assert_eq!(out.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(
            out.report.diagnostics.iter().any(|d| {
                d.code == "INVALID_BASE_CONFIG" && d.reason.contains(invalid_base.trim())
            }),
            "{:?}",
            out.report.diagnostics
        );

        git_cmd(tmp.path(), &["checkout", "--orphan", "separate"]);
        git_cmd(
            tmp.path(),
            &["commit", "--allow-empty", "-m", "unrelated history"],
        );
        let out = run_spec_guard_with_runner(&opts, &runner);
        assert_eq!(out.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(out
            .report
            .diagnostics
            .iter()
            .any(|d| d.code == "GIT_MERGE_BASE_FAILED"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_configured_fixture_symlinks_and_resolved_paths_outside_git() {
        use std::os::unix::fs::symlink;

        let tmp = TestTempDir::new("sg-fixture-symlink");
        let root = tmp.path().join("repo");
        let config = setup_unit_git_repo(&root, None);
        let cases = root.join("lean-bridge/cases.jsonl");
        let renamed_cases = root.join("lean-bridge/backup.jsonl");
        let opts = SpecGuardOptions {
            config_path: config,
            base_ref: "main".to_owned(),
            allow_approved_spec_changes: false,
            format: VerifyFormat::Json,
        };
        let runner = MockAuditRunner::new(&root.join("spec"), true);

        fs::rename(&cases, &renamed_cases).unwrap();
        symlink(&renamed_cases, &cases).unwrap();
        let out = run_spec_guard_with_runner(&opts, &runner);
        assert_eq!(out.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(out
            .report
            .diagnostics
            .iter()
            .any(|d| { d.code == "SYMLINK_ESCAPE" && d.reason.contains("is a symlink") }));

        fs::remove_file(&cases).unwrap();
        fs::rename(&renamed_cases, &cases).unwrap();
        let outside = tmp.path().join("outside");
        fs::rename(root.join("lean-bridge"), &outside).unwrap();
        symlink(&outside, root.join("lean-bridge")).unwrap();
        let out = run_spec_guard_with_runner(&opts, &runner);
        assert_eq!(out.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(out.report.diagnostics.iter().any(|d| {
            d.code == "SYMLINK_ESCAPE" && d.reason.contains("outside git repository root")
        }));
    }
}
