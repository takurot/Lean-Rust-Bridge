use crate::verify::{StageStatus, StagesReport, VerifyFormat, VERIFY_SCHEMA_VERSION};
use crate::{CliResponse, VerifyAction};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::record::{CaseInput, CaseStage, HarnessFailureCode, RecordedActual};
use lean_bridge_runtime::strict_json::parse_strict;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const METRICS: [&str; 5] = ["states", "events", "transitions", "errors", "boundaries"];
const BASIS: [&str; 4] = ["config", "cases_file", "lean_model", "lean_proof"];

#[derive(Deserialize)]
struct Report {
    schema_version: u32,
    exit_code: i32,
    passed: bool,
    targets: Option<Vec<Report>>,
    target: Option<String>,
    stages: Option<StagesReport>,
    duration_ms: Option<u64>,
    seed: Option<String>,
    rng_algorithm: Option<String>,
    ir_digest: Option<String>,
    execution_record: Option<ExecutionRecord>,
    conformance: Option<Conformance>,
    stage: Option<CaseStage>,
    code: Option<HarnessFailureCode>,
    input: Option<CaseInput>,
    expected: Option<Value>,
    actual: Option<RecordedActual>,
}

#[derive(Deserialize)]
struct ExecutionRecord {
    hashes: BTreeMap<String, Value>,
    tool_versions: Option<Value>,
    build_profile: Option<String>,
    cargo_locked: Option<bool>,
}

#[derive(Deserialize)]
struct Conformance {
    duration_ms: Option<u64>,
    coverage: Option<Coverage>,
}

#[derive(Deserialize)]
struct Coverage {
    domain_scope: Option<Domain>,
    #[serde(flatten)]
    metrics: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Domain {
    requested_mode: Option<String>,
    effective_mode: Option<String>,
    configured_ranges: Option<BTreeMap<String, [String; 2]>>,
}

#[derive(Deserialize)]
struct Dimension {
    covered: usize,
    total: Option<String>,
}

#[derive(Serialize)]
struct Sample {
    covered: usize,
    total: Option<String>,
    untested: Option<String>,
    pct_bps: Option<u32>,
}

#[derive(Serialize)]
struct Pair<T> {
    baseline: T,
    current: T,
}

#[derive(Serialize)]
struct MetricDiff {
    baseline: Option<Sample>,
    current: Option<Sample>,
    change: &'static str,
    reasons: Vec<String>,
}

#[derive(Serialize)]
struct TargetDiff<'a> {
    target: Option<&'a str>,
    change: &'static str,
    regression: bool,
    reasons: Vec<String>,
    stages: Pair<Option<&'a StagesReport>>,
    exit_code: Pair<Option<i32>>,
    duration_ms: Pair<Option<u64>>,
    conformance_duration_ms: Pair<Option<u64>>,
    seed: Pair<Option<&'a str>>,
    rng_algorithm: Pair<Option<&'a str>>,
    requested_mode: Pair<Option<&'a str>>,
    effective_mode: Pair<Option<&'a str>>,
    configured_ranges: Pair<Option<&'a BTreeMap<String, [String; 2]>>>,
    hashes_changed: BTreeMap<&'a str, Pair<Option<&'a Value>>>,
    counterexample: CounterexampleDiff<'a>,
    coverage: BTreeMap<&'static str, MetricDiff>,
}

#[derive(Serialize)]
struct CounterexampleDiff<'a> {
    change: &'static str,
    baseline: Option<Counterexample<'a>>,
    current: Option<Counterexample<'a>>,
}

#[derive(PartialEq, Serialize)]
struct Counterexample<'a> {
    stage: CaseStage,
    code: HarnessFailureCode,
    input: &'a CaseInput,
    expected: Option<&'a Value>,
    actual: &'a RecordedActual,
}

#[derive(Serialize)]
struct Diff<'a> {
    schema_version: u32,
    regression: bool,
    targets: Vec<TargetDiff<'a>>,
}

impl Report {
    fn validate_header(&self) -> Result<(), String> {
        if self.schema_version != VERIFY_SCHEMA_VERSION {
            return Err(format!(
                "unsupported schema_version {}",
                self.schema_version
            ));
        }
        if !(0..=7).contains(&self.exit_code) || self.passed != (self.exit_code == 0) {
            return Err("inconsistent verify verdict".to_owned());
        }
        Ok(())
    }

    fn validate_target(&self) -> Result<(), String> {
        self.validate_header()?;
        let stages = self.stages.as_ref().ok_or("missing verification stages")?;
        let statuses = [
            stages.config,
            stages.drift,
            stages.audit,
            stages.rust_build,
            stages.conformance,
        ];
        let mut remaining = statuses
            .into_iter()
            .skip_while(|s| *s == StageStatus::Passed);
        let ordered = match remaining.next() {
            None => self.passed,
            Some(StageStatus::Failed) => {
                !self.passed && remaining.all(|s| s == StageStatus::Skipped)
            }
            _ => false,
        };
        if self.targets.is_some()
            || self.target.as_deref() == Some("")
            || (self.target.is_none() && self.passed)
            || !ordered
        {
            return Err("invalid target report or verification stage order".to_owned());
        }
        if self.exit_code == 3 {
            if stages.conformance != StageStatus::Failed || self.counterexample().is_none() {
                return Err("missing conformance counterexample for exit 3".to_owned());
            }
        } else if self.stage.is_some()
            || self.code.is_some()
            || self.input.is_some()
            || self.actual.is_some()
        {
            return Err("unexpected counterexample without exit 3".to_owned());
        }
        if self.hashes().any(|(name, value)| {
            if name == "generated_files" {
                !value.as_object().is_some_and(|files| {
                    files
                        .values()
                        .all(|hash| hash.is_null() || hash.is_string())
                })
            } else {
                !value.is_string()
            }
        }) {
            return Err("invalid execution hash".to_owned());
        }
        for metric in METRICS {
            self.sample(metric)?;
        }
        Ok(())
    }

    fn coverage(&self) -> Option<&Coverage> {
        self.conformance.as_ref()?.coverage.as_ref()
    }

    fn hashes(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.execution_record
            .iter()
            .flat_map(|record| &record.hashes)
            .filter(|(_, value)| !value.is_null())
            .map(|(name, value)| (name.as_str(), value))
    }

    fn sample(&self, name: &str) -> Result<Option<Sample>, String> {
        let Some(value) = self.coverage().and_then(|cov| cov.metrics.get(name)) else {
            return Ok(None);
        };
        let metric: Dimension =
            serde_json::from_value(value.clone()).map_err(|error| format!("{name}: {error}"))?;
        let total = metric
            .total
            .as_deref()
            .map(|total| {
                let n: u128 = total
                    .parse()
                    .map_err(|_| format!("{name}: invalid denominator"))?;
                if n.to_string() != total {
                    return Err(format!("{name}: noncanonical denominator"));
                }
                if metric.covered as u128 > n {
                    return Err(format!("{name}: covered exceeds denominator"));
                }
                Ok(n)
            })
            .transpose()?;
        Ok(Some(Sample {
            covered: metric.covered,
            total: metric.total,
            untested: total.map(|n| (n - metric.covered as u128).to_string()),
            pct_bps: lean_bridge_runtime::coverage::CoverageDimension::new(metric.covered, total)
                .pct_bps,
        }))
    }

    fn counterexample(&self) -> Option<Counterexample<'_>> {
        Some(Counterexample {
            stage: self.stage?,
            code: self.code?,
            input: self.input.as_ref()?,
            expected: self.expected.as_ref(),
            actual: self.actual.as_ref()?,
        })
    }
}

#[derive(Default)]
struct Reports {
    named: BTreeMap<String, Report>,
    unidentified: Vec<Report>,
}

fn load(path: &Path) -> Result<Reports, String> {
    (|| {
        const LIMIT: u64 = 16 * 1024 * 1024;
        let mut raw = String::new();
        File::open(path)
            .and_then(|file| file.take(LIMIT + 1).read_to_string(&mut raw))
            .map_err(|error| error.to_string())?;
        if raw.len() as u64 > LIMIT {
            return Err("verify report exceeds the size limit".to_owned());
        }
        let report: Report = parse_strict(&raw).map_err(|error| error.to_string())?;
        report.validate_header()?;
        let reports = match report.targets {
            Some(targets)
                if !targets.is_empty() && report.stages.is_none() && report.target.is_none() =>
            {
                let code = targets
                    .iter()
                    .find(|target| !target.passed)
                    .map_or(0, |t| t.exit_code);
                if report.exit_code != code {
                    return Err("aggregate verdict disagrees with target verdicts".to_owned());
                }
                targets
            }
            Some(_) => return Err("invalid aggregate report".to_owned()),
            None => vec![report],
        };
        let mut by_id = Reports::default();
        for report in reports {
            report.validate_target()?;
            if let Some(id) = report.target.clone() {
                if by_id.named.insert(id.clone(), report).is_some() {
                    return Err(format!("duplicate target ID {id:?}"));
                }
            } else {
                by_id.unidentified.push(report);
            }
        }
        Ok(by_id)
    })()
    .map_err(|error| format!("{}: {error}", path.display()))
}

fn compare_condition<T: PartialEq>(name: &str, pair: &Pair<Option<T>>, reasons: &mut Vec<String>) {
    match (&pair.baseline, &pair.current) {
        (Some(a), Some(b)) if a == b => {}
        (Some(_), Some(_)) => reasons.push(format!("{name} changed")),
        _ => reasons.push(format!("{name} missing in one or both reports")),
    }
}

fn compare_optional_condition<T: PartialEq>(
    name: &str,
    pair: &Pair<Option<T>>,
    reasons: &mut Vec<String>,
) {
    if pair.baseline.is_some() || pair.current.is_some() {
        compare_condition(name, pair, reasons);
    }
}

fn compare<'a>(
    id: Option<&'a str>,
    before: Option<&'a Report>,
    after: Option<&'a Report>,
) -> TargetDiff<'a> {
    let sides = Pair {
        baseline: before,
        current: after,
    };
    let before_hashes: BTreeMap<_, _> = before.into_iter().flat_map(Report::hashes).collect();
    let after_hashes: BTreeMap<_, _> = after.into_iter().flat_map(Report::hashes).collect();
    let hashes_changed = before_hashes
        .keys()
        .chain(after_hashes.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|name| {
            let baseline = before_hashes.get(name).copied();
            let current = after_hashes.get(name).copied();
            (baseline != current).then_some((*name, Pair { baseline, current }))
        })
        .collect();
    let seed = sides.map(|report| report?.seed.as_deref());
    let rng_algorithm = sides.map(|report| report?.rng_algorithm.as_deref());
    let mut reasons = Vec::new();
    if id.is_none() {
        reasons.push("target ID missing".to_owned());
    }
    if before.is_some() && after.is_some() {
        compare_condition("seed", &seed, &mut reasons);
        compare_condition("RNG algorithm", &rng_algorithm, &mut reasons);
        compare_condition(
            "IR digest",
            &sides.map(|r| r?.ir_digest.as_deref()),
            &mut reasons,
        );
        for name in BASIS {
            compare_condition(
                name,
                &Pair {
                    baseline: before_hashes.get(name),
                    current: after_hashes.get(name),
                },
                &mut reasons,
            );
        }
        for name in [
            "lean_toolchain",
            "cargo_lock",
            "lake_manifest",
            "generated_files",
        ] {
            compare_optional_condition(
                name,
                &Pair {
                    baseline: before_hashes.get(name),
                    current: after_hashes.get(name),
                },
                &mut reasons,
            );
        }
        let execution = sides.map(|r| r?.execution_record.as_ref());
        compare_optional_condition(
            "tool versions",
            &execution.map(|r| r?.tool_versions.as_ref()),
            &mut reasons,
        );
        compare_optional_condition(
            "build profile",
            &execution.map(|r| r?.build_profile.as_deref()),
            &mut reasons,
        );
        compare_optional_condition(
            "Cargo locked setting",
            &execution.map(|r| r?.cargo_locked),
            &mut reasons,
        );
    } else {
        reasons.push("target missing in one report".to_owned());
    }
    let domain = sides.map(|r| r?.coverage()?.domain_scope.as_ref());
    let requested_mode = domain.map(|d| d?.requested_mode.as_deref());
    let effective_mode = domain.map(|d| d?.effective_mode.as_deref());
    let configured_ranges = domain.map(|d| d?.configured_ranges.as_ref());
    let mut coverage_reasons = reasons.clone();
    compare_condition(
        "configured ranges",
        &configured_ranges,
        &mut coverage_reasons,
    );
    compare_condition("requested mode", &requested_mode, &mut coverage_reasons);
    compare_condition("effective mode", &effective_mode, &mut coverage_reasons);
    let comparable_verdict = reasons.is_empty()
        && (domain.baseline.is_none() || domain.current.is_none() || coverage_reasons.is_empty());
    if !before.is_some_and(|r| r.passed) || !after.is_some_and(|r| r.passed) {
        coverage_reasons.push("conformance did not complete successfully on both sides".to_owned());
    }
    let coverage: BTreeMap<_, _> = METRICS
        .into_iter()
        .map(|name| {
            let mut reasons = coverage_reasons.clone();
            let Pair { baseline, current } =
                sides.map(|r| r?.sample(name).expect("validated metric"));
            let denominators = Pair {
                baseline: baseline.as_ref().and_then(|m| m.total.as_deref()),
                current: current.as_ref().and_then(|m| m.total.as_deref()),
            };
            compare_condition("denominator", &denominators, &mut reasons);
            if denominators.baseline == Some("0") || denominators.current == Some("0") {
                reasons.push("denominator is zero".to_owned());
            }
            let change = match (&baseline, &current) {
                (Some(a), Some(b)) if reasons.is_empty() => match a.covered.cmp(&b.covered) {
                    std::cmp::Ordering::Greater => "decreased",
                    std::cmp::Ordering::Less => "increased",
                    std::cmp::Ordering::Equal => "unchanged",
                },
                _ => "incomparable",
            };
            (
                name,
                MetricDiff {
                    baseline,
                    current,
                    change,
                    reasons,
                },
            )
        })
        .collect();
    let examples = sides.map(|r| r?.counterexample());
    let counterexample_change = match (&examples.baseline, &examples.current) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        (Some(a), Some(b)) if a != b => "changed",
        _ => "unchanged",
    };
    let regression = comparable_verdict
        && (before.is_some_and(|r| r.passed) && after.is_some_and(|r| !r.passed)
            || matches!(counterexample_change, "added" | "changed")
            || coverage.values().any(|metric| metric.change == "decreased"));

    TargetDiff {
        target: id,
        change: match (before, after) {
            _ if id.is_none() => "unidentified",
            (None, _) => "added",
            (_, None) => "removed",
            _ => "matched",
        },
        regression,
        reasons,
        stages: sides.map(|r| r?.stages.as_ref()),
        exit_code: sides.map(|r| r.map(|r| r.exit_code)),
        duration_ms: sides.map(|r| r?.duration_ms),
        conformance_duration_ms: sides.map(|r| r?.conformance.as_ref()?.duration_ms),
        seed,
        rng_algorithm,
        requested_mode,
        effective_mode,
        configured_ranges,
        hashes_changed,
        counterexample: CounterexampleDiff {
            change: counterexample_change,
            baseline: examples.baseline,
            current: examples.current,
        },
        coverage,
    }
}

impl<T: Copy> Pair<T> {
    fn map<U>(&self, f: impl Fn(T) -> U) -> Pair<U> {
        Pair {
            baseline: f(self.baseline),
            current: f(self.current),
        }
    }
}

fn human(diff: &Diff<'_>) -> String {
    let mut out = format!(
        "Verification report comparison (regression={})\n",
        diff.regression
    );
    for row in &diff.targets {
        let target = row.target.unwrap_or("<unidentified>");
        let _ = writeln!(out, "\n{target} ({})", row.change);
        for (key, value) in serde_json::to_value(row)
            .expect("serializable target")
            .as_object()
            .unwrap()
        {
            if !matches!(key.as_str(), "target" | "change" | "coverage") {
                let _ = writeln!(out, "  {key}: {value}");
            }
        }
        for (name, metric) in &row.coverage {
            let value = serde_json::to_value(metric).expect("serializable coverage comparison");
            let _ = writeln!(out, "  {name}: {value}");
        }
    }
    out
}

pub(crate) fn run(action: VerifyAction) -> CliResponse {
    let VerifyAction::Diff {
        baseline,
        current,
        format,
    } = action;
    let input = load(&baseline).and_then(|before| Ok((before, load(&current)?)));
    let (before, after) = match input {
        Ok(pair) => pair,
        Err(stderr) => {
            return CliResponse {
                exit_code: ExitCode::ConfigOrSyntaxError,
                stdout: String::new(),
                stderr,
            }
        }
    };
    let targets: Vec<_> = before
        .named
        .keys()
        .chain(after.named.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| compare(Some(id), before.named.get(id), after.named.get(id)))
        .chain(
            before
                .unidentified
                .iter()
                .map(|report| compare(None, Some(report), None)),
        )
        .chain(
            after
                .unidentified
                .iter()
                .map(|report| compare(None, None, Some(report))),
        )
        .collect();
    let regression = targets.iter().any(|row| row.regression);
    let diff = Diff {
        schema_version: 1,
        regression,
        targets,
    };
    CliResponse {
        exit_code: if regression {
            ExitCode::ConformanceFailure
        } else {
            ExitCode::Success
        },
        stdout: match format {
            VerifyFormat::Human => human(&diff),
            VerifyFormat::Json => {
                serde_json::to_string_pretty(&diff).expect("serializable comparison")
            }
        },
        stderr: String::new(),
    }
}
