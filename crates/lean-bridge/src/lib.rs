//! CLI and code generation tools for Lean-Rust-Bridge.

pub mod cargo_meta;
pub mod config;
mod coverage_cmd;
mod doctor;
pub mod extract;
pub mod gen_tests;
pub mod ident;
pub mod init;
pub mod ir;
mod junit;
pub mod lean_gen;
mod lean_repro;
mod multi_target;
mod mutate;
mod promote;
pub mod replay;
pub mod spec_guard;
pub mod sync;
pub mod sync_engine;
pub mod test_gen;
mod transpile;
pub mod verify;
mod verify_diff;

use crate::cargo_meta::CargoMetaError;
use crate::config::ConfigError;
use crate::extract::ExtractError;
use crate::gen_tests::{run_gen_tests, GenTestsError, GenTestsOptions};
use crate::init::{run_init, InitError, InitOptions};
use crate::replay::{run_replay, ReplayOptions};
use crate::spec_guard::{run_spec_guard, SpecGuardOptions};
use crate::sync::{run_sync, SyncError, SyncOptions};
use crate::verify::{run_verify, VerifyFormat, VerifyOptions};
use clap::{error::ErrorKind, Parser, Subcommand, ValueEnum};
use lean_bridge_runtime::oracle::ExitCode;
use std::ffi::OsString;
use std::path::PathBuf;
use thiserror::Error;

/// Top-level `lean-bridge` CLI definition.
#[derive(Debug, Parser)]
#[command(
    name = "lean-bridge",
    version,
    about = "Bridge formally verified Lean 4 reference models with Rust implementations"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

/// Output formats exposed by the verify subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum VerifyOutputFormat {
    Human,
    Json,
    Junit,
}

impl VerifyOutputFormat {
    fn report_format(self) -> VerifyFormat {
        match self {
            Self::Human => VerifyFormat::Human,
            Self::Json | Self::Junit => VerifyFormat::Json,
        }
    }
}

/// Read-only actions on verification reports.
#[derive(Debug, Subcommand)]
pub enum VerifyAction {
    /// Compare two saved verify JSON reports.
    Diff {
        baseline: PathBuf,
        current: PathBuf,
        #[arg(long, value_enum, default_value_t = VerifyFormat::Human)]
        format: VerifyFormat,
    },
}

/// Supported CLI subcommands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Initialize Lake configuration, pinned lean-toolchain, and starter lean-bridge.toml.
    Init {
        /// Exact Lean 4 version (e.g., 4.34.1 or leanprover/lean4:v4.34.1).
        #[arg(long = "lean-version", value_name = "VERSION")]
        lean_version: String,
        /// Target project directory (defaults to current directory).
        #[arg(long, value_name = "DIR", default_value = ".")]
        dir: PathBuf,
    },
    /// Extract Rust target IR, generate Lean artifacts, and sync or verify managed files.
    Sync {
        /// Check for drift or extra managed files without writing anything (exits 1 on drift).
        #[arg(long)]
        check: bool,
        /// Path to lean-bridge.toml (defaults to ./lean-bridge.toml).
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Generate or verify the Rust integration test harness (tests/lean_bridge_generated.rs).
    GenTests {
        /// Check for drift or extra managed Rust test files without writing anything (exits 1 on drift).
        #[arg(long)]
        check: bool,
        /// Path to lean-bridge.toml (defaults to ./lean-bridge.toml).
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Run all 5 verification gates sequentially and emit human, JSON, or JUnit output.
    #[command(args_conflicts_with_subcommands = true)]
    Verify {
        #[command(subcommand)]
        action: Option<VerifyAction>,
        /// Output format (`human`, `json`, or `junit`).
        #[arg(long, value_enum, default_value_t = VerifyOutputFormat::Human)]
        format: VerifyOutputFormat,
        /// Override `[verification].seed` for conformance testing without causing drift.
        #[arg(long, value_name = "U64")]
        seed: Option<String>,
        /// Verify only this configured target ID.
        #[arg(long, value_name = "ID")]
        target: Option<String>,
        /// Path to lean-bridge.toml (defaults to ./lean-bridge.toml).
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Measure which intentional Rust source changes conformance detects.
    Mutate {
        /// TOML file specifying exact source replacements.
        #[arg(long)]
        plan: PathBuf,
        #[arg(long, value_enum, default_value_t = VerifyFormat::Human)]
        format: VerifyFormat,
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
        #[arg(long, value_name = "ID")]
        target: Option<String>,
        /// Copy this directory to preserve relative path dependencies and workspace layout.
        #[arg(long, value_name = "DIR")]
        workspace_root: Option<PathBuf>,
        #[arg(long, value_name = "U64")]
        seed: Option<String>,
    },
    /// Replay a saved counterexample `case.json` against the current target & spec.
    Replay {
        /// Path to a saved `case.json` artifact produced by `verify` or `replay`.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Output format (`human` or `json`).
        #[arg(long, value_enum, default_value_t = VerifyFormat::Human)]
        format: VerifyFormat,
        /// Path to lean-bridge.toml (defaults to ./lean-bridge.toml).
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Print a Lean snippet that evaluates a saved counterexample.
    LeanRepro {
        /// Path to a saved case.json.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Path to lean-bridge.toml (defaults to ./lean-bridge.toml).
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Guard approved specifications, fixtures, build TCB, and CI governance against unauthorized changes.
    SpecGuard {
        /// Base Git reference to diff against (e.g., `origin/main` or commit SHA).
        #[arg(long = "base-ref", value_name = "REF")]
        base_ref: String,
        /// Allow modified protected spec/config/TCB files after human approval (still enforces drift & audit).
        #[arg(long = "allow-approved-spec-changes")]
        allow_approved_spec_changes: bool,
        /// Output format (`human` or `json`).
        #[arg(long, value_enum, default_value_t = VerifyFormat::Human)]
        format: VerifyFormat,
        /// Path to lean-bridge.toml (defaults to ./lean-bridge.toml).
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Read bounded observations of untested input pairs from a completed verify run.
    Coverage {
        #[arg(long, required = true)]
        uncovered: bool,
        /// Path to the selected target's persisted verify.json.
        #[arg(long, value_name = "VERIFY_JSON")]
        run: PathBuf,
        /// Require this target ID in the saved run.
        #[arg(long, value_name = "ID")]
        target: Option<String>,
    },
    /// Diagnose toolchains, configuration, fixed cases, and generated files.
    Doctor {
        #[arg(long, value_enum, default_value_t = VerifyFormat::Human)]
        format: VerifyFormat,
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
    },
    /// Review or append a regression fixture from a saved counterexample.
    Promote {
        #[arg(value_name = "FILE")]
        file: PathBuf,
        #[arg(long, value_name = "PATH", default_value = "lean-bridge.toml")]
        config: PathBuf,
        #[arg(long, conflicts_with_all = ["approve", "expected_file"], required_unless_present = "approve")]
        dry_run: bool,
        #[arg(long, requires = "expected_file")]
        approve: bool,
        #[arg(long, value_name = "JSON", requires = "approve")]
        expected_file: Option<PathBuf>,
    },
    /// Translate a supported Lean definition and compare Lean with the compiled Rust result.
    Transpile {
        #[arg(long, value_name = "DIR")]
        lean_dir: PathBuf,
        #[arg(long, value_name = "MODULE")]
        module: String,
        #[arg(long, value_name = "NAME")]
        definition: String,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long)]
        json: bool,
    },
    /// Print CLI version.
    Version,
    /// Print CLI and phase status information.
    Info,
}

/// Errors raised by `lean-bridge` CLI helpers.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("Rust syntax parse error: {0}")]
    Syntax(#[from] syn::Error),
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    CargoMeta(#[from] CargoMetaError),
    #[error(transparent)]
    Init(#[from] InitError),
    #[error(transparent)]
    Extract(#[from] ExtractError),
    #[error(transparent)]
    Sync(#[from] SyncError),
    #[error(transparent)]
    GenTests(#[from] GenTestsError),
    #[error("{message}")]
    MultiTargetFailure { code: ExitCode, message: String },
    #[error("{message}")]
    VerifyFailure { code: ExitCode, message: String },
    #[error("{message}")]
    ReplayFailure { code: ExitCode, message: String },
    #[error("{message}")]
    SpecGuardFailure { code: ExitCode, message: String },
}

/// Complete CLI invocation response preserving exact stdout, stderr, and exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliResponse {
    pub exit_code: ExitCode,
    pub stdout: String,
    pub stderr: String,
}

impl CliError {
    /// Maps CLI and subcommand errors to `docs/SPEC.md` §8 exit codes (`1`..=`7`) plus `8` for `spec-guard`.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Syntax(_) | Self::Usage(_) => ExitCode::ConfigOrSyntaxError,
            Self::Config(e) => e.exit_code(),
            Self::CargoMeta(e) => e.exit_code(),
            Self::Init(e) => e.exit_code(),
            Self::Extract(e) => e.exit_code(),
            Self::Sync(e) => e.exit_code(),
            Self::GenTests(e) => e.exit_code(),
            Self::MultiTargetFailure { code, .. }
            | Self::VerifyFailure { code, .. }
            | Self::ReplayFailure { code, .. }
            | Self::SpecGuardFailure { code, .. } => *code,
        }
    }
}

/// Smoke-checks `syn` parsing compatibility for AST annotation discovery.
pub fn count_annotated_items(rust_source: &str) -> Result<usize, CliError> {
    let file = syn::parse_file(rust_source)?;
    let count = file
        .items
        .iter()
        .filter(|item| {
            let attrs = match item {
                syn::Item::Struct(s) => &s.attrs,
                syn::Item::Enum(e) => &e.attrs,
                syn::Item::Fn(f) => &f.attrs,
                _ => return false,
            };
            attrs.iter().any(|attr| attr.path().is_ident("doc"))
        })
        .count();
    Ok(count)
}

/// Parses arguments with `clap` (mapping usage errors to Exit 4 instead of Exit 2) and returns [`CliResponse`].
pub fn run_cli_with_exit<I, S>(args: I) -> CliResponse
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let raw: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(raw) {
        Ok(cli) => cli,
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                return CliResponse {
                    exit_code: ExitCode::Success,
                    stdout: err.to_string(),
                    stderr: String::new(),
                };
            }
            _ => {
                return CliResponse {
                    exit_code: ExitCode::ConfigOrSyntaxError,
                    stdout: String::new(),
                    stderr: err.to_string(),
                };
            }
        },
    };

    if let Commands::Verify {
        action: Some(action),
        ..
    } = cli.command
    {
        return verify_diff::run(action);
    }

    if let Commands::Mutate {
        plan,
        format,
        config,
        target,
        workspace_root,
        seed,
    } = cli.command
    {
        return match mutate::run(mutate::Options {
            plan,
            format,
            config,
            target,
            workspace_root,
            seed,
        }) {
            Ok(response) => response,
            Err(error) => CliResponse {
                exit_code: error.exit_code(),
                stdout: String::new(),
                stderr: error.to_string(),
            },
        };
    }

    if let Some(response) = multi_target::try_run_multi_command(&cli.command) {
        return response;
    }

    if let Commands::Verify {
        format,
        seed,
        target,
        config,
        ..
    } = cli.command
    {
        return execute_verify(config, format, seed, target);
    }

    if let Commands::Replay {
        file,
        format,
        config,
    } = cli.command
    {
        let out = run_replay(&ReplayOptions {
            case_file: file,
            config_path: config,
            format,
        });
        return CliResponse {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        };
    }

    if let Commands::SpecGuard {
        base_ref,
        allow_approved_spec_changes,
        format,
        config,
    } = cli.command
    {
        let out = run_spec_guard(&SpecGuardOptions {
            config_path: config,
            base_ref,
            allow_approved_spec_changes,
            format,
        });
        return CliResponse {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        };
    }

    if let Commands::Doctor { config, format } = cli.command {
        return doctor::run(&config, format);
    }

    match run_parsed_non_verify(cli.command) {
        Ok(stdout) => CliResponse {
            exit_code: ExitCode::Success,
            stdout,
            stderr: String::new(),
        },
        Err(err) => CliResponse {
            exit_code: err.exit_code(),
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
}

/// Parses arguments with `clap` (mapping usage errors to Exit 4 instead of Exit 2) and runs command.
pub fn run_cli<I, S>(args: I) -> Result<String, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let raw: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(raw) {
        Ok(cli) => cli,
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => return Ok(err.to_string()),
            _ => return Err(CliError::Usage(err.to_string())),
        },
    };

    if let Commands::Verify {
        action: Some(action),
        ..
    } = cli.command
    {
        let response = verify_diff::run(action);
        return if response.exit_code == ExitCode::Success {
            Ok(response.stdout)
        } else {
            Err(CliError::VerifyFailure {
                code: response.exit_code,
                message: [response.stdout, response.stderr].concat(),
            })
        };
    }

    if let Commands::Mutate {
        plan,
        format,
        config,
        target,
        workspace_root,
        seed,
    } = cli.command
    {
        let response = mutate::run(mutate::Options {
            plan,
            format,
            config,
            target,
            workspace_root,
            seed,
        })?;
        return if response.exit_code == ExitCode::Success {
            Ok(response.stdout)
        } else {
            Err(CliError::VerifyFailure {
                code: response.exit_code,
                message: response.stdout,
            })
        };
    }

    if let Some(response) = multi_target::try_run_multi_command(&cli.command) {
        return if response.exit_code == ExitCode::Success {
            Ok(response.stdout)
        } else {
            let message = [response.stdout, response.stderr].concat();
            Err(CliError::MultiTargetFailure {
                code: response.exit_code,
                message,
            })
        };
    }

    if let Commands::Verify {
        format,
        seed,
        target,
        config,
        ..
    } = cli.command
    {
        let out = execute_verify(config, format, seed, target);
        return if out.exit_code == ExitCode::Success {
            Ok(out.stdout)
        } else {
            Err(CliError::VerifyFailure {
                code: out.exit_code,
                message: if out.stdout.is_empty() {
                    out.stderr
                } else {
                    out.stdout
                },
            })
        };
    }

    if let Commands::Replay {
        file,
        format,
        config,
    } = cli.command
    {
        let out = run_replay(&ReplayOptions {
            case_file: file,
            config_path: config,
            format,
        });
        return if out.exit_code == ExitCode::Success {
            Ok(out.stdout)
        } else {
            Err(CliError::ReplayFailure {
                code: out.exit_code,
                message: if out.stdout.is_empty() {
                    out.stderr
                } else {
                    out.stdout
                },
            })
        };
    }

    if let Commands::SpecGuard {
        base_ref,
        allow_approved_spec_changes,
        format,
        config,
    } = cli.command
    {
        let out = run_spec_guard(&SpecGuardOptions {
            config_path: config,
            base_ref,
            allow_approved_spec_changes,
            format,
        });
        return if out.exit_code == ExitCode::Success {
            Ok(out.stdout)
        } else {
            Err(CliError::SpecGuardFailure {
                code: out.exit_code,
                message: if out.stdout.is_empty() {
                    out.stderr
                } else {
                    out.stdout
                },
            })
        };
    }

    run_parsed_non_verify(cli.command)
}

fn execute_verify(
    config: PathBuf,
    format: VerifyOutputFormat,
    seed: Option<String>,
    target: Option<String>,
) -> CliResponse {
    let opts = VerifyOptions {
        config_path: config,
        format: format.report_format(),
        seed_override: seed,
    };
    let out = if let Some(id) = target {
        let loaded = config::LoadedConfig::load_from_file(&opts.config_path).and_then(|loaded| {
            if loaded.config.target.id == id {
                Ok(loaded)
            } else {
                Err(multi_target::unknown_verify_target(&opts.config_path, &id))
            }
        });
        verify::run_verify_target(&opts, &verify::SystemVerifyRunner, loaded, None)
    } else {
        run_verify(&opts)
    };
    let stdout = match format {
        VerifyOutputFormat::Junit => junit::render(std::slice::from_ref(&out.report)),
        _ => out.stdout,
    };
    CliResponse {
        exit_code: out.exit_code,
        stdout,
        stderr: out.stderr,
    }
}

fn run_parsed_non_verify(command: Commands) -> Result<String, CliError> {
    match command {
        Commands::Version => Ok(format!("lean-bridge {}", env!("CARGO_PKG_VERSION"))),
        Commands::Info => Ok(format!(
            "lean-bridge {} (Phase 1+2: config, cargo metadata, init, AST extractor, IR, sync, oracle/codecs, harness, gen-tests, verify, replay, spec-guard)",
            env!("CARGO_PKG_VERSION")
        )),
        Commands::Init { lean_version, dir } => {
            let outcome = run_init(&InitOptions {
                project_dir: dir,
                lean_version,
            })?;
            Ok(outcome.guidance)
        }
        Commands::Sync { check, config } => {
            let outcome = run_sync(&SyncOptions {
                config_path: config,
                check,
            })?;
            Ok(outcome.summary)
        }
        Commands::GenTests { check, config } => {
            let outcome = run_gen_tests(&GenTestsOptions {
                config_path: config,
                check,
            })?;
            Ok(outcome.summary)
        }
        Commands::LeanRepro { file, config } => lean_repro::run(&file, &config),
        Commands::Coverage { run, target, .. } => coverage_cmd::run(&run, target.as_deref()),
        Commands::Doctor { config, format } => {
            let response = doctor::run(&config, format);
            if response.exit_code == ExitCode::Success {
                Ok(response.stdout)
            } else {
                Err(CliError::VerifyFailure {
                    code: response.exit_code,
                    message: response.stdout,
                })
            }
        }
        Commands::Promote { file, config, expected_file, .. } => {
            promote::run(&file, &config, expected_file.as_deref())
        }
        Commands::Transpile { lean_dir, module, definition, seed, json } => {
            transpile::run(&lean_dir, &module, &definition, seed, json)
        }
        Commands::Verify { .. } | Commands::Mutate { .. } | Commands::Replay { .. } | Commands::SpecGuard { .. } => {
            unreachable!("handled by caller")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syn_smoke_check_counts_counter_items() {
        let src = r#"
/// @lean_bridge model
pub struct State { pub count: u8 }
/// @lean_bridge transition
pub fn step(s: State) -> State { s }
"#;
        assert_eq!(count_annotated_items(src).unwrap(), 2);
        assert!(count_annotated_items("fn broken( {").is_err());
    }

    #[test]
    fn cli_maps_help_version_to_ok_and_usage_errors_to_exit_4() {
        assert!(run_cli(["lean-bridge", "--version"])
            .unwrap()
            .contains("lean-bridge"));
        assert!(run_cli(["lean-bridge", "--help"])
            .unwrap()
            .contains("Usage:"));
        assert!(run_cli(["lean-bridge", "info"])
            .unwrap()
            .contains("lean-bridge"));

        let bare = run_cli(["lean-bridge"]).unwrap_err();
        assert_eq!(bare.exit_code(), ExitCode::ConfigOrSyntaxError);

        let unknown = run_cli(["lean-bridge", "unknown"]).unwrap_err();
        assert_eq!(unknown.exit_code(), ExitCode::ConfigOrSyntaxError);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bad_os = OsString::from_vec(vec![0xFF, 0xFE]);
            let err = run_cli([OsString::from("lean-bridge"), bad_os]).unwrap_err();
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        }
    }
    #[test]
    fn cli_error_keeps_config_diagnostics_in_the_requested_format() {
        let temp = lean_bridge_runtime::test_support::TestTempDir::new("cli-config-error");
        let config = temp.path().join("missing.toml");
        let config = config.to_str().unwrap();
        for (command, args) in [
            ("verify", vec![]),
            ("replay", vec!["case.json"]),
            ("spec-guard", vec!["--base-ref", "HEAD"]),
        ] {
            for format in ["human", "json"] {
                let mut invocation = vec![
                    "lean-bridge",
                    command,
                    "--config",
                    config,
                    "--format",
                    format,
                ];
                invocation.extend_from_slice(&args);
                let error = run_cli(invocation).unwrap_err();
                assert_eq!(error.exit_code(), ExitCode::ConfigOrSyntaxError);
                let message = error.to_string();
                if format == "json" {
                    let report: serde_json::Value = serde_json::from_str(&message)
                        .unwrap_or_else(|e| panic!("{command}: {message}: {e}"));
                    assert_eq!(report["exit_code"], 4);
                    assert_eq!(report["failed_stage"], "config");
                } else {
                    assert!(message.contains("missing.toml"), "{command}: {message}");
                }
            }
        }
    }
}
