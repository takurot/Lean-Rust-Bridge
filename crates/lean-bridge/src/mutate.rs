use crate::config::{load_multi_config, LoadedConfig};
use crate::sync_engine::atomic_replace_file;
use crate::verify::{
    cargo_build_test, generate_run_id, run_verify_target, CommandCaptureResult, StageStatus,
    SystemVerifyRunner, VerifyFormat, VerifyOptions, VerifyReport, VerifyRunner,
};
use crate::{CliError, CliResponse};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::{CaseInput, CaseStage, HarnessFailureCode, RecordedActual};
use lean_bridge_runtime::strict_json::parse_u64_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    schema_version: u32,
    #[serde(default)]
    mutations: Vec<Mutation>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mutation {
    id: String,
    operator: Operator,
    before: String,
    after: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Operator {
    Boundary,
    StateUpdate,
    ErrorKind,
    BranchCondition,
    TransitionDestination,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Detected,
    Survived,
    NotApplicable,
    Uncompilable,
    ExecutionError,
}

#[derive(Serialize)]
struct MutationResult {
    id: String,
    operator: Operator,
    path: String,
    line: Option<usize>,
    column: Option<usize>,
    status: Status,
    stage: Option<String>,
    code: Option<String>,
    reason: Option<String>,
    counterexample: Option<ObservedFailure>,
    suggestion: Option<String>,
}

#[derive(Serialize)]
struct ObservedFailure {
    stage: CaseStage,
    input: CaseInput,
    expected: Option<Value>,
    actual: RecordedActual,
}

#[derive(Serialize)]
struct Campaign {
    schema_version: u32,
    target: String,
    seed: String,
    baseline_passed: bool,
    baseline_error: Option<String>,
    detected: usize,
    survived: usize,
    denominator: usize,
    score_bps: Option<usize>,
    mutations: Vec<MutationResult>,
}

impl Plan {
    fn load(path: &Path) -> Result<Self, CliError> {
        let raw = fs::read_to_string(path)
            .map_err(|error| CliError::Usage(format!("{}: {error}", path.display())))?;
        let plan: Self = toml::from_str(&raw)
            .map_err(|error| CliError::Usage(format!("{}: {error}", path.display())))?;
        if plan.schema_version != 1 {
            return Err(CliError::Usage(
                "unsupported mutation plan schema_version".to_owned(),
            ));
        }
        if plan.mutations.is_empty() {
            return Err(CliError::Usage(
                "plan must contain at least one mutation".to_owned(),
            ));
        }
        let mut ids = BTreeSet::new();
        for mutation in &plan.mutations {
            if mutation.id.trim().is_empty() || !ids.insert(&mutation.id) {
                return Err(CliError::Usage(format!(
                    "empty or duplicate mutation ID {:?}",
                    mutation.id
                )));
            }
            if mutation.before.is_empty() || mutation.before == mutation.after {
                return Err(CliError::Usage(format!(
                    "mutation '{}' must change its anchor",
                    mutation.id
                )));
            }
        }
        Ok(plan)
    }
}

struct Sandbox(PathBuf);

impl Sandbox {
    fn create(root: &Path) -> Result<Self, CliError> {
        let base = std::env::var_os("LEAN_BRIDGE_TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .canonicalize()
            .map_err(io_error)?;
        if base.starts_with(root) {
            return Err(CliError::Usage(
                "temporary directory must be outside the copy root".to_owned(),
            ));
        }
        let path = base.join(format!("lean-bridge-mutate-{}", generate_run_id()));
        let mut options = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            options.mode(0o700);
        }
        options.create(&path).map_err(io_error)?;
        let sandbox = Self(path);
        copy_tree(root, &sandbox.0.join("project")).map_err(io_error)?;
        Ok(sandbox)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".git" | "target" | ".lake" | "runs" | ".DS_Store")
        ) {
            continue;
        }
        let source = entry.path();
        let dest = to.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &dest)?;
        } else if kind.is_file() {
            fs::copy(&source, &dest)?;
        } else {
            return Err(io::Error::other(format!(
                "cannot copy symlink or special file {}",
                source.display()
            )));
        }
    }
    Ok(())
}

struct SelectedTarget {
    loaded: LoadedConfig,
    tests: Option<BTreeSet<String>>,
}

fn select_target(config: &Path, target: Option<&str>) -> Result<SelectedTarget, CliError> {
    if let Some(set) = load_multi_config(config) {
        let id = target.ok_or_else(|| {
            CliError::Usage("multi-target mutation requires --target ID".to_owned())
        })?;
        let set = set?;
        let loaded = set
            .targets
            .into_iter()
            .find(|loaded| loaded.config.target.id == id)
            .ok_or_else(|| crate::multi_target::unknown_verify_target(config, id))?;
        return Ok(SelectedTarget {
            loaded,
            tests: Some(set.tests),
        });
    }
    let loaded = LoadedConfig::load_from_file(config)?;
    if let Some(id) = target.filter(|id| *id != loaded.config.target.id) {
        return Err(crate::multi_target::unknown_verify_target(config, id).into());
    }
    Ok(SelectedTarget {
        loaded,
        tests: None,
    })
}

fn io_error(error: io::Error) -> CliError {
    CliError::VerifyFailure {
        code: ExitCode::RuntimeOrIpcError,
        message: error.to_string(),
    }
}

struct SandboxRunner<'a> {
    project: &'a Path,
    scratch: &'a Path,
}

impl VerifyRunner for SandboxRunner<'_> {
    fn lake_build_audit_oracle(&self, dir: &Path) -> CommandCaptureResult {
        SystemVerifyRunner.lake_build_audit_oracle(dir)
    }

    fn run_lake_audit_bin(&self, dir: &Path, audit: &Path) -> CommandCaptureResult {
        SystemVerifyRunner.run_lake_audit_bin(dir, audit)
    }

    fn warm_oracle_bin(&self, dir: &Path, oracle: &Path, timeout_ms: u64) -> Result<(), String> {
        SystemVerifyRunner.warm_oracle_bin(dir, oracle, timeout_ms)
    }

    fn cargo_build_test(&self, manifest: &Path, test: &str) -> CommandCaptureResult {
        cargo_build_test(manifest, test, |command| {
            command
                .current_dir(self.project)
                .env("CARGO_TARGET_DIR", self.scratch.join("cargo-target"))
                .env("CARGO_BUILD_BUILD_DIR", self.scratch.join("cargo-build"));
        })
    }

    fn run_test_binary(
        &self,
        exe: &Path,
        cwd: &Path,
        envs: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> CommandCaptureResult {
        SystemVerifyRunner.run_test_binary(exe, cwd, envs, timeout_ms)
    }

    fn probe_version(&self, program: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
        SystemVerifyRunner.probe_version(program, args, cwd.or(Some(self.project)))
    }
}

fn is_pass(report: &VerifyReport, seed: &str) -> bool {
    report.passed
        && report.stages.conformance == StageStatus::Passed
        && report.seed.as_deref() == Some(seed)
        && report.conformance.is_some()
        && report.failure.is_none()
}

fn diagnostic(report: &VerifyReport) -> String {
    report.diagnostics.first().map_or_else(
        || format!("verify exited {}", report.exit_code),
        |diag| format!("{}: {}", diag.code, diag.reason),
    )
}

fn classify(result: &mut MutationResult, report: VerifyReport, seed: &str) {
    result.stage = report.failed_stage.clone();
    if is_pass(&report, seed) {
        result.status = Status::Survived;
        result.suggestion = Some(match result.operator {
            Operator::Boundary => "Add a fixture at the mutated boundary and check that the generation range includes it.",
            Operator::StateUpdate => "Add a fixture with a state where the update changes the result.",
            Operator::ErrorKind => "Add a fixture that takes the error branch and checks its exact variant.",
            Operator::BranchCondition => "Add fixtures with inputs on both sides of the branch.",
            Operator::TransitionDestination => "Add a fixture for the source state and event that exercise this destination.",
        }.to_owned());
    } else if report.exit_code == 3 && report.failed_stage.as_deref() == Some("conformance") {
        if let Some(failure) = report
            .failure
            .filter(|f| f.code != HarnessFailureCode::FixtureModelMismatch)
        {
            result.status = Status::Detected;
            result.code = Some(failure.code.to_string());
            result.counterexample = Some(ObservedFailure {
                stage: failure.stage,
                input: failure.input,
                expected: failure.expected,
                actual: failure.actual,
            });
        } else {
            result.reason = Some("verify did not record a Rust conformance failure".to_owned());
        }
    } else {
        if let Some(diag) = report.diagnostics.iter().find(|diag| {
            (report.exit_code == 5
                && diag.stage == "rust_build"
                && diag.code != "CARGO_BUILD_FAILED")
                || (report.exit_code == 4 && diag.code == "SYNTAX_ERROR")
        }) {
            result.status = Status::Uncompilable;
            result.code = Some(diag.code.clone());
        }
        result.reason = Some(diagnostic(&report));
    }
}

fn write_mutation(source: &Path, bytes: &[u8], sandbox: &Path) -> io::Result<()> {
    let parent = source
        .parent()
        .expect("copied source has a parent")
        .canonicalize()?;
    if !parent.starts_with(sandbox) {
        return Err(io::Error::other("mutation source parent escaped the copy"));
    }
    atomic_replace_file(source, bytes)?;
    if fs::read(source)? != bytes {
        return Err(io::Error::other(
            "mutation source differs from the replacement",
        ));
    }
    Ok(())
}

fn apply(source: &str, mutation: &Mutation) -> Option<(String, usize, usize)> {
    let start = source.find(&mutation.before)?;
    let remainder = start + source[start..].chars().next()?.len_utf8();
    if source[remainder..].contains(&mutation.before) {
        return None;
    }
    let mut changed = source.to_owned();
    changed.replace_range(start..start + mutation.before.len(), &mutation.after);
    let prefix = &source[..start];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix.rsplit('\n').next()?.chars().count() + 1;
    Some((changed, line, column))
}

pub(crate) struct Options {
    pub config: PathBuf,
    pub plan: PathBuf,
    pub target: Option<String>,
    pub workspace_root: Option<PathBuf>,
    pub seed: Option<String>,
    pub format: VerifyFormat,
}

pub(crate) fn run(options: Options) -> Result<CliResponse, CliError> {
    let plan = Plan::load(&options.plan)?;
    let config = options.config.canonicalize().map_err(io_error)?;
    let selected = select_target(&config, options.target.as_deref())?;
    let cwd = config.parent().expect("canonical config has a parent");
    let root = options
        .workspace_root
        .as_deref()
        .unwrap_or(cwd)
        .canonicalize()
        .map_err(io_error)?;
    let config_rel = config
        .strip_prefix(&root)
        .map_err(|_| CliError::Usage("config must be inside --workspace-root".to_owned()))?;
    let seed = match options.seed {
        Some(seed) => parse_u64_str(&seed).map_err(|error| CliError::Usage(error.to_string()))?,
        None => selected.loaded.config.verification.seed,
    }
    .to_string();
    let target = selected.loaded.config.target.id;
    let path = selected.loaded.config.target.source;

    let sandbox = Sandbox::create(&root)?;
    let sandbox_config = sandbox.0.join("project").join(config_rel);
    let sandbox_cwd = sandbox_config.parent().expect("copied config has a parent");
    let source = sandbox_cwd.join(&path);
    let original = fs::read_to_string(&source).map_err(io_error)?;
    let selected = select_target(&sandbox_config, Some(&target))?;
    let opts = VerifyOptions {
        config_path: sandbox_config.clone(),
        format: VerifyFormat::Json,
        seed_override: Some(seed.clone()),
    };
    let runner = SandboxRunner {
        project: sandbox_cwd,
        scratch: &sandbox.0,
    };
    let campaign = run_campaign(plan, target, seed, &path, &original, |changed| {
        if let Some(changed) = changed {
            // Cargo can miss source edits within the same second on some filesystems.
            thread::sleep(Duration::from_millis(1100));
            write_mutation(&source, changed.as_bytes(), &sandbox.0)
                .map_err(|error| error.to_string())?;
        }
        Ok(run_verify_target(
            &opts,
            &runner,
            Ok(selected.loaded.clone()),
            selected.tests.as_ref(),
        )
        .report)
    });
    Ok(render(campaign, options.format))
}

fn run_campaign(
    plan: Plan,
    target: String,
    seed: String,
    path: &str,
    original: &str,
    mut verify: impl FnMut(Option<&str>) -> Result<VerifyReport, String>,
) -> Campaign {
    let baseline_error = match verify(None) {
        Ok(report) if is_pass(&report, &seed) => None,
        Ok(report) => Some(diagnostic(&report)),
        Err(error) => Some(error),
    };
    let baseline_passed = baseline_error.is_none();
    let mut campaign = Campaign {
        schema_version: 1,
        target,
        seed,
        baseline_passed,
        baseline_error,
        detected: 0,
        survived: 0,
        denominator: 0,
        score_bps: None,
        mutations: Vec::new(),
    };

    if campaign.baseline_passed {
        for mutation in plan.mutations {
            let mut result = MutationResult {
                id: mutation.id.clone(),
                operator: mutation.operator,
                path: path.to_owned(),
                line: None,
                column: None,
                status: Status::ExecutionError,
                stage: None,
                code: None,
                reason: None,
                counterexample: None,
                suggestion: None,
            };
            if let Some((changed, line, column)) = apply(original, &mutation) {
                result.line = Some(line);
                result.column = Some(column);
                match verify(Some(&changed)) {
                    Ok(report) => classify(&mut result, report, &campaign.seed),
                    Err(error) => result.reason = Some(error),
                }
            } else {
                result.status = Status::NotApplicable;
                result.reason =
                    Some("anchor did not match exactly once in the baseline source".to_owned());
            }
            campaign.detected += usize::from(result.status == Status::Detected);
            campaign.survived += usize::from(result.status == Status::Survived);
            campaign.mutations.push(result);
        }
        campaign.denominator = campaign.detected + campaign.survived;
        campaign.score_bps = (campaign.detected * 10_000).checked_div(campaign.denominator);
    }
    campaign
}

fn render(campaign: Campaign, format: VerifyFormat) -> CliResponse {
    let failed = campaign.denominator == 0
        || campaign
            .mutations
            .iter()
            .any(|result| result.status == Status::ExecutionError);
    let exit_code = if failed {
        ExitCode::RuntimeOrIpcError
    } else {
        ExitCode::Success
    };
    let stdout = match format {
        VerifyFormat::Human => {
            let summary = campaign.baseline_error.as_deref().map_or_else(
                || format!("{}/{} detected", campaign.detected, campaign.denominator),
                |error| format!("baseline failed: {error}"),
            );
            let mut lines = vec![format!(
                "{} (seed {}): {summary}",
                campaign.target, campaign.seed
            )];
            for result in &campaign.mutations {
                lines.push(format!(
                    "{}: {:?} {}:{} {}",
                    result.id,
                    result.status,
                    result.path,
                    result
                        .line
                        .map_or_else(|| "?".to_owned(), |line| line.to_string()),
                    result
                        .reason
                        .as_deref()
                        .or(result.suggestion.as_deref())
                        .unwrap_or_default()
                ));
            }
            lines.join("\n")
        }
        VerifyFormat::Json => {
            serde_json::to_string_pretty(&campaign).expect("serializable campaign")
        }
    };
    CliResponse {
        exit_code,
        stdout,
        stderr: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_must_match_exactly_once_and_location_is_in_baseline() {
        let mutation = Mutation {
            id: "branch".to_owned(),
            operator: Operator::BranchCondition,
            before: "aa".to_owned(),
            after: "bb".to_owned(),
        };
        assert_eq!(
            apply("first\néaa", &mutation),
            Some(("first\nébb".to_owned(), 2, 2))
        );
        assert!(apply("first\néaaa", &mutation).is_none());
        assert!(apply("first\néa", &mutation).is_none());
    }

    #[test]
    fn copy_has_independent_source_and_omits_build_artifacts() {
        let tmp = lean_bridge_runtime::test_support::TestTempDir::new("mutate-copy");
        let source = tmp.path().join("original");
        let dest = tmp.path().join("copy");
        fs::create_dir_all(source.join("target")).unwrap();
        fs::create_dir_all(source.join("spec/.lake")).unwrap();
        fs::write(source.join("body.rs"), "original").unwrap();
        fs::write(source.join("spec/Model.lean"), "reference").unwrap();
        copy_tree(&source, &dest).unwrap();
        fs::write(dest.join("body.rs"), "mutated").unwrap();
        assert_eq!(
            fs::read_to_string(source.join("body.rs")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(dest.join("spec/Model.lean")).unwrap(),
            "reference"
        );
        assert!(!dest.join("target").exists());
        assert!(!dest.join("spec/.lake").exists());
    }

    #[cfg(unix)]
    #[test]
    fn mutation_write_cannot_follow_a_replaced_source_link() {
        let tmp = lean_bridge_runtime::test_support::TestTempDir::new("mutate-write");
        let outer = tmp.path().join("original.rs");
        let sandbox = tmp.path().join("copy");
        let source = sandbox.join("mutant.rs");
        fs::create_dir(&sandbox).unwrap();
        fs::write(&outer, "original").unwrap();
        std::os::unix::fs::symlink(&outer, &source).unwrap();
        write_mutation(&source, b"mutated", &sandbox.canonicalize().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&outer).unwrap(), "original");
        assert_eq!(fs::read_to_string(&source).unwrap(), "mutated");
    }

    fn passed() -> VerifyReport {
        use crate::verify::{ConformanceSummary, ExecutionRecord, StagesReport, ToolVersions};
        VerifyReport {
            schema_version: 1,
            target: Some("Counter".to_owned()),
            run_id: "test".to_owned(),
            ir_digest: None,
            exit_code: 0,
            passed: true,
            failed_stage: None,
            stages: StagesReport {
                conformance: StageStatus::Passed,
                ..StagesReport::default()
            },
            duration_ms: 1,
            seed: Some("42".to_owned()),
            rng_algorithm: "ChaCha".to_owned(),
            audit: None,
            conformance: Some(ConformanceSummary {
                fixture_cases_executed: 1,
                random_valid_cases_executed: 1,
                random_rejected_cases: 0,
                exhaustive_valid_cases_executed: 0,
                exhaustive_rejected_cases: 0,
                event_counts: BTreeMap::new(),
                result_counts: Default::default(),
                duration_ms: 1,
                coverage: None,
            }),
            failure: None,
            counterexample: None,
            diagnostics: Vec::new(),
            execution_record: ExecutionRecord {
                hashes: Default::default(),
                tool_versions: ToolVersions {
                    lean_bridge: "test".to_owned(),
                    rustc: None,
                    cargo: None,
                    lake: None,
                    lean: None,
                },
                build_profile: "debug".to_owned(),
                cargo_locked: true,
            },
        }
    }

    #[test]
    fn campaign_runs_only_applicable_mutations_and_scores_conformance_results() {
        use crate::verify::{FailureSummary, VerifyDiagnostic};

        let plan: Plan = toml::from_str(
            r#"
            schema_version = 1
            [[mutations]]
            id = "survivor"
            operator = "boundary"
            before = "guard"
            after = "survived"
            [[mutations]]
            id = "compile"
            operator = "state_update"
            before = "guard"
            after = "compile"
            [[mutations]]
            id = "counterexample"
            operator = "error_kind"
            before = "guard"
            after = "mismatch"
            [[mutations]]
            id = "missing"
            operator = "branch_condition"
            before = "missing"
            after = "never run"
            [[mutations]]
            id = "runtime"
            operator = "transition_destination"
            before = "guard"
            after = "runtime"
        "#,
        )
        .unwrap();
        let mut executed = Vec::new();
        let report = run_campaign(
            plan,
            "Counter".to_owned(),
            "42".to_owned(),
            "counter.rs",
            "guard",
            |change| {
                executed.push(change.map(str::to_owned));
                let mut report = passed();
                match change {
                    None | Some("survived") => {}
                    Some("compile") => {
                        report.passed = false;
                        report.exit_code = 5;
                        report.failed_stage = Some("rust_build".to_owned());
                        report.diagnostics.push(VerifyDiagnostic {
                            stage: "rust_build".to_owned(),
                            code: "E0308".to_owned(),
                            reason: "type mismatch".to_owned(),
                            path: None,
                            line: None,
                            column: None,
                            hint: None,
                        });
                    }
                    Some("mismatch") => {
                        report.passed = false;
                        report.exit_code = 3;
                        report.failed_stage = Some("conformance".to_owned());
                        report.failure = Some(FailureSummary {
                            stage: CaseStage::Fixtures,
                            code: HarnessFailureCode::ResultValueMismatch,
                            input: serde_json::from_value(
                                serde_json::json!({"state":{},"event":{}}),
                            )
                            .unwrap(),
                            expected: Some(serde_json::json!({"ok":{}})),
                            actual: RecordedActual::Ok(serde_json::json!({"count":"2"})),
                            invariant_passed: true,
                            postcondition_passed: true,
                            replay_file: String::new(),
                            replay_command: String::new(),
                        });
                    }
                    Some("runtime") => return Err("execution interrupted".to_owned()),
                    _ => panic!("unexpected mutation"),
                }
                Ok(report)
            },
        );
        assert_eq!(
            executed,
            [
                None,
                Some("survived".to_owned()),
                Some("compile".to_owned()),
                Some("mismatch".to_owned()),
                Some("runtime".to_owned())
            ]
        );
        assert_eq!(report.denominator, 2);
        assert_eq!(report.score_bps, Some(5000));
        assert_eq!(
            report
                .mutations
                .iter()
                .map(|r| r.status)
                .collect::<Vec<_>>(),
            [
                Status::Survived,
                Status::Uncompilable,
                Status::Detected,
                Status::NotApplicable,
                Status::ExecutionError
            ]
        );
        let rendered = render(report, VerifyFormat::Json);
        assert_eq!(rendered.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(rendered.stdout.contains("execution interrupted"));
    }

    #[test]
    fn failed_baseline_stops_campaign_without_a_score() {
        let plan = Plan {
            schema_version: 1,
            mutations: vec![Mutation {
                id: "edit".to_owned(),
                operator: Operator::StateUpdate,
                before: "guard".to_owned(),
                after: "changed".to_owned(),
            }],
        };
        let campaign = run_campaign(
            plan,
            "Counter".to_owned(),
            "42".to_owned(),
            "counter.rs",
            "guard",
            |change| {
                assert!(change.is_none());
                let mut report = passed();
                report.passed = false;
                report.exit_code = 2;
                Ok(report)
            },
        );
        assert!(!campaign.baseline_passed);
        assert!(campaign.mutations.is_empty());
        assert_eq!(campaign.score_bps, None);
        let rendered = render(campaign, VerifyFormat::Human);
        assert_eq!(rendered.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(rendered.stdout.contains("baseline failed: verify exited 2"));
    }
}
