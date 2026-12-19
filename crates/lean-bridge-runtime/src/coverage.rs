//! Coverage telemetry, domain schema matching, and verification mode resolution (`#31` / `[P2-7]`).

use crate::strict_json::u64_str;
use crate::value::CanonicalValue;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Default maximum configured input space automatically executed exhaustively in `"auto"` mode.
pub const DEFAULT_EXHAUSTIVE_THRESHOLD: u64 = 100_000;

/// Configured verification mode in `lean-bridge.toml` `[verification].mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMode {
    #[default]
    Random,
    Auto,
    Exhaustive,
}

impl VerificationMode {
    /// Returns canonical lowercase string representation (`"random"`, `"auto"`, `"exhaustive"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::Auto => "auto",
            Self::Exhaustive => "exhaustive",
        }
    }

    /// Parses canonical lowercase mode string (`"random"`, `"auto"`, `"exhaustive"`).
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "random" => Ok(Self::Random),
            "auto" => Ok(Self::Auto),
            "exhaustive" => Ok(Self::Exhaustive),
            other => Err(format!(
                "unsupported verification mode '{other}' (expected \"random\", \"auto\", or \"exhaustive\")"
            )),
        }
    }
}

impl fmt::Display for VerificationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Effective runtime execution strategy selected for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    Random,
    Exhaustive,
}

impl ExecutionMode {
    /// Returns canonical lowercase string representation (`"random"` or `"exhaustive"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::Exhaustive => "exhaustive",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Recursive configured-domain schema derived from a model type in the IR.
///
/// Mirrors [`CanonicalValue`] structure so in-domain checks and leaf boundary coverage work
/// identically across structs, nested/repeated structs, and unit or payload enums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DomainSchema {
    Bool,
    Uint {
        min: u64,
        max: u64,
        boundaries: Vec<u64>,
    },
    Int {
        min: i64,
        max: i64,
        boundaries: Vec<i64>,
    },
    BoundedString {
        max_bytes: u32,
    },
    BoundedVec {
        max_len: u32,
        element: Box<DomainSchema>,
    },
    Struct {
        fields: Vec<(String, DomainSchema)>,
    },
    Enum {
        variants: Vec<(String, Option<DomainSchema>)>,
    },
}

fn signed_value(value: &CanonicalValue) -> Option<i64> {
    match value {
        CanonicalValue::I8(n) => Some(i64::from(*n)),
        CanonicalValue::I16(n) => Some(i64::from(*n)),
        CanonicalValue::I32(n) => Some(i64::from(*n)),
        CanonicalValue::I64(n) => Some(*n),
        _ => None,
    }
}

fn collect_collection_boundary(path: &str, length: usize, max: u32, hits: &mut BTreeSet<String>) {
    if length <= max as usize && (length <= 1 || length == max as usize) {
        hits.insert(format!("{path}.length={length}"));
    }
}

impl DomainSchema {
    /// Returns `true` iff every leaf in `value` matches this schema and lies within `[min, max]`.
    pub fn is_in_domain(&self, value: &CanonicalValue) -> bool {
        match (self, value) {
            (Self::Bool, CanonicalValue::Bool(_)) => true,
            (Self::Uint { min, max, .. }, CanonicalValue::U8(n)) => {
                (*min..=*max).contains(&u64::from(*n))
            }
            (Self::Uint { min, max, .. }, CanonicalValue::U16(n)) => {
                (*min..=*max).contains(&u64::from(*n))
            }
            (Self::Uint { min, max, .. }, CanonicalValue::U32(n)) => {
                (*min..=*max).contains(&u64::from(*n))
            }
            (Self::Uint { min, max, .. }, CanonicalValue::U64(n)) => (*min..=*max).contains(n),
            (Self::Int { min, max, .. }, value) => {
                signed_value(value).is_some_and(|n| (*min..=*max).contains(&n))
            }
            (Self::BoundedString { max_bytes }, CanonicalValue::Text(value)) => {
                value.len() <= *max_bytes as usize
            }
            (Self::BoundedVec { max_len, element }, CanonicalValue::Sequence(values)) => {
                values.len() <= *max_len as usize
                    && values.iter().all(|value| element.is_in_domain(value))
            }
            (Self::Struct { fields }, CanonicalValue::Struct(map)) => {
                fields.len() == map.len()
                    && fields
                        .iter()
                        .all(|(k, sub)| map.get(k).is_some_and(|cv| sub.is_in_domain(cv)))
            }
            (Self::Enum { variants }, CanonicalValue::Enum { tag, value }) => {
                let Some((_, opt_sub)) = variants.iter().find(|(vtag, _)| vtag == tag) else {
                    return false;
                };
                match (opt_sub, value) {
                    (None, None) => true,
                    (Some(sub), Some(cv)) => sub.is_in_domain(cv),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Returns total number of distinct leaf boundary target keys induced by this schema.
    pub fn total_boundary_targets(&self) -> usize {
        match self {
            Self::Bool => 2,
            Self::Uint { boundaries, .. } => boundaries.len(),
            Self::Int { boundaries, .. } => boundaries.len(),
            Self::BoundedString { max_bytes: max } | Self::BoundedVec { max_len: max, .. } => {
                (*max).min(2) as usize + 1
            }
            Self::Struct { fields } => fields.iter().map(|(_, s)| s.total_boundary_targets()).sum(),
            Self::Enum { variants } => variants
                .iter()
                .filter_map(|(_, opt)| opt.as_ref().map(Self::total_boundary_targets))
                .sum(),
        }
    }

    /// Inserts concrete boundary hits (`"<path>=<val>"`) matched by `value` into `hits`.
    pub fn collect_boundary_hits(
        &self,
        value: &CanonicalValue,
        path: &str,
        hits: &mut BTreeSet<String>,
    ) {
        match (self, value) {
            (Self::Bool, CanonicalValue::Bool(b)) => {
                hits.insert(format!("{path}={b}"));
            }
            (Self::Uint { boundaries, .. }, CanonicalValue::U8(n)) => {
                let v = u64::from(*n);
                if boundaries.contains(&v) {
                    hits.insert(format!("{path}={v}"));
                }
            }
            (Self::Uint { boundaries, .. }, CanonicalValue::U16(n)) => {
                let v = u64::from(*n);
                if boundaries.contains(&v) {
                    hits.insert(format!("{path}={v}"));
                }
            }
            (Self::Uint { boundaries, .. }, CanonicalValue::U32(n)) => {
                let v = u64::from(*n);
                if boundaries.contains(&v) {
                    hits.insert(format!("{path}={v}"));
                }
            }
            (Self::Uint { boundaries, .. }, CanonicalValue::U64(n)) => {
                if boundaries.contains(n) {
                    hits.insert(format!("{path}={n}"));
                }
            }
            (Self::Int { boundaries, .. }, value) => {
                if let Some(n) = signed_value(value).filter(|n| boundaries.contains(n)) {
                    hits.insert(format!("{path}={n}"));
                }
            }
            (Self::BoundedString { max_bytes }, CanonicalValue::Text(value)) => {
                collect_collection_boundary(path, value.len(), *max_bytes, hits);
            }
            (Self::BoundedVec { max_len, .. }, CanonicalValue::Sequence(values)) => {
                collect_collection_boundary(path, values.len(), *max_len, hits);
            }
            (Self::Struct { fields }, CanonicalValue::Struct(map)) => {
                for (name, sub) in fields {
                    if let Some(cv) = map.get(name) {
                        sub.collect_boundary_hits(cv, &format!("{path}.{name}"), hits);
                    }
                }
            }
            (Self::Enum { variants }, CanonicalValue::Enum { tag, value }) => {
                if let Some((_, Some(sub))) = variants.iter().find(|(vtag, _)| vtag == tag) {
                    if let Some(cv) = value {
                        sub.collect_boundary_hits(cv, &format!("{path}::{tag}"), hits);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Static domain and coverage metadata supplied to the runtime harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageSpec {
    pub requested_mode: VerificationMode,
    pub exhaustive_threshold: u64,
    pub event_tags: Vec<String>,
    pub error_tags: Vec<String>,
    pub error_struct_name: Option<String>,
    pub state_type_name: String,
    pub state_schema: Option<DomainSchema>,
    /// Event domain. Missing state or event metadata makes transition coverage unavailable.
    pub event_schema: Option<DomainSchema>,
    pub configured_state_space: Option<u128>,
    pub configured_event_space: Option<u128>,
    pub configured_input_space: Option<u128>,
    pub configured_ranges: BTreeMap<String, (u64, u64)>,
    pub unbounded_fields: Vec<String>,
}

impl CoverageSpec {
    /// Resolves `(ExecutionMode, fallback_reason)` against `exhaustive_threshold` and `configured_input_space`.
    pub fn resolve_execution_mode(&self) -> Result<(ExecutionMode, Option<String>), String> {
        if self.requested_mode == VerificationMode::Random {
            return Ok((ExecutionMode::Random, None));
        }

        let reason = match self.configured_input_space {
            Some(size) if size <= u128::from(self.exhaustive_threshold) => {
                return Ok((ExecutionMode::Exhaustive, None));
            }
            Some(size) => format!(
                "configured input space ({size}) exceeds exhaustive_threshold ({})",
                self.exhaustive_threshold
            ),
            None => "configured input space has no computed cardinality".to_owned(),
        };
        match self.requested_mode {
            VerificationMode::Auto => Ok((
                ExecutionMode::Random,
                Some(format!("{reason}; fell back to random mode")),
            )),
            VerificationMode::Exhaustive => Err(format!("{reason} in exhaustive mode")),
            VerificationMode::Random => unreachable!("random mode handled above"),
        }
    }

    /// Formats a clear scope disclaimer explaining what was (and was not) verified.
    pub fn build_scope_disclaimer(
        &self,
        effective_mode: ExecutionMode,
        exhaustive_completed: bool,
    ) -> String {
        let unbounded_note = if self.unbounded_fields.is_empty() {
            String::new()
        } else {
            format!(
                " Unbounded fields fallback to full Rust primitive width: [{}].",
                self.unbounded_fields.join(", ")
            )
        };
        if effective_mode == ExecutionMode::Exhaustive && exhaustive_completed {
            format!(
                "Exhaustive verification checked every valid state-event pair within the configured `[generation.ranges]` input domain only. Values outside `[generation.ranges]` and full Rust integer widths are not exhaustively proven.{unbounded_note}"
            )
        } else {
            format!(
                "Coverage denominators are computed over the configured `[generation.ranges]` input domain; untested values outside `[generation.ranges]` or unvisited states remain unverified.{unbounded_note}"
            )
        }
    }
}

/// Deterministic fixed-point (`0..=10_000` bps) coverage dimension (`covered / total`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageDimension {
    pub covered: usize,
    pub total: Option<String>,
    pub pct_bps: Option<u32>,
    pub pct_display: Option<String>,
}

impl CoverageDimension {
    /// Builds a coverage dimension using floor division (`100.00%` iff `covered >= total` and `total > 0`).
    pub fn new(covered: usize, total: Option<u128>) -> Self {
        match total {
            None | Some(0) => Self {
                covered,
                total: total.map(|t| t.to_string()),
                pct_bps: None,
                pct_display: None,
            },
            Some(den) => {
                let bps = (((covered as u128).saturating_mul(10_000)) / den).min(10_000) as u32;
                Self {
                    covered,
                    total: Some(den.to_string()),
                    pct_bps: Some(bps),
                    pct_display: Some(format!("{}.{:02}%", bps / 100, bps % 100)),
                }
            }
        }
    }
}

/// Domain configuration & boundedness metadata accompanying coverage percentages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainScope {
    pub requested_mode: VerificationMode,
    pub effective_mode: ExecutionMode,
    #[serde(with = "u64_str")]
    pub exhaustive_threshold: u64,
    pub fallback_reason: Option<String>,
    pub configured_state_space: Option<String>,
    pub configured_event_space: Option<String>,
    pub configured_input_space: Option<String>,
    pub valid_state_space_in_domain: Option<String>,
    pub valid_input_space_in_domain: Option<String>,
    pub configured_ranges: BTreeMap<String, [String; 2]>,
    pub unbounded_fields: Vec<String>,
    pub exhaustive_within_configured_domain: bool,
    pub scope_disclaimer: String,
}

/// Complete coverage and domain-scope summary attached to `completion.json` & `verify.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageReport {
    pub total_valid_cases_executed: usize,
    pub unique_states: usize,
    pub unique_inputs: usize,
    pub states: CoverageDimension,
    pub events: CoverageDimension,
    pub transitions: CoverageDimension,
    pub errors: CoverageDimension,
    pub boundaries: CoverageDimension,
    pub error_counts: BTreeMap<String, usize>,
    pub domain_scope: DomainScope,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_nested_schema() -> DomainSchema {
        DomainSchema::Struct {
            fields: vec![
                (
                    "left".to_owned(),
                    DomainSchema::Struct {
                        fields: vec![(
                            "x".to_owned(),
                            DomainSchema::Uint {
                                min: 0,
                                max: 3,
                                boundaries: vec![0, 1, 2, 3],
                            },
                        )],
                    },
                ),
                (
                    "mode".to_owned(),
                    DomainSchema::Enum {
                        variants: vec![
                            ("Off".to_owned(), None),
                            (
                                "On".to_owned(),
                                Some(DomainSchema::Uint {
                                    min: 0,
                                    max: 255,
                                    boundaries: vec![0, 1, 254, 255],
                                }),
                            ),
                        ],
                    },
                ),
                ("active".to_owned(), DomainSchema::Bool),
            ],
        }
    }

    #[test]
    fn domain_schema_handles_nested_structs_enums_boundaries_and_out_of_domain() {
        let schema = sample_nested_schema();
        assert_eq!(schema.total_boundary_targets(), 4 + 4 + 2);

        let in_dom = CanonicalValue::Struct(BTreeMap::from([
            (
                "left".to_owned(),
                CanonicalValue::Struct(BTreeMap::from([("x".to_owned(), CanonicalValue::U8(0))])),
            ),
            (
                "mode".to_owned(),
                CanonicalValue::Enum {
                    tag: "On".to_owned(),
                    value: Some(Box::new(CanonicalValue::U8(255))),
                },
            ),
            ("active".to_owned(), CanonicalValue::Bool(true)),
        ]));
        assert!(schema.is_in_domain(&in_dom));
        let mut hits = BTreeSet::new();
        schema.collect_boundary_hits(&in_dom, "State", &mut hits);
        assert_eq!(
            hits,
            BTreeSet::from([
                "State.left.x=0".to_owned(),
                "State.mode::On=255".to_owned(),
                "State.active=true".to_owned(),
            ])
        );

        let out_dom = CanonicalValue::Struct(BTreeMap::from([
            (
                "left".to_owned(),
                CanonicalValue::Struct(BTreeMap::from([("x".to_owned(), CanonicalValue::U8(4))])),
            ),
            (
                "mode".to_owned(),
                CanonicalValue::Enum {
                    tag: "Off".to_owned(),
                    value: None,
                },
            ),
            ("active".to_owned(), CanonicalValue::Bool(false)),
        ]));
        assert!(!schema.is_in_domain(&out_dom));
    }

    #[test]
    fn collection_boundaries_use_byte_lengths_and_ignore_interior_lengths() {
        let text = DomainSchema::BoundedString { max_bytes: 3 };
        let sequence = DomainSchema::BoundedVec {
            max_len: 2,
            element: Box::new(DomainSchema::Bool),
        };
        let mut hits = BTreeSet::new();
        for (value, in_domain) in [
            ("", true),
            ("a", true),
            ("é", true),
            ("éa", true),
            ("éé", false),
        ] {
            let text_value = CanonicalValue::Text(value.to_owned());
            assert_eq!(text.is_in_domain(&text_value), in_domain, "{value:?}");
            text.collect_boundary_hits(&text_value, "text", &mut hits);
        }
        for (values, in_domain) in [
            (vec![], true),
            (vec![CanonicalValue::Bool(true); 2], true),
            (vec![CanonicalValue::Bool(false); 3], false),
            (vec![CanonicalValue::U8(1)], false),
        ] {
            let array = CanonicalValue::Sequence(values);
            assert_eq!(sequence.is_in_domain(&array), in_domain);
            if in_domain {
                sequence.collect_boundary_hits(&array, "items", &mut hits);
            }
        }
        assert_eq!(
            hits,
            [
                "items.length=0",
                "items.length=2",
                "text.length=0",
                "text.length=1",
                "text.length=3"
            ]
            .map(str::to_owned)
            .into(),
        );
    }

    #[test]
    fn boundary_hits_distinguish_integer_widths_and_absent_fields() {
        let uint = DomainSchema::Uint {
            min: 0,
            max: 256,
            boundaries: vec![0, 256],
        };
        let signed = DomainSchema::Int {
            min: -2,
            max: 2,
            boundaries: vec![-2, 2],
        };
        let mut hits = BTreeSet::new();
        for (path, value) in [
            ("short", CanonicalValue::U16(256)),
            ("medium", CanonicalValue::U32(256)),
            ("wide", CanonicalValue::U64(256)),
            ("interior", CanonicalValue::U64(1)),
        ] {
            assert!(uint.is_in_domain(&value));
            uint.collect_boundary_hits(&value, path, &mut hits);
        }
        for (value, in_domain) in [
            (CanonicalValue::I8(-2), true),
            (CanonicalValue::I16(1), true),
            (CanonicalValue::I32(2), true),
            (CanonicalValue::I64(3), false),
            (CanonicalValue::U8(2), false),
        ] {
            assert_eq!(signed.is_in_domain(&value), in_domain);
            signed.collect_boundary_hits(&value, "signed", &mut hits);
        }
        let record = DomainSchema::Struct {
            fields: vec![("value".to_owned(), signed.clone())],
        };
        let empty = CanonicalValue::Struct(BTreeMap::new());
        assert!(!record.is_in_domain(&empty));
        record.collect_boundary_hits(&empty, "missing", &mut hits);

        let tagged = DomainSchema::Enum {
            variants: vec![
                ("Signed".to_owned(), Some(signed)),
                ("Unit".to_owned(), None),
            ],
        };
        for tag in ["Unknown", "Signed", "Unit"] {
            let absent = CanonicalValue::Enum {
                tag: tag.to_owned(),
                value: None,
            };
            assert_eq!(tagged.is_in_domain(&absent), tag == "Unit");
            tagged.collect_boundary_hits(&absent, "tagged", &mut hits);
        }
        assert_eq!(
            hits,
            [
                "short=256",
                "medium=256",
                "wide=256",
                "signed=-2",
                "signed=2"
            ]
            .map(str::to_owned)
            .into(),
        );
    }

    #[test]
    fn coverage_dimension_uses_floor_division_and_handles_zero_and_overflow() {
        let near = CoverageDimension::new(99_999, Some(100_000));
        assert_eq!(near.pct_bps, Some(9999));
        assert_eq!(near.pct_display.as_deref(), Some("99.99%"));

        let exact = CoverageDimension::new(100_000, Some(100_000));
        assert_eq!(exact.pct_bps, Some(10_000));
        assert_eq!(exact.pct_display.as_deref(), Some("100.00%"));

        let zero = CoverageDimension::new(0, Some(0));
        assert_eq!(zero.pct_bps, None);
        assert_eq!(zero.pct_display, None);

        let unknown = CoverageDimension::new(5, None);
        assert_eq!(unknown.total, None);
        assert_eq!(unknown.pct_bps, None);
    }

    #[test]
    fn coverage_spec_resolves_random_auto_and_exhaustive_modes() {
        let mut spec = CoverageSpec {
            requested_mode: VerificationMode::Auto,
            exhaustive_threshold: 10,
            event_tags: vec!["Inc".to_owned(), "Dec".to_owned()],
            error_tags: vec!["Full".to_owned()],
            error_struct_name: None,
            state_type_name: "State".to_owned(),
            state_schema: None,
            event_schema: None,
            configured_state_space: Some(4),
            configured_event_space: Some(2),
            configured_input_space: Some(8),
            configured_ranges: BTreeMap::from([("State.count".to_owned(), (0, 3))]),
            unbounded_fields: Vec::new(),
        };

        assert_eq!(
            spec.resolve_execution_mode().unwrap(),
            (ExecutionMode::Exhaustive, None)
        );

        spec.configured_input_space = Some(12);
        let (mode, reason) = spec.resolve_execution_mode().unwrap();
        assert_eq!(mode, ExecutionMode::Random);
        assert!(reason.unwrap().contains("exceeds exhaustive_threshold"));

        spec.requested_mode = VerificationMode::Exhaustive;
        assert!(spec.resolve_execution_mode().is_err());

        spec.configured_input_space = None;
        let error = spec.resolve_execution_mode().unwrap_err();
        assert!(error.contains("no computed cardinality"));
        spec.requested_mode = VerificationMode::Auto;
        let (mode, reason) = spec.resolve_execution_mode().unwrap();
        assert_eq!(mode, ExecutionMode::Random);
        assert_eq!(
            reason.as_deref(),
            Some("configured input space has no computed cardinality; fell back to random mode"),
        );

        assert_eq!(
            VerificationMode::parse_str("auto").unwrap(),
            VerificationMode::Auto
        );
        assert!(VerificationMode::parse_str("unknown").is_err());
    }
}
