//! Strict JSON Lines loader and static validator for `lean-bridge/cases.jsonl`.

use crate::oracle::ExitCode;
use crate::protocol::MAX_LINE_BYTES;
use crate::strict_json::{parse_strict, StrictJsonError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// One regression fixture entry in `lean-bridge/cases.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegressionCase<WS, WE, WR> {
    #[serde(default)]
    pub name: Option<String>,
    pub state: WS,
    pub event: WE,
    pub expected: WR,
}

/// Loaded fixture paired with its 1-based JSONL line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRegressionCase<WS, WE, WR> {
    pub line_number: usize,
    pub case: RegressionCase<WS, WE, WR>,
}

/// Errors raised when loading or statically validating `cases.jsonl` (all map to Exit 4).
#[derive(Debug, Error)]
pub enum CasesError {
    #[error("failed to read cases file {path}: {reason}")]
    Io { path: PathBuf, reason: String },
    #[error("cases.jsonl must not start with a UTF-8 BOM")]
    Utf8Bom,
    #[error("cases.jsonl must contain at least one regression case")]
    EmptyCasesFile,
    #[error("cases.jsonl line {line} is blank")]
    BlankLine { line: usize },
    #[error("cases.jsonl line {line} exceeded {limit} bytes")]
    LineTooLong { line: usize, limit: usize },
    #[error("cases.jsonl line {line} strict JSON error: {source}")]
    Json {
        line: usize,
        source: StrictJsonError,
    },
    #[error("cases.jsonl line {line} referenced unknown Event tag '{tag}'")]
    UnknownEventTag { line: usize, tag: String },
    #[error("cases.jsonl must include at least one valid case for Event variant '{tag}'")]
    MissingRequiredEventTag { tag: String },
    #[error("cases.jsonl line {line} failed domain decoding: {reason}")]
    DomainDecode { line: usize, reason: String },
    #[error("cases.jsonl line {line} has invalid state according to oracle invariant `inv`")]
    InvalidPreState { line: usize },
}

impl CasesError {
    /// All fixture configuration, syntax, coverage, and invalid-state errors map to Exit 4.
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::ConfigOrSyntaxError
    }
}

/// Strictly parses `cases.jsonl` text and verifies per-Event coverage and allowed tags.
pub fn load_regression_cases_from_str<WS, WE, WR, F>(
    content: &str,
    required_event_tags: &[String],
    mut tag_of: F,
) -> Result<Vec<LoadedRegressionCase<WS, WE, WR>>, CasesError>
where
    WS: DeserializeOwned,
    WE: DeserializeOwned,
    WR: DeserializeOwned,
    F: FnMut(&WE) -> &str,
{
    if content.starts_with('\u{FEFF}') {
        return Err(CasesError::Utf8Bom);
    }
    if content.is_empty() {
        return Err(CasesError::EmptyCasesFile);
    }

    let body = content.strip_suffix('\n').unwrap_or(content);
    let mut loaded = Vec::new();
    let mut seen_tags = BTreeSet::new();

    for (idx, raw_line) in body.split('\n').enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            return Err(CasesError::BlankLine { line: line_no });
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(CasesError::LineTooLong {
                line: line_no,
                limit: MAX_LINE_BYTES,
            });
        }

        let case: RegressionCase<WS, WE, WR> =
            parse_strict(line).map_err(|source| CasesError::Json {
                line: line_no,
                source,
            })?;
        let tag = tag_of(&case.event);
        if !required_event_tags.is_empty() && !required_event_tags.iter().any(|t| t == tag) {
            return Err(CasesError::UnknownEventTag {
                line: line_no,
                tag: tag.to_owned(),
            });
        }
        seen_tags.insert(tag.to_owned());
        loaded.push(LoadedRegressionCase {
            line_number: line_no,
            case,
        });
    }

    if loaded.is_empty() {
        return Err(CasesError::EmptyCasesFile);
    }
    for req in required_event_tags {
        if !seen_tags.contains(req) {
            return Err(CasesError::MissingRequiredEventTag { tag: req.clone() });
        }
    }
    Ok(loaded)
}

/// Reads and strictly validates `cases.jsonl` from `path`.
pub fn load_regression_cases_from_file<WS, WE, WR, F>(
    path: &Path,
    required_event_tags: &[String],
    tag_of: F,
) -> Result<Vec<LoadedRegressionCase<WS, WE, WR>>, CasesError>
where
    WS: DeserializeOwned,
    WE: DeserializeOwned,
    WR: DeserializeOwned,
    F: FnMut(&WE) -> &str,
{
    let content = fs::read_to_string(path).map_err(|e| CasesError::Io {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    load_regression_cases_from_str(&content, required_event_tags, tag_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{WireResult, WireUnitEnum};
    use crate::strict_json::u8_str;
    use crate::test_support::TestTempDir;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CounterWireState {
        #[serde(with = "u8_str")]
        count: u8,
    }

    #[test]
    fn fixture_line_limit_accepts_exact_size_and_reports_oversize_line() {
        let case = r#"{"state":true,"event":{"tag":"Inc"},"expected":false}"#;
        let exact_size = format!("{case}{}", " ".repeat(MAX_LINE_BYTES - case.len()));
        let load = |input: &str| {
            load_regression_cases_from_str::<bool, WireUnitEnum, bool, _>(input, &[], |event| {
                &event.tag
            })
        };
        assert_eq!(load(&format!("{exact_size}\r\n")).unwrap().len(), 1);
        assert!(matches!(
            load(&format!("{case}\n{exact_size} ")),
            Err(CasesError::LineTooLong {
                line: 2,
                limit: MAX_LINE_BYTES
            })
        ));
    }

    #[test]
    fn loads_valid_cases_and_enforces_event_coverage_and_strict_jsonl_rules() {
        let required = vec!["Inc".to_owned(), "Dec".to_owned()];
        let valid_jsonl = concat!(
            r#"{"name":"inc0","state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#,
            "\n",
            r#"{"state":{"count":"0"},"event":{"tag":"Dec"},"expected":{"err":{"tag":"Empty"}}}"#,
            "\n"
        );
        let parsed = load_regression_cases_from_str::<
            CounterWireState,
            WireUnitEnum,
            WireResult<CounterWireState, WireUnitEnum>,
            _,
        >(valid_jsonl, &required, |e| &e.tag)
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].line_number, 1);
        assert_eq!(parsed[0].case.name.as_deref(), Some("inc0"));
        assert_eq!(parsed[1].line_number, 2);
        assert!(parsed[1].case.name.is_none());

        // Missing required variant
        let only_inc =
            r#"{"state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#;
        assert!(matches!(
            load_regression_cases_from_str::<
                CounterWireState,
                WireUnitEnum,
                WireResult<CounterWireState, WireUnitEnum>,
                _,
            >(only_inc, &required, |e| &e.tag),
            Err(CasesError::MissingRequiredEventTag { tag }) if tag == "Dec"
        ));

        // Unknown variant
        let bad_tag = concat!(
            r#"{"state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#,
            "\n",
            r#"{"state":{"count":"0"},"event":{"tag":"Dec"},"expected":{"err":{"tag":"Empty"}}}"#,
            "\n",
            r#"{"state":{"count":"0"},"event":{"tag":"Nope"},"expected":{"err":{"tag":"Empty"}}}"#,
            "\n"
        );
        assert!(matches!(
            load_regression_cases_from_str::<
                CounterWireState,
                WireUnitEnum,
                WireResult<CounterWireState, WireUnitEnum>,
                _,
            >(bad_tag, &required, |e| &e.tag),
            Err(CasesError::UnknownEventTag { line: 3, .. })
        ));

        // BOM, empty file, blank line, duplicate key, unknown field all map to Exit 4
        assert_eq!(
            load_regression_cases_from_str::<
                CounterWireState,
                WireUnitEnum,
                WireResult<CounterWireState, WireUnitEnum>,
                _,
            >("\u{FEFF}{}", &required, |e| &e.tag)
            .unwrap_err()
            .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );
        assert!(matches!(
            load_regression_cases_from_str::<
                CounterWireState,
                WireUnitEnum,
                WireResult<CounterWireState, WireUnitEnum>,
                _,
            >("", &required, |e| &e.tag),
            Err(CasesError::EmptyCasesFile)
        ));
        assert!(matches!(
            load_regression_cases_from_str::<
                CounterWireState,
                WireUnitEnum,
                WireResult<CounterWireState, WireUnitEnum>,
                _,
            >("\n", &required, |e| &e.tag),
            Err(CasesError::BlankLine { line: 1 })
        ));
        let dup = r#"{"state":{"count":"0"},"state":{"count":"1"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#;
        assert!(matches!(
            load_regression_cases_from_str::<
                CounterWireState,
                WireUnitEnum,
                WireResult<CounterWireState, WireUnitEnum>,
                _,
            >(dup, &required, |e| &e.tag),
            Err(CasesError::Json {
                line: 1,
                source: StrictJsonError::DuplicateKey(_)
            })
        ));

        let tmp = TestTempDir::new("p1-5a-cases-file");
        let missing = tmp.path().join("missing.jsonl");
        let err = load_regression_cases_from_file::<
            CounterWireState,
            WireUnitEnum,
            WireResult<CounterWireState, WireUnitEnum>,
            _,
        >(&missing, &required, |e| &e.tag)
        .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
    }
}
