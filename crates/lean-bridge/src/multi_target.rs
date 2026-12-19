use crate::config::{load_multi_config, ConfigError, MultiConfigSet};
use crate::gen_tests::run_gen_tests_target;
use crate::replay::{run_replay_target, ReplayOptions};
use crate::spec_guard::{run_spec_guard_target, SpecGuardOptions};
use crate::sync::run_sync_target;
use crate::verify::{
    run_verify_target, SystemVerifyRunner, VerifyFormat, VerifyOptions, VerifyOutcome,
};
use crate::{junit, CliResponse, Commands, VerifyOutputFormat};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::load_counterexample_record;
use serde::Serialize;
use std::path::Path;

pub(crate) fn try_run_multi_command(command: &Commands) -> Option<CliResponse> {
    let path = match command {
        Commands::Sync { config, .. }
        | Commands::GenTests { config, .. }
        | Commands::Verify { config, .. }
        | Commands::Replay { config, .. }
        | Commands::SpecGuard { config, .. } => config,
        _ => return None,
    };
    let set = match load_multi_config(path)? {
        Ok(set) => set,
        Err(err) => return Some(render_config_error(command, path, err)),
    };
    match command {
        Commands::Sync { check, .. } | Commands::GenTests { check, .. } => {
            let mut response = CliResponse {
                exit_code: ExitCode::Success,
                stdout: String::new(),
                stderr: String::new(),
            };
            for target in &set.targets {
                let result = match command {
                    Commands::Sync { .. } => run_sync_target(target, *check)
                        .map(|out| out.summary)
                        .map_err(|err| (err.exit_code(), err.to_string())),
                    _ => run_gen_tests_target(target, *check, &set.tests)
                        .map(|out| out.summary)
                        .map_err(|err| (err.exit_code(), err.to_string())),
                };
                let id = &target.config.target.id;
                match result {
                    Ok(summary) => response.stdout.push_str(&format!("target={id}\n{summary}")),
                    Err((code, message)) => {
                        record_exit(&mut response.exit_code, code);
                        response
                            .stderr
                            .push_str(&format!("target={id}\n{message}\n"));
                    }
                }
            }
            Some(response)
        }
        Commands::Verify {
            format,
            seed,
            target,
            ..
        } => {
            let opts = VerifyOptions {
                config_path: path.clone(),
                format: format.report_format(),
                seed_override: seed.clone(),
            };
            let mut set = set;
            if let Some(id) = target {
                set.targets.retain(|loaded| loaded.config.target.id == *id);
                if set.targets.is_empty() {
                    return Some(render_config_error(
                        command,
                        path,
                        unknown_verify_target(path, id),
                    ));
                }
            }
            let outcomes = run_multi_verify(set, &opts);
            Some(render_verify_outcomes(*format, outcomes))
        }
        Commands::Replay { format, file, .. } => {
            let opts = ReplayOptions {
                config_path: path.clone(),
                format: *format,
                case_file: file.clone(),
            };
            let loaded = load_counterexample_record(file)
                .map_err(|err| replay_selection_error(path, &err.to_string()))
                .and_then(|record| {
                    set.targets
                        .into_iter()
                        .find(|target| target.config.target.id == record.target_id)
                        .ok_or_else(|| {
                            replay_selection_error(
                                path,
                                &format!(
                                    "saved case references unknown target '{}'",
                                    record.target_id
                                ),
                            )
                        })
                });
            let out = run_replay_target(&opts, &SystemVerifyRunner, loaded, Some(&set.tests));
            Some(CliResponse {
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            })
        }
        Commands::SpecGuard {
            base_ref,
            allow_approved_spec_changes,
            format,
            ..
        } => {
            let opts = SpecGuardOptions {
                config_path: path.clone(),
                base_ref: base_ref.clone(),
                allow_approved_spec_changes: *allow_approved_spec_changes,
                format: *format,
            };
            let configs: Vec<_> = set
                .targets
                .iter()
                .map(|loaded| loaded.config.clone())
                .collect();
            Some(render_outcomes(
                *format,
                set.targets.into_iter().map(|loaded| {
                    let out = run_spec_guard_target(
                        &opts,
                        &SystemVerifyRunner,
                        Ok(loaded),
                        Some(&set.tests),
                        &configs,
                    );
                    (out.exit_code, out.report, out.stdout, out.stderr)
                }),
            ))
        }
        _ => None,
    }
}

pub(crate) fn run_multi_verify(set: MultiConfigSet, opts: &VerifyOptions) -> Vec<VerifyOutcome> {
    set.targets
        .into_iter()
        .map(|loaded| run_verify_target(opts, &SystemVerifyRunner, Ok(loaded), Some(&set.tests)))
        .collect()
}

pub(crate) fn unknown_verify_target(path: &Path, id: &str) -> ConfigError {
    ConfigError::Validation {
        path: path.to_owned(),
        field: "--target".to_owned(),
        reason: format!("unknown verify target '{id}'"),
        hint: "use a configured target ID or omit --target to verify all targets".to_owned(),
    }
}

fn replay_selection_error(path: &Path, reason: &str) -> ConfigError {
    ConfigError::Validation {
        path: path.to_owned(),
        field: "targets".to_owned(),
        reason: reason.to_owned(),
        hint: "pass a valid case.json from a configured target".to_owned(),
    }
}

fn render_config_error(command: &Commands, path: &Path, error: ConfigError) -> CliResponse {
    match command {
        Commands::Verify { format, seed, .. } => {
            let opts = VerifyOptions {
                config_path: path.to_owned(),
                format: format.report_format(),
                seed_override: seed.clone(),
            };
            render_verify_outcomes(
                *format,
                vec![run_verify_target(
                    &opts,
                    &SystemVerifyRunner,
                    Err(error),
                    None,
                )],
            )
        }
        Commands::Replay { format, file, .. } => {
            let opts = ReplayOptions {
                config_path: path.to_owned(),
                format: *format,
                case_file: file.clone(),
            };
            let out = run_replay_target(&opts, &SystemVerifyRunner, Err(error), None);
            CliResponse {
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            }
        }
        Commands::SpecGuard {
            base_ref,
            allow_approved_spec_changes,
            format,
            ..
        } => {
            let opts = SpecGuardOptions {
                config_path: path.to_owned(),
                base_ref: base_ref.clone(),
                allow_approved_spec_changes: *allow_approved_spec_changes,
                format: *format,
            };
            let out = run_spec_guard_target(&opts, &SystemVerifyRunner, Err(error), None, &[]);
            render_outcomes(
                *format,
                [(out.exit_code, out.report, out.stdout, out.stderr)],
            )
        }
        _ => CliResponse {
            exit_code: error.exit_code(),
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

pub(crate) fn render_verify_outcomes(
    format: VerifyOutputFormat,
    outcomes: Vec<VerifyOutcome>,
) -> CliResponse {
    if format == VerifyOutputFormat::Junit {
        let exit_code = outcomes
            .iter()
            .map(|out| out.exit_code)
            .find(|code| *code != ExitCode::Success)
            .unwrap_or(ExitCode::Success);
        let reports: Vec<_> = outcomes.into_iter().map(|out| out.report).collect();
        return CliResponse {
            exit_code,
            stdout: junit::render(&reports),
            stderr: String::new(),
        };
    }
    render_outcomes(
        format.report_format(),
        outcomes
            .into_iter()
            .map(|out| (out.exit_code, out.report, out.stdout, out.stderr)),
    )
}

fn render_outcomes<T: Serialize>(
    format: VerifyFormat,
    outcomes: impl IntoIterator<Item = (ExitCode, T, String, String)>,
) -> CliResponse {
    #[derive(Serialize)]
    struct Aggregate<T> {
        schema_version: u32,
        exit_code: i32,
        passed: bool,
        targets: Vec<T>,
    }

    let mut response = CliResponse {
        exit_code: ExitCode::Success,
        stdout: String::new(),
        stderr: String::new(),
    };
    let mut targets = Vec::new();
    for (code, report, stdout, stderr) in outcomes {
        record_exit(&mut response.exit_code, code);
        match format {
            VerifyFormat::Human => {
                response.stdout.push_str(&stdout);
                response.stderr.push_str(&stderr);
            }
            VerifyFormat::Json => targets.push(report),
        }
    }

    if format == VerifyFormat::Json {
        let report = Aggregate {
            schema_version: 1,
            exit_code: response.exit_code.as_i32(),
            passed: response.exit_code == ExitCode::Success,
            targets,
        };
        response.stdout = serde_json::to_string_pretty(&report).expect("reports are serializable");
    }
    response
}

fn record_exit(aggregate: &mut ExitCode, target: ExitCode) {
    if *aggregate == ExitCode::Success {
        *aggregate = target;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_respects_target_order_and_keeps_first_failure() {
        let outcomes = [
            (
                ExitCode::Success,
                "Counter",
                "Counter passed\n".to_owned(),
                String::new(),
            ),
            (
                ExitCode::ConformanceFailure,
                "Second",
                String::new(),
                "Second failed\n".to_owned(),
            ),
            (
                ExitCode::RuntimeOrIpcError,
                "Third",
                String::new(),
                "Third failed\n".to_owned(),
            ),
        ];

        let human = render_outcomes(VerifyFormat::Human, outcomes.clone());
        assert_eq!(human.exit_code, ExitCode::ConformanceFailure);
        assert_eq!(human.stdout, "Counter passed\n");
        assert_eq!(human.stderr, "Second failed\nThird failed\n");

        let json = render_outcomes(VerifyFormat::Json, outcomes);
        let report: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(report["exit_code"], 3);
        assert_eq!(report["passed"], false);
        assert_eq!(
            report["targets"],
            serde_json::json!(["Counter", "Second", "Third"])
        );
    }
}
