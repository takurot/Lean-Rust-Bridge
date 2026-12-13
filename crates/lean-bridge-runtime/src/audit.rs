//! Structured Lean AuditReport schema v1 parser and Exit 2 vs Exit 6 classifier.

use crate::oracle::ExitCode;
use crate::strict_json::{parse_strict, StrictJsonError};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;
use thiserror::Error;

/// Expected schema version for `AuditReport`.
pub const AUDIT_SCHEMA_VERSION: u32 = 1;

/// Structured JSON report emitted by Lean `Audit.lean`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditReport {
    pub schema_version: u32,
    pub target: String,
    pub lean_version: String,
    pub passed: bool,
    pub allowed_axioms: Vec<String>,
    pub symbols: Vec<AuditedSymbol>,
    pub violations: Vec<AuditViolation>,
}

/// Per-symbol transitive axiom audit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditedSymbol {
    pub name: String,
    pub kind: String,
    pub axioms: Vec<String>,
    pub disallowed_axioms: Vec<String>,
}

/// Execution-override or declaration violation entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditViolation {
    pub name: String,
    pub module: String,
    pub kind: String,
    pub detail: String,
}

/// Classified audit outcome for valid `AuditReport` JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditVerdict {
    Passed(AuditReport),
    Failed(AuditReport),
}

impl AuditVerdict {
    /// Returns the exit code corresponding to this audit verdict (`0` or `2`).
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Passed(_) => ExitCode::Success,
            Self::Failed(_) => ExitCode::ProofAuditFailure,
        }
    }
}

/// Errors indicating missing, unparseable, or contradictory audit execution output (Exit 6).
#[derive(Debug, Error)]
pub enum AuditExecutionError {
    #[error("audit output JSON error: {0}")]
    Json(#[from] StrictJsonError),
    #[error("unsupported audit schema_version {0} (expected {AUDIT_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion(u32),
    #[error("audit exited with {exit_code:?} and missing/empty output; stderr={stderr}")]
    MissingOutput {
        exit_code: Option<i32>,
        stderr: String,
    },
    #[error(
        "contradictory audit result: exit_code={exit_code:?} but passed=true; stderr={stderr}"
    )]
    ContradictoryStatus {
        exit_code: Option<i32>,
        stderr: String,
    },
    #[error("unexpected audit exit code {exit_code:?}; stderr={stderr}")]
    UnexpectedExitCode {
        exit_code: Option<i32>,
        stderr: String,
    },
    #[error("failed to execute lake/audit: {0}")]
    Io(#[from] std::io::Error),
}

impl AuditExecutionError {
    /// Missing or corrupted audit results map to `ExitCode::RuntimeOrIpcError` (6).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::RuntimeOrIpcError
    }
}

/// Outcome of running `lake build audit` followed by `audit` in a Lean `spec` directory.
#[derive(Debug)]
pub enum LakeAuditOutcome {
    BuildFailed { stderr: String },
    Audited(AuditVerdict),
    ExecutionError(AuditExecutionError),
}

impl LakeAuditOutcome {
    /// Maps the combined Lake build + Audit run outcome to `ExitCode` (`0`, `2`, or `6`).
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::BuildFailed { .. } => ExitCode::ProofAuditFailure,
            Self::Audited(v) => v.exit_code(),
            Self::ExecutionError(e) => e.exit_code(),
        }
    }
}

/// Classifies an already-executed `audit` process output into Exit 0, Exit 2, or Exit 6.
pub fn classify_audit_execution(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<AuditVerdict, AuditExecutionError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(AuditExecutionError::MissingOutput {
            exit_code,
            stderr: stderr.to_owned(),
        });
    }
    let report: AuditReport = parse_strict(trimmed)?;
    if report.schema_version != AUDIT_SCHEMA_VERSION {
        return Err(AuditExecutionError::UnsupportedSchemaVersion(
            report.schema_version,
        ));
    }

    match (exit_code, report.passed) {
        (Some(0), true) => Ok(AuditVerdict::Passed(report)),
        (Some(0) | Some(2), false) => Ok(AuditVerdict::Failed(report)),
        (_, true) => Err(AuditExecutionError::ContradictoryStatus {
            exit_code,
            stderr: stderr.to_owned(),
        }),
        (_, false) => Err(AuditExecutionError::UnexpectedExitCode {
            exit_code,
            stderr: stderr.to_owned(),
        }),
    }
}

/// Runs `lake build` and executes `audit` in `spec_dir`.
///
/// When `audit_bin` is provided, builds `Generated.Audit` (triggering kernel goal
/// type-checking and recompiling project `.olean`s without re-linking the 270 MB
/// interpreter binary) and runs `lake env <audit_bin>` in `spec_dir`.
pub fn run_lake_audit(spec_dir: &Path, audit_bin: Option<&Path>) -> LakeAuditOutcome {
    let build_target = if audit_bin.is_some() {
        "Generated.Audit"
    } else {
        "audit"
    };
    let build = match Command::new("lake")
        .args(["build", build_target])
        .current_dir(spec_dir)
        .output()
    {
        Ok(out) => out,
        Err(e) => return LakeAuditOutcome::ExecutionError(AuditExecutionError::Io(e)),
    };

    if !build.status.success() {
        return LakeAuditOutcome::BuildFailed {
            stderr: String::from_utf8_lossy(&build.stderr).into_owned(),
        };
    }

    let run = match audit_bin {
        Some(bin) => Command::new("lake")
            .arg("env")
            .arg(bin)
            .current_dir(spec_dir)
            .output(),
        None => Command::new("lake")
            .args(["exe", "audit"])
            .current_dir(spec_dir)
            .output(),
    };

    let out = match run {
        Ok(out) => out,
        Err(e) => return LakeAuditOutcome::ExecutionError(AuditExecutionError::Io(e)),
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    match classify_audit_execution(out.status.code(), &stdout, &stderr) {
        Ok(verdict) => LakeAuditOutcome::Audited(verdict),
        Err(err) => LakeAuditOutcome::ExecutionError(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report(passed: bool) -> String {
        format!(
            r#"{{"schema_version":1,"target":"Counter","lean_version":"4.34.1","passed":{passed},"allowed_axioms":["propext","Classical.choice","Quot.sound"],"symbols":[{{"name":"Spec.init_ok","kind":"theorem","axioms":["propext"],"disallowed_axioms":[]}}],"violations":[]}}"#
        )
    }

    #[test]
    fn classifies_pass_fail_and_missing_corrupt_outputs() {
        let ok = classify_audit_execution(Some(0), &sample_report(true), "").unwrap();
        assert_eq!(ok.exit_code(), ExitCode::Success);

        let fail_exit2 = classify_audit_execution(Some(2), &sample_report(false), "").unwrap();
        assert_eq!(fail_exit2.exit_code(), ExitCode::ProofAuditFailure);

        let fail_exit0 = classify_audit_execution(Some(0), &sample_report(false), "").unwrap();
        assert_eq!(fail_exit0.exit_code(), ExitCode::ProofAuditFailure);

        // Contradictory: non-zero exit with passed=true -> Exit 6
        let contra = classify_audit_execution(Some(2), &sample_report(true), "oops").unwrap_err();
        assert_eq!(contra.exit_code(), ExitCode::RuntimeOrIpcError);

        // Signal killed with passed=false -> Exit 6
        let sig = classify_audit_execution(None, &sample_report(false), "killed").unwrap_err();
        assert_eq!(sig.exit_code(), ExitCode::RuntimeOrIpcError);

        // Missing output -> Exit 6
        let empty = classify_audit_execution(Some(0), "   ", "").unwrap_err();
        assert_eq!(empty.exit_code(), ExitCode::RuntimeOrIpcError);

        // Duplicate key -> Exit 6
        let dup = r#"{"schema_version":1,"schema_version":1,"target":"Counter","lean_version":"4.34.1","passed":true,"allowed_axioms":[],"symbols":[],"violations":[]}"#;
        let dup_err = classify_audit_execution(Some(0), dup, "").unwrap_err();
        assert_eq!(dup_err.exit_code(), ExitCode::RuntimeOrIpcError);

        // Wrong schema version -> Exit 6
        let v2 = r#"{"schema_version":2,"target":"Counter","lean_version":"4.34.1","passed":true,"allowed_axioms":[],"symbols":[],"violations":[]}"#;
        let v2_err = classify_audit_execution(Some(0), v2, "").unwrap_err();
        assert_eq!(v2_err.exit_code(), ExitCode::RuntimeOrIpcError);
    }

    #[test]
    fn lake_audit_outcome_maps_exit_codes_and_handles_missing_dir() {
        assert_eq!(
            LakeAuditOutcome::BuildFailed {
                stderr: "err".into()
            }
            .exit_code(),
            ExitCode::ProofAuditFailure
        );
        let missing_base = crate::test_support::TestTempDir::new("audit-missing");
        let missing = run_lake_audit(&missing_base.path().join("definitely-missing-dir"), None);
        assert_eq!(missing.exit_code(), ExitCode::RuntimeOrIpcError);
    }
}
