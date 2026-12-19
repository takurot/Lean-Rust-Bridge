use crate::verify::VerifyReport;
use crate::CliError;
use lean_bridge_runtime::record::{verify_completion_record, UncoveredReport, UncoveredScanStatus};
use lean_bridge_runtime::strict_json::parse_strict;
use serde::de::DeserializeOwned;
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub(crate) fn run(path: &Path, target: Option<&str>) -> Result<String, CliError> {
    let verify: VerifyReport = load(path)?;
    let (Some(id), Some(digest)) = (verify.target.as_deref(), verify.ir_digest.as_deref()) else {
        return Err(CliError::Usage(
            "verification record has no target or IR digest".to_owned(),
        ));
    };
    if target.is_some_and(|target| id != target) {
        return Err(CliError::Usage(format!(
            "the verification record is for target '{id}'"
        )));
    }
    if verify.schema_version != 1 || !verify.passed || verify.exit_code != 0 {
        return Err(CliError::Usage(
            "uncovered inputs require a successful verification record".to_owned(),
        ));
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let observations: UncoveredReport = load(&dir.join("uncovered.json")).map_err(|err| {
        CliError::Usage(format!("coverage observations unavailable. Run verify with LEAN_BRIDGE_RECORD_UNCOVERED=1. {err}"))
    })?;
    let completion =
        verify_completion_record(&dir.join("completion.json"), id, &verify.run_id, digest)
            .map_err(|err| CliError::Usage(err.to_string()))?;
    if observations.schema_version != 1
        || observations.target_id != id
        || observations.run_id != verify.run_id
        || observations.ir_digest != digest
        || !completion.passed
        || completion.exit_code != 0
    {
        return Err(CliError::Usage(
            "coverage observations do not match a successful run".to_owned(),
        ));
    }
    let scope = verify
        .conformance
        .as_ref()
        .and_then(|summary| summary.coverage.as_ref())
        .filter(|coverage| completion.coverage.as_ref() == Some(*coverage))
        .ok_or_else(|| {
            CliError::Usage("verification and completion coverage records do not match".to_owned())
        })?;
    if observations.configured_pairs != scope.domain_scope.configured_input_space {
        return Err(CliError::Usage(
            "coverage observations use a different configured input space".to_owned(),
        ));
    }
    let configured = observations
        .configured_pairs
        .as_deref()
        .and_then(|count| count.parse::<u128>().ok());
    let scanned = observations.scanned_pairs as u128;
    let totals_valid = match observations.scan_status {
        UncoveredScanStatus::Complete => {
            configured == Some(scanned)
                && observations
                    .missing_pairs
                    .zip(observations.invariant_excluded_pairs)
                    .is_some_and(|(missing, excluded)| {
                        missing >= observations.missing_examples.len()
                            && (missing as u128 + excluded as u128) <= scanned
                    })
        }
        UncoveredScanStatus::ScanLimit => {
            configured.is_some_and(|total| scanned < total)
                && observations.missing_pairs.is_none()
                && observations.invariant_excluded_pairs.is_none()
        }
        UncoveredScanStatus::EnumerationUnavailable => {
            scanned == 0
                && observations.missing_pairs.is_none()
                && observations.invariant_excluded_pairs.is_none()
                && observations.missing_examples.is_empty()
        }
    };
    if !totals_valid {
        return Err(CliError::Usage(
            "coverage observations contain inconsistent scan totals".to_owned(),
        ));
    }
    Ok(serde_json::to_string_pretty(&observations).expect("serializable coverage observations"))
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<T, CliError> {
    const READ_LIMIT: u64 = 4 * 1024 * 1024;
    let invalid =
        |reason: &dyn std::fmt::Display| CliError::Usage(format!("{}: {reason}", path.display()));
    let mut raw = String::new();
    File::open(path)
        .map_err(|err| invalid(&err))?
        .take(READ_LIMIT + 1)
        .read_to_string(&mut raw)
        .map_err(|err| invalid(&err))?;
    if raw.len() as u64 > READ_LIMIT {
        return Err(invalid(&"coverage record exceeds the size limit"));
    }
    parse_strict(&raw).map_err(|err| invalid(&err))
}
