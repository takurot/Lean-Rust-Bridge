//! End-to-end `lean-bridge gen-tests [--check]` pipeline orchestration.

use crate::cargo_meta::{resolve_cargo_lib, CargoMetaError};
use crate::config::{ConfigError, LoadedConfig};
use crate::extract::{
    extract_from_file_with_lengths, validate_config_against_ir, ExtractContext, ExtractError,
    ExtractedTarget,
};
use crate::ir::normalize_source_rel_path;
use crate::sync_engine::{
    execute_sync_ignoring, ManagedDirScan, MarkerKind, SyncEngineError, SyncPlan, SyncReport,
};
use crate::test_gen::{generate_rust_test_file, TestGenError};
use lean_bridge_runtime::oracle::ExitCode;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use thiserror::Error;

/// Options for `lean-bridge gen-tests [--check]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenTestsOptions {
    pub config_path: PathBuf,
    pub check: bool,
}

/// Successful `gen-tests` or `gen-tests --check` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenTestsOutcome {
    pub ir_digest: String,
    pub report: SyncReport,
    pub summary: String,
}

/// Errors raised during `lean-bridge gen-tests [--check]`.
#[derive(Debug, Error)]
pub enum GenTestsError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    CargoMeta(#[from] CargoMetaError),
    #[error(transparent)]
    Extract(#[from] ExtractError),
    #[error(transparent)]
    TestGen(#[from] TestGenError),
    #[error(transparent)]
    SyncEngine(#[from] SyncEngineError),
    #[error(
        "invalid project.generated_tests_path '{0}': must be a safe workspace-relative .rs path"
    )]
    InvalidGeneratedTestsPath(String),
}

impl GenTestsError {
    /// Maps drift (`1`), config/syntax/collision (`4`), and runtime/I/O errors (`6`).
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Config(e) => e.exit_code(),
            Self::CargoMeta(e) => e.exit_code(),
            Self::Extract(e) => e.exit_code(),
            Self::TestGen(e) => e.exit_code(),
            Self::SyncEngine(e) => e.exit_code(),
            Self::InvalidGeneratedTestsPath(_) => ExitCode::ConfigOrSyntaxError,
        }
    }
}

/// Generates or checks `project.generated_tests_path` from `lean-bridge.toml` and the Rust AST.
pub fn run_gen_tests(opts: &GenTestsOptions) -> Result<GenTestsOutcome, GenTestsError> {
    let loaded = LoadedConfig::load_from_file(&opts.config_path)?;
    run_gen_tests_target(&loaded, opts.check, &BTreeSet::new())
}

pub(crate) fn run_gen_tests_target(
    loaded: &LoadedConfig,
    check: bool,
    known_tests: &BTreeSet<String>,
) -> Result<GenTestsOutcome, GenTestsError> {
    let cargo = resolve_cargo_lib(&loaded.resolved.rust_manifest)?;

    let ctx = ExtractContext {
        target_id: loaded.config.target.id.clone(),
        crate_name: cargo.lib_name,
        module: loaded.config.target.module.clone(),
        source_rel_path: loaded.config.target.source.clone(),
    };
    let extracted = extract_from_file_with_lengths(
        &loaded.resolved.target_source,
        &ctx,
        &loaded.config.generation.max_lengths,
    )?;
    validate_config_against_ir(loaded, &extracted)?;
    run_gen_tests_loaded(loaded, &extracted, check, known_tests)
}

/// Generates or checks `project.generated_tests_path` using an already-loaded config and extracted IR.
pub(crate) fn run_gen_tests_loaded(
    loaded: &LoadedConfig,
    extracted: &ExtractedTarget,
    check: bool,
    known_tests: &BTreeSet<String>,
) -> Result<GenTestsOutcome, GenTestsError> {
    let gen_path_norm = normalize_source_rel_path(&loaded.config.project.generated_tests_path)
        .map_err(|_| {
            GenTestsError::InvalidGeneratedTestsPath(
                loaded.config.project.generated_tests_path.clone(),
            )
        })?;
    if !gen_path_norm.ends_with(".rs") {
        return Err(GenTestsError::InvalidGeneratedTestsPath(
            loaded.config.project.generated_tests_path.clone(),
        ));
    }

    let generated_file =
        generate_rust_test_file(&extracted.ir, &extracted.ir_digest, &loaded.config)?;

    let mut managed_files = BTreeMap::new();
    managed_files.insert(gen_path_norm.clone(), generated_file);

    // Only scan the parent directory when generated_tests_path sits in a subdirectory (never crawl ".").
    let managed_dirs = build_managed_dirs(&gen_path_norm);

    let plan = SyncPlan {
        base_dir: loaded.base_dir.clone(),
        managed_files,
        scaffold_files: BTreeMap::new(),
        managed_dirs,
    };

    let report = execute_sync_ignoring(&plan, check, known_tests)?;
    let summary = format!(
        "ir_digest={}\n{}",
        extracted.ir_digest,
        report.format_summary(check)
    );
    Ok(GenTestsOutcome {
        ir_digest: extracted.ir_digest.clone(),
        report,
        summary,
    })
}

fn build_managed_dirs(gen_path_norm: &str) -> Vec<ManagedDirScan> {
    match gen_path_norm.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => vec![ManagedDirScan {
            rel_dir: parent.to_owned(),
            marker_kind: MarkerKind::Rust,
        }],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_engine::SyncReport;

    #[test]
    fn builds_managed_dirs_without_crawling_workspace_root() {
        assert_eq!(
            build_managed_dirs("tests/lean_bridge_generated.rs"),
            vec![ManagedDirScan {
                rel_dir: "tests".to_owned(),
                marker_kind: MarkerKind::Rust,
            }]
        );
        assert_eq!(
            build_managed_dirs("crates/demo/tests/lean_bridge_generated.rs"),
            vec![ManagedDirScan {
                rel_dir: "crates/demo/tests".to_owned(),
                marker_kind: MarkerKind::Rust,
            }]
        );
        assert!(build_managed_dirs("lean_bridge_generated.rs").is_empty());
    }

    #[test]
    fn maps_gen_tests_errors_to_expected_exit_codes() {
        let invalid_path = GenTestsError::InvalidGeneratedTestsPath("../bad.rs".to_owned());
        assert_eq!(invalid_path.exit_code(), ExitCode::ConfigOrSyntaxError);

        let drift_err = GenTestsError::from(SyncEngineError::Drift {
            report: Box::new(SyncReport {
                missing_managed: vec!["tests/lean_bridge_generated.rs".to_owned()],
                ..Default::default()
            }),
        });
        assert_eq!(drift_err.exit_code(), ExitCode::Drift);

        let test_gen_err = GenTestsError::from(TestGenError::CyclicTypes("State".to_owned()));
        assert_eq!(test_gen_err.exit_code(), ExitCode::ConfigOrSyntaxError);

        let missing_base =
            lean_bridge_runtime::test_support::TestTempDir::new("p1-5b-gen-tests-missing");
        let missing_cfg = run_gen_tests(&GenTestsOptions {
            config_path: missing_base.path().join("missing.toml"),
            check: true,
        })
        .unwrap_err();
        assert_eq!(missing_cfg.exit_code(), ExitCode::ConfigOrSyntaxError);
    }
}
