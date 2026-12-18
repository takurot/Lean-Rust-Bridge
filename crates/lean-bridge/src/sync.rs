//! End-to-end `lean-bridge sync [--check]` pipeline orchestration.

use crate::cargo_meta::{resolve_cargo_lib, CargoMetaError};
use crate::config::{ConfigError, LoadedConfig};
use crate::extract::{
    extract_from_file_with_lengths, validate_config_against_ir, ExtractContext, ExtractError,
    ExtractedTarget,
};
use crate::ir::normalize_source_rel_path;
use crate::lean_gen::{generate_lean_bundle, LeanGenError};
use crate::sync_engine::{
    execute_sync, ManagedDirScan, MarkerKind, SyncEngineError, SyncPlan, SyncReport,
};
use lean_bridge_runtime::oracle::ExitCode;
use std::collections::BTreeMap;
use std::path::PathBuf;
use thiserror::Error;

/// Options for `lean-bridge sync [--check]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOptions {
    pub config_path: PathBuf,
    pub check: bool,
}

/// Successful `sync` or `sync --check` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub ir_digest: String,
    pub report: SyncReport,
    pub summary: String,
}

/// Errors raised during `lean-bridge sync [--check]`.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    CargoMeta(#[from] CargoMetaError),
    #[error(transparent)]
    Extract(#[from] ExtractError),
    #[error(transparent)]
    LeanGen(#[from] LeanGenError),
    #[error(transparent)]
    SyncEngine(#[from] SyncEngineError),
    #[error("invalid project.lean_dir '{0}': must be a safe workspace-relative directory")]
    InvalidLeanDir(String),
}

impl SyncError {
    /// Maps drift (`1`), config/syntax/collision (`4`), and runtime/I/O errors (`6`).
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Config(e) => e.exit_code(),
            Self::CargoMeta(e) => e.exit_code(),
            Self::Extract(e) => e.exit_code(),
            Self::LeanGen(e) => e.exit_code(),
            Self::SyncEngine(e) => e.exit_code(),
            Self::InvalidLeanDir(_) => ExitCode::ConfigOrSyntaxError,
        }
    }
}

/// Runs config load, cargo resolution, Rust AST extraction, Lean generation, and deterministic file sync.
pub fn run_sync(opts: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    let loaded = LoadedConfig::load_from_file(&opts.config_path)?;
    run_sync_target(&loaded, opts.check)
}

pub(crate) fn run_sync_target(
    loaded: &LoadedConfig,
    check: bool,
) -> Result<SyncOutcome, SyncError> {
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
    run_sync_loaded(loaded, &extracted, check)
}

/// Runs Lean generation and deterministic sync using an already-loaded config and extracted IR.
pub(crate) fn run_sync_loaded(
    loaded: &LoadedConfig,
    extracted: &ExtractedTarget,
    check: bool,
) -> Result<SyncOutcome, SyncError> {
    let bundle = generate_lean_bundle(&extracted.ir, &extracted.ir_digest)?;
    let lean_dir_norm = if loaded.config.project.lean_dir.trim() == "." {
        ".".to_owned()
    } else {
        normalize_source_rel_path(&loaded.config.project.lean_dir)
            .map_err(|_| SyncError::InvalidLeanDir(loaded.config.project.lean_dir.clone()))?
    };

    let managed_files = bundle
        .managed_files
        .into_iter()
        .map(|(rel, file)| (prefix_lean_dir(&lean_dir_norm, &rel), file))
        .collect::<BTreeMap<_, _>>();
    let scaffold_files = bundle
        .scaffold_files
        .into_iter()
        .map(|(rel, file)| (prefix_lean_dir(&lean_dir_norm, &rel), file))
        .collect::<BTreeMap<_, _>>();

    let plan = SyncPlan {
        base_dir: loaded.base_dir.clone(),
        managed_files,
        scaffold_files,
        managed_dirs: vec![ManagedDirScan {
            rel_dir: prefix_lean_dir(&lean_dir_norm, "Generated"),
            marker_kind: MarkerKind::Lean,
        }],
    };

    let report = execute_sync(&plan, check)?;
    let summary = format!(
        "ir_digest={}\n{}",
        extracted.ir_digest,
        report.format_summary(check)
    );
    Ok(SyncOutcome {
        ir_digest: extracted.ir_digest.clone(),
        report,
        summary,
    })
}

fn prefix_lean_dir(lean_dir_norm: &str, rel_subpath: &str) -> String {
    if lean_dir_norm == "." {
        rel_subpath.to_owned()
    } else {
        format!("{lean_dir_norm}/{rel_subpath}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_engine::SyncReport;

    #[test]
    fn maps_sync_errors_to_expected_exit_codes_and_normalizes_lean_dir_prefix() {
        assert_eq!(prefix_lean_dir(".", "Generated/A.lean"), "Generated/A.lean");
        assert_eq!(
            prefix_lean_dir("spec", "Generated/A.lean"),
            "spec/Generated/A.lean"
        );

        let dir_err = SyncError::InvalidLeanDir("../spec".to_owned());
        assert_eq!(dir_err.exit_code(), ExitCode::ConfigOrSyntaxError);

        let drift_err = SyncError::from(SyncEngineError::Drift {
            report: Box::new(SyncReport {
                missing_managed: vec!["spec/Generated/Counter.lean".to_owned()],
                ..Default::default()
            }),
        });
        assert_eq!(drift_err.exit_code(), ExitCode::Drift);

        let gen_err = SyncError::from(LeanGenError::CyclicTypes("State".to_owned()));
        assert_eq!(gen_err.exit_code(), ExitCode::ConfigOrSyntaxError);

        let missing_base = lean_bridge_runtime::test_support::TestTempDir::new("p1-3-sync-missing");
        let missing_cfg = run_sync(&SyncOptions {
            config_path: missing_base.path().join("does-not-exist.toml"),
            check: true,
        })
        .unwrap_err();
        assert_eq!(missing_cfg.exit_code(), ExitCode::ConfigOrSyntaxError);
    }
}
