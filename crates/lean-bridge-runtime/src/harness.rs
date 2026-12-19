//! End-to-end conformance test harness (fixtures, proptest, classification-preserving shrink, records).

mod uncovered;

use crate::cases::{load_regression_cases_from_file, LoadedRegressionCase};
use crate::coverage::{
    CoverageDimension, CoverageReport, CoverageSpec, DomainScope, ExecutionMode,
};
use crate::oracle::{CheckOutcome, ExitCode, OracleClient, OracleError};
use crate::record::{
    build_dependency_versions, case_json_path, completion_json_path, load_counterexample_record,
    validate_non_empty_digest, validate_safe_artifact_id, write_json_atomic, CaseInput, CaseStage,
    CompletionRecord, CounterexampleRecord, HarnessFailureCode, RecordedActual, ResultCounts,
    RECORD_SCHEMA_VERSION,
};
use crate::strict_json::parse_strict;
use crate::value::{
    compare_outcome, CanonicalResult, CanonicalValue, ConformanceComparison, ToCanonicalResult,
    ToCanonicalValue,
};
use proptest::prelude::Strategy;
use proptest::test_runner::{
    Config as ProptestConfig, FileFailurePersistence, RngAlgorithm, TestCaseError, TestRng,
    TestRunner,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::any::Any;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::time::Instant;

#[path = "trace.rs"]
mod trace;
pub use trace::{run_harness_with_traces, run_replay_with_traces};

/// Adapter mapping domain types (`Clone + Debug`) to strict wire types without hitting orphan rules.
pub trait BridgeCodec {
    type State: Clone + std::fmt::Debug;
    type Event: Clone + std::fmt::Debug;
    type Output;
    type WireState: Serialize + DeserializeOwned + ToCanonicalValue;
    type WireEvent: Serialize + DeserializeOwned + ToCanonicalValue;
    type WireResult: Serialize + DeserializeOwned + ToCanonicalResult;

    fn encode_state(&self, state: &Self::State) -> Self::WireState;
    fn decode_state(&self, wire: &Self::WireState) -> Result<Self::State, String>;
    fn encode_event(&self, event: &Self::Event) -> Self::WireEvent;
    fn decode_event(&self, wire: &Self::WireEvent) -> Result<Self::Event, String>;
    fn encode_output(&self, output: &Self::Output) -> Self::WireResult;
    fn event_tag<'a>(&self, wire: &'a Self::WireEvent) -> &'a str;
}

/// Abstract oracle session implemented by [`OracleClient`] and in-memory mock oracles for tests.
pub trait OracleSession {
    fn validate<S: Serialize>(&mut self, state: &S) -> Result<bool, OracleError>;
    fn check<S: Serialize, E: Serialize, R: Serialize + DeserializeOwned>(
        &mut self,
        state: &S,
        event: &E,
        actual: &R,
    ) -> Result<CheckOutcome<R>, OracleError>;
}

impl OracleSession for OracleClient {
    fn validate<S: Serialize>(&mut self, state: &S) -> Result<bool, OracleError> {
        OracleClient::validate(self, state)
    }

    fn check<S: Serialize, E: Serialize, R: Serialize + DeserializeOwned>(
        &mut self,
        state: &S,
        event: &E,
        actual: &R,
    ) -> Result<CheckOutcome<R>, OracleError> {
        OracleClient::check(self, state, event, actual)
    }
}

impl<O: OracleSession + ?Sized> OracleSession for &mut O {
    fn validate<S: Serialize>(&mut self, state: &S) -> Result<bool, OracleError> {
        (**self).validate(state)
    }

    fn check<S: Serialize, E: Serialize, R: Serialize + DeserializeOwned>(
        &mut self,
        state: &S,
        event: &E,
        actual: &R,
    ) -> Result<CheckOutcome<R>, OracleError> {
        (**self).check(state, event, actual)
    }
}

/// Configuration for [`run_harness`].
#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub target_id: String,
    pub run_id: String,
    pub ir_digest: String,
    pub cases_path: PathBuf,
    pub required_event_tags: Vec<String>,
    pub proptest_cases: u32,
    pub max_rejects: u32,
    pub max_shrink_iters: u32,
    pub seed: u64,
    pub artifact_dir: PathBuf,
    pub dependency_versions: BTreeMap<String, String>,
    pub coverage_spec: Option<CoverageSpec>,
}

impl HarnessConfig {
    /// Creates a config with spec defaults (`1000` cases, `10000` max rejects, `seed = 42`, `ChaCha`).
    pub fn new(
        target_id: impl Into<String>,
        run_id: impl Into<String>,
        ir_digest: impl Into<String>,
        cases_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            target_id: target_id.into(),
            run_id: run_id.into(),
            ir_digest: ir_digest.into(),
            cases_path: cases_path.into(),
            required_event_tags: Vec::new(),
            proptest_cases: 1000,
            max_rejects: 10_000,
            max_shrink_iters: 1024,
            seed: 42,
            artifact_dir: PathBuf::from("target/lean-bridge"),
            dependency_versions: BTreeMap::new(),
            coverage_spec: None,
        }
    }
}

/// Configuration for single-case [`run_replay`].
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    pub target_id: String,
    pub run_id: String,
    pub ir_digest: String,
    pub case_path: PathBuf,
    pub fallback_seed: u64,
    pub artifact_dir: PathBuf,
    pub dependency_versions: BTreeMap<String, String>,
}

impl ReplayConfig {
    /// Creates a replay config targeting `case_path`.
    pub fn new(
        target_id: impl Into<String>,
        run_id: impl Into<String>,
        ir_digest: impl Into<String>,
        case_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            target_id: target_id.into(),
            run_id: run_id.into(),
            ir_digest: ir_digest.into(),
            case_path: case_path.into(),
            fallback_seed: 0,
            artifact_dir: PathBuf::from("target/lean-bridge"),
            dependency_versions: BTreeMap::new(),
        }
    }
}

/// Final outcome and written artifact paths returned by [`run_harness`] and [`run_replay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessReport {
    pub exit_code: ExitCode,
    pub completion: Option<CompletionRecord>,
    pub counterexample: Option<CounterexampleRecord>,
    pub case_path: Option<PathBuf>,
    pub completion_path: Option<PathBuf>,
    pub diagnostic: String,
}

#[derive(Debug, Clone)]
struct FailureSnapshot {
    input: CaseInput,
    expected: Option<serde_json::Value>,
    fixture_expected: Option<serde_json::Value>,
    actual: RecordedActual,
    invariant_passed: bool,
    postcondition_passed: bool,
    failure_code: HarnessFailureCode,
}

#[derive(Default)]
struct RunCounters {
    fixture_cases_executed: usize,
    random_valid_cases_executed: usize,
    random_rejected_cases: usize,
    exhaustive_valid_cases_executed: usize,
    exhaustive_rejected_cases: usize,
    event_counts: BTreeMap<String, usize>,
    error_counts: BTreeMap<String, usize>,
    result_counts: ResultCounts,
    fixture_states: HashSet<CanonicalValue>,
    fixture_inputs: HashSet<(CanonicalValue, CanonicalValue)>,
    unique_states: HashSet<CanonicalValue>,
    unique_inputs: HashSet<(CanonicalValue, CanonicalValue)>,
    in_domain_states_random: HashSet<CanonicalValue>,
    in_domain_inputs_random: HashSet<(CanonicalValue, CanonicalValue)>,
    exhaustive_valid_states_total: usize,
    exhaustive_valid_states_new: usize,
    exhaustive_valid_inputs_new: usize,
    exhaustive_in_domain_states_new: usize,
    exhaustive_in_domain_inputs_new: usize,
    exhaustive_scan_completed: bool,
    boundary_hits: BTreeSet<String>,
}

impl RunCounters {
    fn from_spec(spec: Option<&CoverageSpec>) -> Self {
        let mut out = Self::default();
        if let Some(sp) = spec {
            for tag in &sp.event_tags {
                out.event_counts.insert(tag.clone(), 0);
            }
            for tag in &sp.error_tags {
                out.error_counts.insert(tag.clone(), 0);
            }
        }
        out
    }

    fn record_error_result(&mut self, spec: Option<&CoverageSpec>, rust_can: &CanonicalResult) {
        if let CanonicalResult::Err(err_val) = rust_can {
            let key = match err_val {
                CanonicalValue::Enum { tag, .. } => tag.clone(),
                CanonicalValue::Struct(_) => spec
                    .and_then(|s| s.error_struct_name.clone())
                    .unwrap_or_else(|| "Error".to_owned()),
                _ => "Error".to_owned(),
            };
            *self.error_counts.entry(key).or_insert(0) += 1;
        }
    }

    fn record_valid_case_random_or_fixture(
        &mut self,
        spec: Option<&CoverageSpec>,
        can_state: CanonicalValue,
        can_event: CanonicalValue,
        is_fixture: bool,
    ) {
        if is_fixture {
            self.fixture_states.insert(can_state.clone());
            self.fixture_inputs
                .insert((can_state.clone(), can_event.clone()));
        }
        self.unique_states.insert(can_state.clone());
        self.unique_inputs
            .insert((can_state.clone(), can_event.clone()));
        if let Some(sp) = spec {
            if let Some(schema) = &sp.state_schema {
                if schema.is_in_domain(&can_state) {
                    schema.collect_boundary_hits(
                        &can_state,
                        &sp.state_type_name,
                        &mut self.boundary_hits,
                    );
                    self.in_domain_states_random.insert(can_state.clone());
                    if sp
                        .event_schema
                        .as_ref()
                        .is_some_and(|s| s.is_in_domain(&can_event))
                    {
                        self.in_domain_inputs_random.insert((can_state, can_event));
                    }
                }
            }
        }
    }

    fn record_exhaustive_valid_state(
        &mut self,
        spec: Option<&CoverageSpec>,
        can_state: &CanonicalValue,
    ) -> bool {
        self.exhaustive_valid_states_total += 1;
        let in_dom = spec
            .and_then(|sp| sp.state_schema.as_ref())
            .is_some_and(|schema| schema.is_in_domain(can_state));
        if in_dom {
            if let Some(sp) = spec {
                if let Some(schema) = &sp.state_schema {
                    schema.collect_boundary_hits(
                        can_state,
                        &sp.state_type_name,
                        &mut self.boundary_hits,
                    );
                }
            }
        }
        if !self.fixture_states.contains(can_state) {
            self.exhaustive_valid_states_new += 1;
            if in_dom {
                self.exhaustive_in_domain_states_new += 1;
            }
        }
        in_dom
    }

    fn record_exhaustive_valid_input(
        &mut self,
        state_in_dom: bool,
        state_seen_in_fixtures: bool,
        can_state: &CanonicalValue,
        can_event: &CanonicalValue,
    ) {
        let is_new = !state_seen_in_fixtures
            || !self
                .fixture_inputs
                .iter()
                .any(|(fs, fe)| fs == can_state && fe == can_event);
        if is_new {
            self.exhaustive_valid_inputs_new += 1;
            if state_in_dom {
                self.exhaustive_in_domain_inputs_new += 1;
            }
        }
    }

    fn build_coverage_report(
        &self,
        spec: &CoverageSpec,
        effective_mode: ExecutionMode,
        fallback_reason: Option<String>,
        exit_code: ExitCode,
    ) -> CoverageReport {
        let total_valid_cases_executed = self.fixture_cases_executed
            + self.random_valid_cases_executed
            + self.exhaustive_valid_cases_executed;
        let unique_states = self.unique_states.len() + self.exhaustive_valid_states_new;
        let unique_inputs = self.unique_inputs.len() + self.exhaustive_valid_inputs_new;
        let states_covered =
            self.in_domain_states_random.len() + self.exhaustive_in_domain_states_new;
        let has_transition_domain = spec.state_schema.is_some() && spec.event_schema.is_some();
        let transitions_covered = if has_transition_domain {
            self.in_domain_inputs_random.len() + self.exhaustive_in_domain_inputs_new
        } else {
            0
        };
        let events_covered = spec
            .event_tags
            .iter()
            .filter(|t| self.event_counts.get(*t).copied().unwrap_or(0) > 0)
            .count();
        let errors_covered = spec
            .error_tags
            .iter()
            .filter(|t| self.error_counts.get(*t).copied().unwrap_or(0) > 0)
            .count();
        let boundary_total = spec
            .state_schema
            .as_ref()
            .map(|s| s.total_boundary_targets() as u128);

        let exhaustive_done =
            effective_mode == ExecutionMode::Exhaustive && self.exhaustive_scan_completed;
        let exhaustive_within_configured_domain =
            has_transition_domain && exhaustive_done && exit_code == ExitCode::Success;

        let state_total = if exhaustive_done {
            Some(self.exhaustive_valid_states_total as u128)
        } else {
            spec.configured_state_space
        };
        let transition_total = if !has_transition_domain {
            None
        } else if exhaustive_done {
            Some(self.exhaustive_valid_cases_executed as u128)
        } else {
            spec.configured_input_space
        };

        let configured_ranges = spec
            .configured_ranges
            .iter()
            .map(|(k, (min, max))| (k.clone(), [min.to_string(), max.to_string()]))
            .collect();

        CoverageReport {
            total_valid_cases_executed,
            unique_states,
            unique_inputs,
            states: CoverageDimension::new(states_covered, state_total),
            events: CoverageDimension::new(events_covered, Some(spec.event_tags.len() as u128)),
            transitions: CoverageDimension::new(transitions_covered, transition_total),
            errors: CoverageDimension::new(errors_covered, Some(spec.error_tags.len() as u128)),
            boundaries: CoverageDimension::new(self.boundary_hits.len(), boundary_total),
            error_counts: self.error_counts.clone(),
            domain_scope: DomainScope {
                requested_mode: spec.requested_mode,
                effective_mode,
                exhaustive_threshold: spec.exhaustive_threshold,
                fallback_reason,
                configured_state_space: spec.configured_state_space.map(|n| n.to_string()),
                configured_event_space: spec.configured_event_space.map(|n| n.to_string()),
                configured_input_space: spec.configured_input_space.map(|n| n.to_string()),
                valid_state_space_in_domain: exhaustive_done
                    .then(|| self.exhaustive_valid_states_total.to_string()),
                valid_input_space_in_domain: (has_transition_domain && exhaustive_done)
                    .then(|| self.exhaustive_valid_cases_executed.to_string()),
                configured_ranges,
                unbounded_fields: spec.unbounded_fields.clone(),
                exhaustive_within_configured_domain,
                scope_disclaimer: spec.build_scope_disclaimer(
                    effective_mode,
                    has_transition_domain && exhaustive_done,
                ),
            },
        }
    }
}

struct PreparedFixture<C: BridgeCodec> {
    loaded: LoadedRegressionCase<C::WireState, C::WireEvent, C::WireResult>,
    state: C::State,
    event: C::Event,
}

struct ProptestLoopState<'a, O: OracleSession> {
    oracle: &'a mut O,
    counters: &'a mut RunCounters,
    first_failure: Option<FailureSnapshot>,
    best_shrunk: Option<FailureSnapshot>,
    fatal_error: Option<OracleError>,
    shrink_steps: usize,
}

fn extract_panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

fn chacha_seed_bytes(seed: u64) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    bytes
}

fn make_case_input<WS: ToCanonicalValue, WE: ToCanonicalValue>(
    wire_state: &WS,
    wire_event: &WE,
) -> CaseInput {
    CaseInput {
        state: wire_state.to_canonical_value().to_json_value(),
        event: wire_event.to_canonical_value().to_json_value(),
    }
}

fn finalize_run(
    config: &HarnessConfig,
    started_at: Instant,
    counters: RunCounters,
    resolved_mode: Option<(ExecutionMode, Option<String>)>,
    exit_code: ExitCode,
    counterexample: Option<CounterexampleRecord>,
    diagnostic: String,
) -> HarnessReport {
    let coverage = match (config.coverage_spec.as_ref(), resolved_mode) {
        (Some(spec), Some((effective_mode, fallback_reason))) => {
            Some(counters.build_coverage_report(spec, effective_mode, fallback_reason, exit_code))
        }
        _ => None,
    };
    finalize_run_inner(
        &config.target_id,
        &config.run_id,
        &config.ir_digest,
        &config.artifact_dir,
        config.seed,
        "ChaCha".to_owned(),
        started_at,
        counters,
        coverage,
        exit_code,
        counterexample,
        diagnostic,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_run_inner(
    target_id: &str,
    run_id: &str,
    ir_digest: &str,
    artifact_dir: &std::path::Path,
    seed: u64,
    rng_algorithm: String,
    started_at: Instant,
    counters: RunCounters,
    coverage: Option<CoverageReport>,
    mut exit_code: ExitCode,
    counterexample: Option<CounterexampleRecord>,
    mut diagnostic: String,
) -> HarnessReport {
    let case_path_target = match counterexample {
        Some(ref record) => match case_json_path(artifact_dir, run_id) {
            Ok(p) => {
                if let Err(err) = write_json_atomic(&p, record) {
                    exit_code = ExitCode::RuntimeOrIpcError;
                    diagnostic = format!("{diagnostic}; failed to write case.json: {err}");
                    None
                } else {
                    Some(p)
                }
            }
            Err(err) => {
                exit_code = ExitCode::RuntimeOrIpcError;
                diagnostic = format!("{diagnostic}; invalid case.json path: {err}");
                None
            }
        },
        None => None,
    };

    let failure_code = counterexample.as_ref().map(|c| c.failure_code);
    let completion = CompletionRecord {
        schema_version: RECORD_SCHEMA_VERSION,
        target_id: target_id.to_owned(),
        run_id: run_id.to_owned(),
        ir_digest: ir_digest.to_owned(),
        exit_code: exit_code.as_i32(),
        passed: exit_code == ExitCode::Success,
        fixture_cases_executed: counters.fixture_cases_executed,
        random_valid_cases_executed: counters.random_valid_cases_executed,
        random_rejected_cases: counters.random_rejected_cases,
        exhaustive_valid_cases_executed: counters.exhaustive_valid_cases_executed,
        exhaustive_rejected_cases: counters.exhaustive_rejected_cases,
        event_counts: counters.event_counts,
        result_counts: counters.result_counts,
        duration_ms: started_at.elapsed().as_millis() as u64,
        seed,
        rng_algorithm,
        failure_code,
        case_file: case_path_target
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        coverage,
    };

    let completion_path = match completion_json_path(artifact_dir, run_id) {
        Ok(p) => match write_json_atomic(&p, &completion) {
            Ok(()) => Some(p),
            Err(err) => {
                exit_code = ExitCode::RuntimeOrIpcError;
                diagnostic = format!("{diagnostic}; failed to write completion.json: {err}");
                None
            }
        },
        Err(err) => {
            exit_code = ExitCode::RuntimeOrIpcError;
            diagnostic = format!("{diagnostic}; invalid completion.json path: {err}");
            None
        }
    };

    HarnessReport {
        exit_code,
        completion: Some(completion),
        counterexample,
        case_path: case_path_target,
        completion_path,
        diagnostic,
    }
}

/// Runs regression fixtures, oracle pre-validation, deterministic `proptest` execution,
/// classification-preserving shrinking, and atomic `case.json` / `completion.json` recording.
pub fn run_harness<C, O, S, F>(
    config: &HarnessConfig,
    codec: &C,
    oracle: &mut O,
    strategy: S,
    step_fn: F,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    S: Strategy<Value = (C::State, C::Event)>,
    F: Fn(C::State, C::Event) -> C::Output,
{
    run_harness_inner(
        config,
        codec,
        oracle,
        None::<(
            &fn() -> Box<dyn Iterator<Item = C::State>>,
            &fn() -> Box<dyn Iterator<Item = C::Event>>,
        )>,
        &step_fn,
        |started_at, counters, mode, oracle| {
            run_random_phase(
                config,
                started_at,
                counters,
                mode,
                codec,
                oracle,
                strategy,
                &step_fn,
                |_, _| Ok(()),
            )
        },
    )
}

/// Runs fixtures and then either deterministic `proptest` (`random`) or lazy streaming
/// full-domain verification (`exhaustive` / `auto` below threshold), recording coverage metrics.
pub fn run_harness_with_enumerator<C, O, S, F, SE, EE>(
    config: &HarnessConfig,
    codec: &C,
    oracle: &mut O,
    strategy: S,
    state_enumerator: SE,
    event_enumerator: EE,
    step_fn: F,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    S: Strategy<Value = (C::State, C::Event)>,
    SE: Fn() -> Box<dyn Iterator<Item = C::State>>,
    EE: Fn() -> Box<dyn Iterator<Item = C::Event>>,
    F: Fn(C::State, C::Event) -> C::Output,
{
    run_harness_inner(
        config,
        codec,
        oracle,
        Some((&state_enumerator, &event_enumerator)),
        &step_fn,
        |started_at, counters, mode, oracle| {
            run_random_phase(
                config,
                started_at,
                counters,
                mode,
                codec,
                oracle,
                strategy,
                &step_fn,
                |counters, oracle| {
                    uncovered::record_random(
                        config,
                        counters,
                        codec,
                        oracle,
                        &state_enumerator,
                        &event_enumerator,
                    )
                },
            )
        },
    )
}

fn run_harness_inner<C, O, F, SE, EE, R>(
    config: &HarnessConfig,
    codec: &C,
    oracle: &mut O,
    enumerators: Option<(&SE, &EE)>,
    step_fn: F,
    random_phase: R,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    SE: Fn() -> Box<dyn Iterator<Item = C::State>>,
    EE: Fn() -> Box<dyn Iterator<Item = C::Event>>,
    F: Fn(C::State, C::Event) -> C::Output,
    R: FnOnce(
        Instant,
        RunCounters,
        Option<(ExecutionMode, Option<String>)>,
        &mut O,
    ) -> HarnessReport,
{
    let started_at = Instant::now();
    if let Err(err) = validate_safe_artifact_id("target_id", &config.target_id)
        .and_then(|()| validate_safe_artifact_id("run_id", &config.run_id))
        .and_then(|()| validate_non_empty_digest(&config.ir_digest))
    {
        return HarnessReport {
            exit_code: ExitCode::ConfigOrSyntaxError,
            completion: None,
            counterexample: None,
            case_path: None,
            completion_path: None,
            diagnostic: err.to_string(),
        };
    }

    let spec_ref = config.coverage_spec.as_ref();
    let mut counters = RunCounters::from_spec(spec_ref);

    let (effective_mode, fallback_reason) = match spec_ref {
        Some(sp) => match sp.resolve_execution_mode() {
            Ok(res) => res,
            Err(reason) => {
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    None,
                    ExitCode::ConfigOrSyntaxError,
                    None,
                    reason,
                );
            }
        },
        None => (ExecutionMode::Random, None),
    };
    let resolved_mode = Some((effective_mode, fallback_reason.clone()));

    // Phase 1: strictly load cases.jsonl & decode domain values (Exit 4 on error)
    let loaded = match load_regression_cases_from_file::<C::WireState, C::WireEvent, C::WireResult, _>(
        &config.cases_path,
        &config.required_event_tags,
        |we| codec.event_tag(we),
    ) {
        Ok(items) => items,
        Err(err) => {
            return finalize_run(
                config,
                started_at,
                counters,
                resolved_mode,
                ExitCode::ConfigOrSyntaxError,
                None,
                err.to_string(),
            );
        }
    };

    let mut prepared = Vec::with_capacity(loaded.len());
    for item in loaded {
        let state = match codec.decode_state(&item.case.state) {
            Ok(s) => s,
            Err(reason) => {
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    resolved_mode,
                    ExitCode::ConfigOrSyntaxError,
                    None,
                    format!(
                        "cases.jsonl line {} state decode error: {reason}",
                        item.line_number
                    ),
                );
            }
        };
        let event = match codec.decode_event(&item.case.event) {
            Ok(e) => e,
            Err(reason) => {
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    resolved_mode,
                    ExitCode::ConfigOrSyntaxError,
                    None,
                    format!(
                        "cases.jsonl line {} event decode error: {reason}",
                        item.line_number
                    ),
                );
            }
        };
        prepared.push(PreparedFixture::<C> {
            loaded: item,
            state,
            event,
        });
    }

    // Phase 2: validate ALL fixture states against `inv` BEFORE running any transition (Exit 4 beats Exit 3)
    for fix in &prepared {
        match oracle.validate(&fix.loaded.case.state) {
            Ok(true) => {}
            Ok(false) => {
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    resolved_mode,
                    ExitCode::ConfigOrSyntaxError,
                    None,
                    format!(
                        "cases.jsonl line {} has invalid state according to oracle `inv`",
                        fix.loaded.line_number
                    ),
                );
            }
            Err(err) => {
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    resolved_mode,
                    err.exit_code(),
                    None,
                    err.to_string(),
                );
            }
        }
    }

    // Phase 3: execute fixtures and compare against both Lean `expected` and fixture `expected`
    for fix in &prepared {
        counters.fixture_cases_executed += 1;
        let tag = codec.event_tag(&fix.loaded.case.event).to_owned();
        *counters.event_counts.entry(tag).or_insert(0) += 1;
        let can_state = fix.loaded.case.state.to_canonical_value();
        let can_event = fix.loaded.case.event.to_canonical_value();

        let s_clone = fix.state.clone();
        let e_clone = fix.event.clone();
        let fixture_can = fix.loaded.case.expected.to_canonical_result();
        let input_json = make_case_input(&fix.loaded.case.state, &fix.loaded.case.event);

        match catch_unwind(AssertUnwindSafe(|| step_fn(s_clone, e_clone))) {
            Err(payload) => {
                counters.result_counts.panic += 1;
                counters.record_valid_case_random_or_fixture(spec_ref, can_state, can_event, true);
                let msg = extract_panic_message(payload);
                let rec = build_counterexample(
                    config,
                    CaseStage::Fixtures,
                    FailureSnapshot {
                        input: input_json.clone(),
                        expected: None,
                        fixture_expected: Some(fixture_can.to_json_value()),
                        actual: RecordedActual::panic(msg),
                        invariant_passed: false,
                        postcondition_passed: false,
                        failure_code: HarnessFailureCode::RustPanic,
                    },
                    input_json,
                    0,
                );
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    resolved_mode,
                    ExitCode::ConformanceFailure,
                    Some(rec),
                    format!("fixture line {} panicked", fix.loaded.line_number),
                );
            }
            Ok(output) => {
                let rust_wire = codec.encode_output(&output);
                let rust_can = rust_wire.to_canonical_result();
                match rust_can {
                    CanonicalResult::Ok(_) => counters.result_counts.ok += 1,
                    CanonicalResult::Err(_) => {
                        counters.result_counts.err += 1;
                        counters.record_error_result(spec_ref, &rust_can);
                    }
                }
                counters.record_valid_case_random_or_fixture(spec_ref, can_state, can_event, true);
                let outcome = match oracle.check(
                    &fix.loaded.case.state,
                    &fix.loaded.case.event,
                    &rust_wire,
                ) {
                    Ok(out) => out,
                    Err(err) => {
                        return finalize_run(
                            config,
                            started_at,
                            counters,
                            resolved_mode,
                            err.exit_code(),
                            None,
                            err.to_string(),
                        );
                    }
                };
                let lean_can = outcome.expected.to_canonical_result();
                if lean_can != fixture_can {
                    let rec = build_counterexample(
                        config,
                        CaseStage::Fixtures,
                        FailureSnapshot {
                            input: input_json.clone(),
                            expected: Some(lean_can.to_json_value()),
                            fixture_expected: Some(fixture_can.to_json_value()),
                            actual: RecordedActual::from_canonical_result(&rust_can),
                            invariant_passed: outcome.actual_valid,
                            postcondition_passed: outcome.post,
                            failure_code: HarnessFailureCode::FixtureModelMismatch,
                        },
                        input_json,
                        0,
                    );
                    return finalize_run(
                        config,
                        started_at,
                        counters,
                        resolved_mode,
                        ExitCode::ConformanceFailure,
                        Some(rec),
                        format!(
                            "fixture line {} independent expected disagrees with Lean model",
                            fix.loaded.line_number
                        ),
                    );
                }

                if let ConformanceComparison::Mismatch(m) =
                    compare_outcome(&lean_can, &rust_can, outcome.actual_valid, outcome.post)
                {
                    let code: HarnessFailureCode = m.code.into();
                    let rec = build_counterexample(
                        config,
                        CaseStage::Fixtures,
                        FailureSnapshot {
                            input: input_json.clone(),
                            expected: Some(lean_can.to_json_value()),
                            fixture_expected: Some(fixture_can.to_json_value()),
                            actual: RecordedActual::from_canonical_result(&rust_can),
                            invariant_passed: outcome.actual_valid,
                            postcondition_passed: outcome.post,
                            failure_code: code,
                        },
                        input_json,
                        0,
                    );
                    return finalize_run(
                        config,
                        started_at,
                        counters,
                        resolved_mode,
                        ExitCode::ConformanceFailure,
                        Some(rec),
                        format!(
                            "fixture line {} conformance mismatch: {code}",
                            fix.loaded.line_number
                        ),
                    );
                }
            }
        }
    }

    // Phase 4: Either Exhaustive scan OR deterministic Proptest execution
    if effective_mode == ExecutionMode::Exhaustive {
        let Some((state_enumerator, event_enumerator)) = enumerators else {
            return finalize_run(
                config,
                started_at,
                counters,
                resolved_mode,
                ExitCode::ConfigOrSyntaxError,
                None,
                "exhaustive mode requires state/event enumerators".to_owned(),
            );
        };
        return run_exhaustive_phase(
            config,
            started_at,
            counters,
            resolved_mode,
            codec,
            oracle,
            state_enumerator,
            event_enumerator,
            step_fn,
        );
    }

    random_phase(started_at, counters, resolved_mode, oracle)
}

#[allow(clippy::too_many_arguments)]
fn run_exhaustive_phase<C, O, F, SE, EE>(
    config: &HarnessConfig,
    started_at: Instant,
    mut counters: RunCounters,
    resolved_mode: Option<(ExecutionMode, Option<String>)>,
    codec: &C,
    oracle: &mut O,
    state_enumerator: SE,
    event_enumerator: EE,
    step_fn: F,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    SE: Fn() -> Box<dyn Iterator<Item = C::State>>,
    EE: Fn() -> Box<dyn Iterator<Item = C::Event>>,
    F: Fn(C::State, C::Event) -> C::Output,
{
    let spec_ref = config.coverage_spec.as_ref();
    let events: Vec<C::Event> = event_enumerator().collect();
    if events.is_empty() {
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::ConfigOrSyntaxError,
            None,
            "event enumerator yielded 0 events in exhaustive mode".to_owned(),
        );
    }

    struct PreparedEvent<E, WE> {
        domain: E,
        wire: WE,
        can: CanonicalValue,
        tag: String,
    }
    let prepared_events: Vec<PreparedEvent<C::Event, C::WireEvent>> = events
        .into_iter()
        .map(|ev| {
            let wire = codec.encode_event(&ev);
            let can = wire.to_canonical_value();
            let tag = codec.event_tag(&wire).to_owned();
            PreparedEvent {
                domain: ev,
                wire,
                can,
                tag,
            }
        })
        .collect();

    if let Some(schema) = spec_ref.and_then(|spec| spec.event_schema.as_ref()) {
        if prepared_events
            .iter()
            .any(|ev| !schema.is_in_domain(&ev.can))
        {
            return finalize_run(
                config,
                started_at,
                counters,
                resolved_mode,
                ExitCode::ConfigOrSyntaxError,
                None,
                "event enumerator yielded an event outside the configured domain".to_owned(),
            );
        }
    }

    for state in state_enumerator() {
        let wire_state = codec.encode_state(&state);
        let can_state = wire_state.to_canonical_value();
        if spec_ref
            .and_then(|spec| spec.state_schema.as_ref())
            .is_some_and(|schema| !schema.is_in_domain(&can_state))
        {
            return finalize_run(
                config,
                started_at,
                counters,
                resolved_mode,
                ExitCode::ConfigOrSyntaxError,
                None,
                "state enumerator yielded a state outside the configured domain".to_owned(),
            );
        }
        match oracle.validate(&wire_state) {
            Ok(false) => {
                counters.exhaustive_rejected_cases = counters
                    .exhaustive_rejected_cases
                    .saturating_add(prepared_events.len());
                continue;
            }
            Err(err) => {
                return finalize_run(
                    config,
                    started_at,
                    counters,
                    resolved_mode,
                    err.exit_code(),
                    None,
                    err.to_string(),
                );
            }
            Ok(true) => {}
        }

        let state_seen_in_fixtures = counters.fixture_states.contains(&can_state);
        let state_in_dom = counters.record_exhaustive_valid_state(spec_ref, &can_state);

        for ev in &prepared_events {
            counters.exhaustive_valid_cases_executed += 1;
            *counters.event_counts.entry(ev.tag.clone()).or_insert(0) += 1;
            counters.record_exhaustive_valid_input(
                state_in_dom,
                state_seen_in_fixtures,
                &can_state,
                &ev.can,
            );

            let input_json = make_case_input(&wire_state, &ev.wire);
            let s_clone = state.clone();
            let e_clone = ev.domain.clone();
            match catch_unwind(AssertUnwindSafe(|| step_fn(s_clone, e_clone))) {
                Err(payload) => {
                    counters.result_counts.panic += 1;
                    let msg = extract_panic_message(payload);
                    let rec = build_counterexample(
                        config,
                        CaseStage::Exhaustive,
                        FailureSnapshot {
                            input: input_json.clone(),
                            expected: None,
                            fixture_expected: None,
                            actual: RecordedActual::panic(msg),
                            invariant_passed: false,
                            postcondition_passed: false,
                            failure_code: HarnessFailureCode::RustPanic,
                        },
                        input_json,
                        0,
                    );
                    return finalize_run(
                        config,
                        started_at,
                        counters,
                        resolved_mode,
                        ExitCode::ConformanceFailure,
                        Some(rec),
                        "exhaustive conformance panic: RUST_PANIC".to_owned(),
                    );
                }
                Ok(output) => {
                    let rust_wire = codec.encode_output(&output);
                    let rust_can = rust_wire.to_canonical_result();
                    match rust_can {
                        CanonicalResult::Ok(_) => counters.result_counts.ok += 1,
                        CanonicalResult::Err(_) => {
                            counters.result_counts.err += 1;
                            counters.record_error_result(spec_ref, &rust_can);
                        }
                    }
                    let outcome = match oracle.check(&wire_state, &ev.wire, &rust_wire) {
                        Ok(out) => out,
                        Err(err) => {
                            return finalize_run(
                                config,
                                started_at,
                                counters,
                                resolved_mode,
                                err.exit_code(),
                                None,
                                err.to_string(),
                            );
                        }
                    };
                    let lean_can = outcome.expected.to_canonical_result();
                    if let ConformanceComparison::Mismatch(m) =
                        compare_outcome(&lean_can, &rust_can, outcome.actual_valid, outcome.post)
                    {
                        let code: HarnessFailureCode = m.code.into();
                        let rec = build_counterexample(
                            config,
                            CaseStage::Exhaustive,
                            FailureSnapshot {
                                input: input_json.clone(),
                                expected: Some(lean_can.to_json_value()),
                                fixture_expected: None,
                                actual: RecordedActual::from_canonical_result(&rust_can),
                                invariant_passed: outcome.actual_valid,
                                postcondition_passed: outcome.post,
                                failure_code: code,
                            },
                            input_json,
                            0,
                        );
                        return finalize_run(
                            config,
                            started_at,
                            counters,
                            resolved_mode,
                            ExitCode::ConformanceFailure,
                            Some(rec),
                            format!("exhaustive conformance failure: {code}"),
                        );
                    }
                }
            }
        }
    }

    counters.exhaustive_scan_completed = true;
    if counters.exhaustive_valid_cases_executed == 0 {
        let diag = format!(
            "exhaustive scan found 0 valid states in configured domain (rejected {} inputs)",
            counters.exhaustive_rejected_cases
        );
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::InsufficientCases,
            None,
            diag,
        );
    }

    if let Err(err) = uncovered::record_exhaustive(
        config,
        &counters,
        prepared_events.iter().map(|event| &event.can),
    ) {
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::RuntimeOrIpcError,
            None,
            format!("could not record uncovered inputs: {err}"),
        );
    }

    finalize_run(
        config,
        started_at,
        counters,
        resolved_mode,
        ExitCode::Success,
        None,
        "all regression fixtures and exhaustive domain cases passed".to_owned(),
    )
}

fn proptest_runner(config: &HarnessConfig) -> TestRunner {
    let mut pt_cfg = ProptestConfig {
        cases: config.proptest_cases,
        max_local_rejects: config.max_rejects,
        max_global_rejects: config.max_rejects,
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        rng_algorithm: RngAlgorithm::ChaCha,
        fork: false,
        timeout: 0,
        verbose: 0,
        max_shrink_time: 0,
        max_shrink_iters: config.max_shrink_iters,
        ..ProptestConfig::default()
    };
    pt_cfg.source_file = None;

    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &chacha_seed_bytes(config.seed));
    TestRunner::new_with_rng(pt_cfg, rng)
}

#[allow(clippy::too_many_arguments)]
fn run_random_phase<C, O, S, F>(
    config: &HarnessConfig,
    started_at: Instant,
    mut counters: RunCounters,
    resolved_mode: Option<(ExecutionMode, Option<String>)>,
    codec: &C,
    oracle: &mut O,
    strategy: S,
    step_fn: F,
    record_uncovered: impl FnOnce(&RunCounters, &mut O) -> Result<(), String>,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    S: Strategy<Value = (C::State, C::Event)>,
    F: Fn(C::State, C::Event) -> C::Output,
{
    let spec_ref = config.coverage_spec.as_ref();
    if config.proptest_cases == 0 {
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::InsufficientCases,
            None,
            "proptest_cases must be > 0".to_owned(),
        );
    }

    let mut runner = proptest_runner(config);

    let loop_state = RefCell::new(ProptestLoopState {
        oracle,
        counters: &mut counters,
        first_failure: None,
        best_shrunk: None,
        fatal_error: None,
        shrink_steps: 0,
    });

    let proptest_res = runner.run(&strategy, |(state, event)| {
        let (is_shrinking, aborted_fatal) = {
            let guard = loop_state.borrow();
            (guard.first_failure.is_some(), guard.fatal_error.is_some())
        };
        if aborted_fatal {
            return Ok(());
        }

        let wire_state = codec.encode_state(&state);
        let wire_event = codec.encode_event(&event);
        let input_json = make_case_input(&wire_state, &wire_event);

        // Validate input state via oracle (release RefCell borrow before user catch_unwind!)
        {
            let mut guard = loop_state.borrow_mut();
            match guard.oracle.validate(&wire_state) {
                Ok(true) => {
                    if !is_shrinking {
                        guard.counters.random_valid_cases_executed += 1;
                        let tag = codec.event_tag(&wire_event).to_owned();
                        *guard.counters.event_counts.entry(tag).or_insert(0) += 1;
                        let can_state = wire_state.to_canonical_value();
                        let can_event = wire_event.to_canonical_value();
                        guard.counters.record_valid_case_random_or_fixture(
                            spec_ref, can_state, can_event, false,
                        );
                    }
                }
                Ok(false) => {
                    if !is_shrinking {
                        guard.counters.random_rejected_cases += 1;
                        return Err(TestCaseError::reject("inv false"));
                    }
                    // Invalid shrink candidate: discard without changing reject/valid counters
                    return Ok(());
                }
                Err(err) => {
                    guard.fatal_error = Some(err);
                    return if is_shrinking {
                        Ok(())
                    } else {
                        Err(TestCaseError::fail("fatal oracle IPC error"))
                    };
                }
            }
        }

        // Run Rust transition under catch_unwind with NO RefCell borrows held
        let s_clone = state.clone();
        let e_clone = event.clone();
        let exec_res = catch_unwind(AssertUnwindSafe(|| step_fn(s_clone, e_clone)));

        match exec_res {
            Err(payload) => {
                let msg = extract_panic_message(payload);
                let snap = FailureSnapshot {
                    input: input_json,
                    expected: None,
                    fixture_expected: None,
                    actual: RecordedActual::panic(msg),
                    invariant_passed: false,
                    postcondition_passed: false,
                    failure_code: HarnessFailureCode::RustPanic,
                };
                let mut guard = loop_state.borrow_mut();
                if !is_shrinking {
                    guard.counters.result_counts.panic += 1;
                    guard.first_failure = Some(snap.clone());
                    guard.best_shrunk = Some(snap);
                    Err(TestCaseError::fail("rust panic"))
                } else if guard
                    .first_failure
                    .as_ref()
                    .is_some_and(|f| f.failure_code == snap.failure_code)
                {
                    guard.best_shrunk = Some(snap);
                    guard.shrink_steps += 1;
                    Err(TestCaseError::fail("shrunk rust panic"))
                } else {
                    Ok(())
                }
            }
            Ok(output) => {
                let rust_wire = codec.encode_output(&output);
                let rust_can = rust_wire.to_canonical_result();
                let mut guard = loop_state.borrow_mut();
                if !is_shrinking {
                    match rust_can {
                        CanonicalResult::Ok(_) => guard.counters.result_counts.ok += 1,
                        CanonicalResult::Err(_) => {
                            guard.counters.result_counts.err += 1;
                            guard.counters.record_error_result(spec_ref, &rust_can);
                        }
                    }
                }
                let outcome = match guard.oracle.check(&wire_state, &wire_event, &rust_wire) {
                    Ok(out) => out,
                    Err(err) => {
                        guard.fatal_error = Some(err);
                        return if is_shrinking {
                            Ok(())
                        } else {
                            Err(TestCaseError::fail("fatal oracle IPC error"))
                        };
                    }
                };

                let lean_can = outcome.expected.to_canonical_result();
                match compare_outcome(&lean_can, &rust_can, outcome.actual_valid, outcome.post) {
                    ConformanceComparison::Match => Ok(()),
                    ConformanceComparison::Mismatch(m) => {
                        let code: HarnessFailureCode = m.code.into();
                        let snap = FailureSnapshot {
                            input: input_json,
                            expected: Some(lean_can.to_json_value()),
                            fixture_expected: None,
                            actual: RecordedActual::from_canonical_result(&rust_can),
                            invariant_passed: outcome.actual_valid,
                            postcondition_passed: outcome.post,
                            failure_code: code,
                        };
                        if !is_shrinking {
                            guard.first_failure = Some(snap.clone());
                            guard.best_shrunk = Some(snap);
                            Err(TestCaseError::fail("conformance mismatch"))
                        } else if guard
                            .first_failure
                            .as_ref()
                            .is_some_and(|f| f.failure_code == code)
                        {
                            guard.best_shrunk = Some(snap);
                            guard.shrink_steps += 1;
                            Err(TestCaseError::fail("shrunk conformance mismatch"))
                        } else {
                            Ok(())
                        }
                    }
                }
            }
        }
    });

    let finished = loop_state.into_inner();
    if let Some(err) = finished.fatal_error {
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            err.exit_code(),
            None,
            err.to_string(),
        );
    }

    if let Some(orig) = finished.first_failure {
        let orig_input = orig.input.clone();
        let shrunk = finished.best_shrunk.unwrap_or(orig);
        let code = shrunk.failure_code;
        let rec = build_counterexample(
            config,
            CaseStage::Proptest,
            shrunk,
            orig_input,
            finished.shrink_steps,
        );
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::ConformanceFailure,
            Some(rec),
            format!("proptest conformance failure: {code}"),
        );
    }

    if proptest_res.is_err()
        || finished.counters.random_valid_cases_executed < config.proptest_cases as usize
    {
        let diag = format!(
            "insufficient valid test cases: {} < {}",
            finished.counters.random_valid_cases_executed, config.proptest_cases
        );
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::InsufficientCases,
            None,
            diag,
        );
    }

    if let Err(err) = record_uncovered(finished.counters, finished.oracle) {
        return finalize_run(
            config,
            started_at,
            counters,
            resolved_mode,
            ExitCode::RuntimeOrIpcError,
            None,
            format!("could not record uncovered inputs: {err}"),
        );
    }

    finalize_run(
        config,
        started_at,
        counters,
        resolved_mode,
        ExitCode::Success,
        None,
        "all regression fixtures and proptest cases passed".to_owned(),
    )
}

/// Replays a single saved counterexample (`case.json`) without implicit IR conversion.
pub fn run_replay<C, O, F>(
    config: &ReplayConfig,
    codec: &C,
    oracle: &mut O,
    step_fn: F,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    F: Fn(C::State, C::Event) -> C::Output,
{
    run_replay_inner(config, codec, oracle, step_fn, |_, _| {
        Err((
            ExitCode::ConfigOrSyntaxError,
            "trace replay requires a trace-enabled generated harness".to_owned(),
        ))
    })
}

fn run_replay_inner<C, O, F, R>(
    config: &ReplayConfig,
    codec: &C,
    oracle: &mut O,
    step_fn: F,
    run_trace: R,
) -> HarnessReport
where
    C: BridgeCodec,
    O: OracleSession,
    F: Fn(C::State, C::Event) -> C::Output,
    R: FnOnce(
        &CounterexampleRecord,
        &mut O,
    ) -> Result<(RunCounters, Option<FailureSnapshot>), (ExitCode, String)>,
{
    let started_at = Instant::now();
    if let Err(err) = validate_safe_artifact_id("target_id", &config.target_id)
        .and_then(|()| validate_safe_artifact_id("run_id", &config.run_id))
        .and_then(|()| validate_non_empty_digest(&config.ir_digest))
    {
        return HarnessReport {
            exit_code: ExitCode::ConfigOrSyntaxError,
            completion: None,
            counterexample: None,
            case_path: None,
            completion_path: None,
            diagnostic: err.to_string(),
        };
    }

    let counters = RunCounters::default();
    let saved = match load_counterexample_record(&config.case_path) {
        Ok(rec) => rec,
        Err(err) => {
            return finalize_run_inner(
                &config.target_id,
                &config.run_id,
                &config.ir_digest,
                &config.artifact_dir,
                config.fallback_seed,
                "ChaCha".to_owned(),
                started_at,
                counters,
                None,
                ExitCode::ConfigOrSyntaxError,
                None,
                format!("failed to load saved counterexample: {err}"),
            );
        }
    };

    let mut counters = counters;
    let seed = saved.seed;
    let rng_algorithm = saved.rng_algorithm.clone();

    let finalize_with_saved = |counters: RunCounters,
                               exit_code: ExitCode,
                               counterexample: Option<CounterexampleRecord>,
                               diagnostic: String| {
        finalize_run_inner(
            &config.target_id,
            &config.run_id,
            &config.ir_digest,
            &config.artifact_dir,
            seed,
            rng_algorithm.clone(),
            started_at,
            counters,
            None,
            exit_code,
            counterexample,
            diagnostic,
        )
    };

    if saved.target_id != config.target_id {
        return finalize_with_saved(
            counters,
            ExitCode::ConfigOrSyntaxError,
            None,
            format!(
                "counterexample target_id '{}' does not match configured target '{}'",
                saved.target_id, config.target_id
            ),
        );
    }
    if saved.ir_digest != config.ir_digest {
        return finalize_with_saved(
            counters,
            ExitCode::ConfigOrSyntaxError,
            None,
            format!(
                "counterexample ir_digest '{}' does not match current '{}'; implicit conversion is disabled",
                saved.ir_digest, config.ir_digest
            ),
        );
    }
    if (saved.stage == CaseStage::Fixtures
        || saved.failure_code == HarnessFailureCode::FixtureModelMismatch)
        && saved.fixture_expected.is_none()
    {
        return finalize_with_saved(
            counters,
            ExitCode::ConfigOrSyntaxError,
            None,
            "fixture counterexample missing required `fixture_expected` field".to_owned(),
        );
    }

    if saved.stage == CaseStage::Trace {
        return match run_trace(&saved, oracle) {
            Ok((counters, Some(failure))) => {
                let mut rec = saved;
                rec.run_id.clone_from(&config.run_id);
                rec.shrunk_input = failure.input;
                rec.expected = failure.expected;
                rec.actual = failure.actual;
                rec.invariant_passed = failure.invariant_passed;
                rec.postcondition_passed = failure.postcondition_passed;
                rec.failure_code = failure.failure_code;
                rec.dependency_versions = build_dependency_versions(&config.dependency_versions);
                let diagnostic = format!("replayed trace failed conformance: {}", rec.failure_code);
                finalize_with_saved(
                    counters,
                    ExitCode::ConformanceFailure,
                    Some(rec),
                    diagnostic,
                )
            }
            Ok((counters, None)) => finalize_with_saved(
                counters,
                ExitCode::Success,
                None,
                "replayed trace passed conformance".to_owned(),
            ),
            Err((code, diagnostic)) => finalize_with_saved(counters, code, None, diagnostic),
        };
    }

    let wire_state: C::WireState = match decode_strict_json_value(&saved.shrunk_input.state) {
        Ok(w) => w,
        Err(reason) => {
            return finalize_with_saved(
                counters,
                ExitCode::ConfigOrSyntaxError,
                None,
                format!("saved input state schema mismatch: {reason}"),
            );
        }
    };
    let wire_event: C::WireEvent = match decode_strict_json_value(&saved.shrunk_input.event) {
        Ok(w) => w,
        Err(reason) => {
            return finalize_with_saved(
                counters,
                ExitCode::ConfigOrSyntaxError,
                None,
                format!("saved input event schema mismatch: {reason}"),
            );
        }
    };
    let fix_can: Option<CanonicalResult> = match &saved.fixture_expected {
        Some(val) => match decode_strict_json_value::<C::WireResult>(val) {
            Ok(w) => Some(w.to_canonical_result()),
            Err(reason) => {
                return finalize_with_saved(
                    counters,
                    ExitCode::ConfigOrSyntaxError,
                    None,
                    format!("saved fixture_expected schema mismatch: {reason}"),
                );
            }
        },
        None => None,
    };

    let state = match codec.decode_state(&wire_state) {
        Ok(s) => s,
        Err(reason) => {
            return finalize_with_saved(
                counters,
                ExitCode::ConfigOrSyntaxError,
                None,
                format!("saved state decode error: {reason}"),
            );
        }
    };
    let event = match codec.decode_event(&wire_event) {
        Ok(e) => e,
        Err(reason) => {
            return finalize_with_saved(
                counters,
                ExitCode::ConfigOrSyntaxError,
                None,
                format!("saved event decode error: {reason}"),
            );
        }
    };

    match oracle.validate(&wire_state) {
        Ok(true) => {}
        Ok(false) => {
            return finalize_with_saved(
                counters,
                ExitCode::ConfigOrSyntaxError,
                None,
                "saved counterexample state fails oracle invariant `inv`".to_owned(),
            );
        }
        Err(err) => {
            return finalize_with_saved(counters, err.exit_code(), None, err.to_string());
        }
    }

    match saved.stage {
        CaseStage::Fixtures => counters.fixture_cases_executed = 1,
        CaseStage::Proptest => counters.random_valid_cases_executed = 1,
        CaseStage::Exhaustive => counters.exhaustive_valid_cases_executed = 1,
        CaseStage::Trace => unreachable!("trace replay dispatched above"),
    }
    let tag = codec.event_tag(&wire_event).to_owned();
    *counters.event_counts.entry(tag).or_insert(0) += 1;

    let canonical_shrunk = make_case_input(&wire_state, &wire_event);
    let fix_can_json = fix_can.as_ref().map(CanonicalResult::to_json_value);

    let build_replay_case = |failure_code: HarnessFailureCode,
                             expected: Option<serde_json::Value>,
                             actual: RecordedActual,
                             invariant_passed: bool,
                             postcondition_passed: bool| {
        CounterexampleRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: config.target_id.clone(),
            run_id: config.run_id.clone(),
            ir_digest: config.ir_digest.clone(),
            stage: saved.stage,
            failure_code,
            original_input: saved.original_input.clone(),
            shrunk_input: canonical_shrunk.clone(),
            shrink_steps: saved.shrink_steps,
            expected,
            fixture_expected: fix_can_json.clone(),
            actual,
            invariant_passed,
            postcondition_passed,
            seed: saved.seed,
            rng_algorithm: saved.rng_algorithm.clone(),
            dependency_versions: build_dependency_versions(&config.dependency_versions),
        }
    };

    match catch_unwind(AssertUnwindSafe(|| step_fn(state, event))) {
        Err(payload) => {
            counters.result_counts.panic += 1;
            let msg = extract_panic_message(payload);
            let rec = build_replay_case(
                HarnessFailureCode::RustPanic,
                None,
                RecordedActual::panic(msg),
                false,
                false,
            );
            finalize_with_saved(
                counters,
                ExitCode::ConformanceFailure,
                Some(rec),
                "replayed counterexample panicked".to_owned(),
            )
        }
        Ok(output) => {
            let rust_wire = codec.encode_output(&output);
            let rust_can = rust_wire.to_canonical_result();
            match rust_can {
                CanonicalResult::Ok(_) => counters.result_counts.ok += 1,
                CanonicalResult::Err(_) => counters.result_counts.err += 1,
            }

            let outcome = match oracle.check(&wire_state, &wire_event, &rust_wire) {
                Ok(out) => out,
                Err(err) => {
                    return finalize_with_saved(counters, err.exit_code(), None, err.to_string());
                }
            };
            let lean_can = outcome.expected.to_canonical_result();

            if let Some(ref fc) = fix_can {
                if lean_can != *fc {
                    let rec = build_replay_case(
                        HarnessFailureCode::FixtureModelMismatch,
                        Some(lean_can.to_json_value()),
                        RecordedActual::from_canonical_result(&rust_can),
                        outcome.actual_valid,
                        outcome.post,
                    );
                    return finalize_with_saved(
                        counters,
                        ExitCode::ConformanceFailure,
                        Some(rec),
                        "replayed fixture independent expected disagrees with Lean model"
                            .to_owned(),
                    );
                }
            }

            match compare_outcome(&lean_can, &rust_can, outcome.actual_valid, outcome.post) {
                ConformanceComparison::Mismatch(m) => {
                    let code: HarnessFailureCode = m.code.into();
                    let rec = build_replay_case(
                        code,
                        Some(lean_can.to_json_value()),
                        RecordedActual::from_canonical_result(&rust_can),
                        outcome.actual_valid,
                        outcome.post,
                    );
                    finalize_with_saved(
                        counters,
                        ExitCode::ConformanceFailure,
                        Some(rec),
                        format!("replayed counterexample failed conformance: {code}"),
                    )
                }
                ConformanceComparison::Match => finalize_with_saved(
                    counters,
                    ExitCode::Success,
                    None,
                    "replayed counterexample passed conformance".to_owned(),
                ),
            }
        }
    }
}

fn decode_strict_json_value<T: DeserializeOwned>(val: &serde_json::Value) -> Result<T, String> {
    let serialized = serde_json::to_string(val).map_err(|e| e.to_string())?;
    parse_strict::<T>(&serialized).map_err(|e| e.to_string())
}

fn build_counterexample(
    config: &HarnessConfig,
    stage: CaseStage,
    snapshot: FailureSnapshot,
    original_input: CaseInput,
    shrink_steps: usize,
) -> CounterexampleRecord {
    CounterexampleRecord {
        schema_version: RECORD_SCHEMA_VERSION,
        target_id: config.target_id.clone(),
        run_id: config.run_id.clone(),
        ir_digest: config.ir_digest.clone(),
        stage,
        failure_code: snapshot.failure_code,
        original_input,
        shrunk_input: snapshot.input,
        shrink_steps,
        expected: snapshot.expected,
        fixture_expected: snapshot.fixture_expected,
        actual: snapshot.actual,
        invariant_passed: snapshot.invariant_passed,
        postcondition_passed: snapshot.postcondition_passed,
        seed: config.seed,
        rng_algorithm: "ChaCha".to_owned(),
        dependency_versions: build_dependency_versions(&config.dependency_versions),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage::VerificationMode;
    use crate::protocol::{WireResult, WireUnitEnum};
    use crate::record::verify_completion_record;
    use crate::strict_json::{parse_strict, u8_str};
    use crate::test_support::TestTempDir;
    use proptest::prelude::*;
    use std::fs;

    // Deliberately does NOT implement Serialize, Deserialize, or PartialEq (orphan rule check).
    #[derive(Clone, Debug)]
    struct DomainState {
        count: u8,
    }

    #[derive(Clone, Debug)]
    enum DomainEvent {
        Inc,
        Dec,
    }

    #[derive(Clone, Debug)]
    enum DomainError {
        Full,
        Empty,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WireState {
        #[serde(with = "u8_str")]
        count: u8,
    }

    impl ToCanonicalValue for WireState {
        fn to_canonical_value(&self) -> crate::value::CanonicalValue {
            let mut m = BTreeMap::new();
            m.insert(
                "count".to_owned(),
                crate::value::CanonicalValue::U8(self.count),
            );
            crate::value::CanonicalValue::Struct(m)
        }
    }

    struct CounterCodec;

    impl BridgeCodec for CounterCodec {
        type State = DomainState;
        type Event = DomainEvent;
        type Output = Result<DomainState, DomainError>;
        type WireState = WireState;
        type WireEvent = WireUnitEnum;
        type WireResult = WireResult<WireState, WireUnitEnum>;

        fn encode_state(&self, state: &Self::State) -> Self::WireState {
            WireState { count: state.count }
        }

        fn decode_state(&self, wire: &Self::WireState) -> Result<Self::State, String> {
            Ok(DomainState { count: wire.count })
        }

        fn encode_event(&self, event: &Self::Event) -> Self::WireEvent {
            let tag = match event {
                DomainEvent::Inc => "Inc",
                DomainEvent::Dec => "Dec",
            };
            WireUnitEnum {
                tag: tag.to_owned(),
            }
        }

        fn decode_event(&self, wire: &Self::WireEvent) -> Result<Self::Event, String> {
            match wire.tag.as_str() {
                "Inc" => Ok(DomainEvent::Inc),
                "Dec" => Ok(DomainEvent::Dec),
                other => Err(format!("unknown event {other}")),
            }
        }

        fn encode_output(&self, output: &Self::Output) -> Self::WireResult {
            match output {
                Ok(s) => WireResult::Ok(self.encode_state(s)),
                Err(DomainError::Full) => WireResult::Err(WireUnitEnum {
                    tag: "Full".to_owned(),
                }),
                Err(DomainError::Empty) => WireResult::Err(WireUnitEnum {
                    tag: "Empty".to_owned(),
                }),
            }
        }

        fn event_tag<'a>(&self, wire: &'a Self::WireEvent) -> &'a str {
            &wire.tag
        }
    }

    struct MockOracle {
        max_valid: u8,
        invalid_specific: Option<u8>,
        fail_validate_at: Option<usize>,
        fail_check_at: Option<usize>,
        validate_calls: usize,
        check_calls: usize,
    }

    impl MockOracle {
        fn healthy(max_valid: u8) -> Self {
            Self {
                max_valid,
                invalid_specific: None,
                fail_validate_at: None,
                fail_check_at: None,
                validate_calls: 0,
                check_calls: 0,
            }
        }
    }

    impl OracleSession for MockOracle {
        fn validate<S: Serialize>(&mut self, state: &S) -> Result<bool, OracleError> {
            self.validate_calls += 1;
            if self.fail_validate_at == Some(self.validate_calls) {
                return Err(OracleError::UnexpectedEof {
                    stderr: "mock validate crash".to_owned(),
                });
            }
            let ws: WireState =
                serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
            let valid = ws.count <= self.max_valid && self.invalid_specific != Some(ws.count);
            Ok(valid)
        }

        fn check<S: Serialize, E: Serialize, R: Serialize + DeserializeOwned>(
            &mut self,
            state: &S,
            event: &E,
            actual: &R,
        ) -> Result<CheckOutcome<R>, OracleError> {
            self.check_calls += 1;
            if self.fail_check_at == Some(self.check_calls) {
                return Err(OracleError::Timeout {
                    timeout: std::time::Duration::from_millis(50),
                    stderr: "mock timeout".to_owned(),
                });
            }
            let ws: WireState =
                serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
            let we: WireUnitEnum =
                serde_json::from_value(serde_json::to_value(event).unwrap()).unwrap();
            let act: WireResult<WireState, WireUnitEnum> =
                serde_json::from_value(serde_json::to_value(actual).unwrap()).unwrap();

            let expected_wire = match we.tag.as_str() {
                "Inc" if ws.count < self.max_valid => WireResult::Ok(WireState {
                    count: ws.count + 1,
                }),
                "Inc" => WireResult::Err(WireUnitEnum {
                    tag: "Full".to_owned(),
                }),
                "Dec" if ws.count > 0 => WireResult::Ok(WireState {
                    count: ws.count - 1,
                }),
                "Dec" => WireResult::Err(WireUnitEnum {
                    tag: "Empty".to_owned(),
                }),
                _ => unreachable!(),
            };
            let actual_valid = match &act {
                WireResult::Ok(s) => {
                    s.count <= self.max_valid && self.invalid_specific != Some(s.count)
                }
                WireResult::Err(_) => true,
            };
            let post = act == expected_wire;
            let exp_json = serde_json::to_value(&expected_wire).unwrap();
            Ok(CheckOutcome {
                expected: serde_json::from_value(exp_json).unwrap(),
                actual_valid,
                post,
            })
        }
    }

    fn healthy_step(s: DomainState, e: DomainEvent) -> Result<DomainState, DomainError> {
        match e {
            DomainEvent::Inc if s.count < 3 => Ok(DomainState { count: s.count + 1 }),
            DomainEvent::Dec if s.count > 0 => Ok(DomainState { count: s.count - 1 }),
            DomainEvent::Inc => Err(DomainError::Full),
            DomainEvent::Dec => Err(DomainError::Empty),
        }
    }

    fn write_cases(dir: &std::path::Path, content: &str) -> PathBuf {
        let p = dir.join("cases.jsonl");
        fs::write(&p, content).unwrap();
        p
    }

    fn base_config(tmp: &TestTempDir, run_id: &str, cases_path: PathBuf) -> HarnessConfig {
        let mut cfg = HarnessConfig::new("Counter", run_id, "digest-v1", cases_path);
        cfg.required_event_tags = vec!["Inc".to_owned(), "Dec".to_owned()];
        cfg.proptest_cases = 20;
        cfg.max_rejects = 200;
        cfg.seed = 42;
        cfg.artifact_dir = tmp.path().join("artifacts");
        cfg.dependency_versions
            .insert("proptest".to_owned(), "1.12.0".to_owned());
        cfg
    }

    const VALID_FIXTURES: &str = concat!(
        r#"{"state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#,
        "\n",
        r#"{"state":{"count":"0"},"event":{"tag":"Dec"},"expected":{"err":{"tag":"Empty"}}}"#,
        "\n"
    );

    #[test]
    fn happy_path_runs_fixtures_and_proptest_and_writes_verified_completion_without_regressions_dir(
    ) {
        let tmp = TestTempDir::new("p1-5a-happy");
        let cases_path = write_cases(tmp.path(), VALID_FIXTURES);
        let cfg = base_config(&tmp, "run-ok", cases_path);
        let mut oracle = MockOracle::healthy(3);

        let report = run_harness(
            &cfg,
            &CounterCodec,
            &mut oracle,
            (
                0u8..=5u8,
                prop_oneof![Just(DomainEvent::Inc), Just(DomainEvent::Dec)],
            )
                .prop_map(|(c, e)| (DomainState { count: c }, e)),
            healthy_step,
        );

        assert_eq!(report.exit_code, ExitCode::Success);
        assert!(report.case_path.is_none());
        assert!(report.counterexample.is_none());
        let comp_path = report.completion_path.as_ref().unwrap();
        let verified = verify_completion_record(comp_path, "Counter", "run-ok", "digest-v1")
            .expect("fresh completion record must verify");
        assert!(verified.passed);
        assert_eq!(verified.fixture_cases_executed, 2);
        assert_eq!(verified.random_valid_cases_executed, 20);
        assert!(verified.random_rejected_cases > 0);
        assert!(!tmp.path().join("proptest-regressions").exists());
        assert!(!std::path::Path::new("proptest-regressions").exists());
    }

    #[test]
    fn fixture_phase_ordering_model_mismatch_impl_mismatch_and_clean_exit4_completion() {
        let tmp = TestTempDir::new("p1-5a-fixtures");

        // 1. Line 1 fails conformance vs healthy_step, but Line 2 has invalid state (count=9):
        // Phase 2 `inv` validation of ALL fixtures must return Exit 4 (not Exit 3!) + completion.json.
        let invalid_line2 = concat!(
            r#"{"state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#,
            "\n",
            r#"{"state":{"count":"0"},"event":{"tag":"Dec"},"expected":{"err":{"tag":"Empty"}}}"#,
            "\n",
            r#"{"state":{"count":"9"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}"#,
            "\n"
        );
        let cfg_exit4 = base_config(&tmp, "run-exit4", write_cases(tmp.path(), invalid_line2));
        let mut oracle = MockOracle::healthy(3);
        let rep4 = run_harness(
            &cfg_exit4,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            |_s, _e| Err(DomainError::Full),
        );
        assert_eq!(rep4.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(rep4.case_path.is_none());
        let comp4 = verify_completion_record(
            rep4.completion_path.as_ref().unwrap(),
            "Counter",
            "run-exit4",
            "digest-v1",
        )
        .unwrap();
        assert_eq!(comp4.exit_code, 4);
        assert!(!comp4.passed);

        // 2. Fixture independent `expected` disagrees with Lean model (`FIXTURE_MODEL_MISMATCH`)
        let bad_fixture_exp = concat!(
            r#"{"state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"2"}}}"#,
            "\n",
            r#"{"state":{"count":"0"},"event":{"tag":"Dec"},"expected":{"err":{"tag":"Empty"}}}"#,
            "\n"
        );
        let cfg_model = base_config(&tmp, "run-model", write_cases(tmp.path(), bad_fixture_exp));
        let rep_model = run_harness(
            &cfg_model,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_model.exit_code, ExitCode::ConformanceFailure);
        let rec_model = rep_model.counterexample.as_ref().unwrap();
        assert_eq!(rec_model.stage, CaseStage::Fixtures);
        assert_eq!(
            rec_model.failure_code,
            HarnessFailureCode::FixtureModelMismatch
        );
        assert!(rec_model.invariant_passed);
        assert!(rec_model.postcondition_passed);
        assert_eq!(
            rec_model.expected,
            Some(serde_json::json!({"ok":{"count":"1"}}))
        );
        assert_eq!(
            rec_model.fixture_expected,
            Some(serde_json::json!({"ok":{"count":"2"}}))
        );

        // 3. Fixture matches Lean model, buggy Rust differs -> RESULT_VALUE_MISMATCH
        let cfg_rust = base_config(&tmp, "run-rust", write_cases(tmp.path(), VALID_FIXTURES));
        let rep_rust = run_harness(
            &cfg_rust,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            |_s, _e| Ok(DomainState { count: 3 }),
        );
        assert_eq!(rep_rust.exit_code, ExitCode::ConformanceFailure);
        let rec_rust = rep_rust.counterexample.as_ref().unwrap();
        assert_eq!(
            rec_rust.failure_code,
            HarnessFailureCode::ResultValueMismatch
        );
        assert!(rec_rust.invariant_passed);
        assert!(!rec_rust.postcondition_passed);

        // 4. Unsafe run_id fails Exit 4 before touching disk
        let bad_id_cfg = base_config(&tmp, "../bad", cfg_rust.cases_path);
        let rep_bad_id = run_harness(
            &bad_id_cfg,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_bad_id.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(rep_bad_id.completion_path.is_none());
    }

    #[test]
    fn rejection_excess_and_zero_cases_map_to_exit_7_with_completion_record() {
        let tmp = TestTempDir::new("p1-5a-exit7");
        let cases_path = write_cases(tmp.path(), VALID_FIXTURES);

        // Excess rejects -> Exit 7
        let mut cfg_rej = base_config(&tmp, "run-rej", cases_path.clone());
        cfg_rej.max_rejects = 2;
        let mut oracle = MockOracle::healthy(3);
        let rep_rej = run_harness(
            &cfg_rej,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 9 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_rej.exit_code, ExitCode::InsufficientCases);
        assert!(rep_rej.case_path.is_none());
        let comp_rej = verify_completion_record(
            rep_rej.completion_path.as_ref().unwrap(),
            "Counter",
            "run-rej",
            "digest-v1",
        )
        .unwrap();
        assert_eq!(comp_rej.exit_code, 7);
        assert_eq!(comp_rej.random_valid_cases_executed, 0);

        // Explicit 0 cases -> Exit 7
        let mut cfg_zero = base_config(&tmp, "run-zero", cases_path);
        cfg_zero.proptest_cases = 0;
        let rep_zero = run_harness(
            &cfg_zero,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_zero.exit_code, ExitCode::InsufficientCases);
        assert_eq!(rep_zero.completion.as_ref().unwrap().exit_code, 7);
    }

    #[test]
    fn catches_rust_panic_via_catch_unwind_recording_null_expected_and_strict_case_json() {
        let tmp = TestTempDir::new("p1-5a-panic");
        let cases_path = write_cases(tmp.path(), VALID_FIXTURES);
        let mut cfg = base_config(&tmp, "run-panic", cases_path);
        cfg.proptest_cases = 40;
        let mut oracle = MockOracle::healthy(3);

        let report = run_harness(
            &cfg,
            &CounterCodec,
            &mut oracle,
            (2u8..=3u8, Just(DomainEvent::Inc)).prop_map(|(c, e)| (DomainState { count: c }, e)),
            |s, e| {
                if matches!(e, DomainEvent::Inc) && s.count >= 2 {
                    panic!("overflow panic at {}", s.count);
                }
                healthy_step(s, e)
            },
        );

        assert_eq!(report.exit_code, ExitCode::ConformanceFailure);
        let case_path = report.case_path.as_ref().unwrap();
        let case_raw = fs::read_to_string(case_path).unwrap();
        let parsed: CounterexampleRecord = parse_strict(&case_raw).unwrap();
        assert_eq!(parsed.failure_code, HarnessFailureCode::RustPanic);
        assert_eq!(parsed.stage, CaseStage::Proptest);
        assert_eq!(parsed.expected, None);
        assert!(!parsed.invariant_passed);
        assert!(!parsed.postcondition_passed);
        assert_eq!(parsed.shrunk_input.state, serde_json::json!({"count":"2"}));
        assert_eq!(parsed.actual, RecordedActual::panic("overflow panic at 2"));
        assert_eq!(
            parsed.dependency_versions["lean-bridge-runtime"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(parsed.dependency_versions["proptest"], "1.12.0");

        let comp = verify_completion_record(
            report.completion_path.as_ref().unwrap(),
            "Counter",
            "run-panic",
            "digest-v1",
        )
        .unwrap();
        assert_eq!(comp.exit_code, 3);
        assert_eq!(comp.result_counts.panic, 1);
    }

    #[test]
    fn shrink_preserves_validity_and_failure_classification_and_updates_expected_actual() {
        let tmp = TestTempDir::new("p1-5a-shrink");
        let cases_path = write_cases(tmp.path(), VALID_FIXTURES);

        // Exercise all 3 shrink-discard rules independently:
        // (1) invalid pre-state (`inv=false`), (2) classification switch to `RUST_PANIC`,
        // (3) classification switch to `RESULT_TAG_MISMATCH`.
        for (run_id, inv_bad_at, tag_switch_at, panic_at) in [
            ("run-shrink-inv", Some(4u8), None, None),
            ("run-shrink-panic", None, None, Some(4u8)),
            ("run-shrink-tag", None, Some(4u8), None),
        ] {
            let mut cfg = base_config(&tmp, run_id, cases_path.clone());
            cfg.proptest_cases = 40;
            cfg.seed = 42;

            let mut oracle = MockOracle::healthy(20);
            oracle.invalid_specific = inv_bad_at;

            let report = run_harness(
                &cfg,
                &CounterCodec,
                &mut oracle,
                (1u8..=10u8, Just(DomainEvent::Inc))
                    .prop_map(|(c, e)| (DomainState { count: c }, e)),
                move |s, e| match e {
                    DomainEvent::Inc if s.count == 0 => Ok(DomainState { count: 1 }),
                    DomainEvent::Inc if panic_at == Some(s.count) => {
                        panic!("class switch panic on {}", s.count)
                    }
                    DomainEvent::Inc if tag_switch_at == Some(s.count) => Err(DomainError::Empty),
                    DomainEvent::Inc => Ok(DomainState { count: s.count + 2 }),
                    DomainEvent::Dec => Err(DomainError::Empty),
                },
            );

            assert_eq!(report.exit_code, ExitCode::ConformanceFailure);
            let rec = report.counterexample.as_ref().unwrap();
            assert_eq!(rec.failure_code, HarnessFailureCode::ResultValueMismatch);
            let orig_count: u8 = rec.original_input.state["count"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let shrunk_count: u8 = rec.shrunk_input.state["count"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                orig_count > shrunk_count,
                "{run_id}: expected orig_count ({orig_count}) > shrunk_count ({shrunk_count})"
            );
            assert_eq!(
                shrunk_count, 5,
                "{run_id}: expected shrink boundary at 5 skipping 4"
            );
            // `expected` and `actual` MUST correspond to `shrunk_input` (`count=5 -> expected 6, actual 7`)
            assert_eq!(rec.expected, Some(serde_json::json!({"ok":{"count":"6"}})));
            assert_eq!(
                rec.actual,
                RecordedActual::Ok(serde_json::json!({"count":"7"}))
            );
            assert!(rec.shrink_steps >= 1);

            // Shrink trials MUST NOT inflate random_valid_cases_executed
            let comp = report.completion.as_ref().unwrap();
            assert_eq!(comp.random_valid_cases_executed, 1);
            assert_eq!(comp.random_rejected_cases, 0);
            assert_eq!(rec.seed, 42);
            assert_eq!(rec.rng_algorithm, "ChaCha");
        }
    }

    #[test]
    fn fatal_ipc_error_during_search_or_shrink_maps_to_exit_6_without_case_json() {
        let tmp = TestTempDir::new("p1-5a-ipc");
        let cases_path = write_cases(tmp.path(), VALID_FIXTURES);

        // 1. Fatal error during search (check fails right after fixtures: 2 fixtures -> fail on call 3)
        let cfg_search = base_config(&tmp, "run-ipc-search", cases_path.clone());
        let mut oracle_search = MockOracle::healthy(10);
        oracle_search.fail_check_at = Some(3);
        let rep_search = run_harness(
            &cfg_search,
            &CounterCodec,
            &mut oracle_search,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            |s, e| match e {
                DomainEvent::Inc => Ok(DomainState { count: s.count + 1 }),
                DomainEvent::Dec => Err(DomainError::Empty),
            },
        );
        assert_eq!(rep_search.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(rep_search.case_path.is_none());
        let comp_search = verify_completion_record(
            rep_search.completion_path.as_ref().unwrap(),
            "Counter",
            "run-ipc-search",
            "digest-v1",
        )
        .unwrap();
        assert_eq!(comp_search.exit_code, 6);

        // 2. Fatal error during shrink: 2 fixtures (2 validate calls) + 1 search fail (1 validate call = call 3),
        // then fail on call 4 (first shrink candidate)! Must return Exit 6 and NOT write case.json!
        let cfg_shrink = base_config(&tmp, "run-ipc-shrink", cases_path);
        let mut oracle_shrink = MockOracle::healthy(10);
        oracle_shrink.fail_validate_at = Some(4);
        let rep_shrink = run_harness(
            &cfg_shrink,
            &CounterCodec,
            &mut oracle_shrink,
            (5u8..=8u8, Just(DomainEvent::Inc)).prop_map(|(c, e)| (DomainState { count: c }, e)),
            |s, e| match e {
                DomainEvent::Inc if s.count == 0 => Ok(DomainState { count: 1 }),
                DomainEvent::Inc => Ok(DomainState { count: s.count + 2 }),
                DomainEvent::Dec => Err(DomainError::Empty),
            },
        );
        assert_eq!(rep_shrink.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(rep_shrink.case_path.is_none());
        let comp_shrink = verify_completion_record(
            rep_shrink.completion_path.as_ref().unwrap(),
            "Counter",
            "run-ipc-shrink",
            "digest-v1",
        )
        .unwrap();
        assert_eq!(comp_shrink.exit_code, 6);
    }

    #[test]
    fn covers_fixture_panic_decode_errors_and_phase_ipc_failures() {
        let tmp = TestTempDir::new("p1-5a-edges");
        let missing_cases = tmp.path().join("missing.jsonl");

        // 1. Missing cases.jsonl in Phase 1 -> Exit 4 + completion.json
        let cfg_missing = base_config(&tmp, "run-missing-cases", missing_cases);
        let mut oracle = MockOracle::healthy(3);
        let rep_missing = run_harness(
            &cfg_missing,
            &CounterCodec,
            &mut &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_missing.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(
            verify_completion_record(
                rep_missing.completion_path.as_ref().unwrap(),
                "Counter",
                "run-missing-cases",
                "digest-v1",
            )
            .unwrap()
            .exit_code,
            4
        );

        // 2. Unknown event tag during domain decode (when required_event_tags is empty) -> Exit 4
        let bad_ev_cases = write_cases(
            tmp.path(),
            r#"{"state":{"count":"0"},"event":{"tag":"Nope"},"expected":{"ok":{"count":"1"}}}"#,
        );
        let mut cfg_decode = base_config(&tmp, "run-bad-decode", bad_ev_cases);
        cfg_decode.required_event_tags.clear();
        let rep_decode = run_harness(
            &cfg_decode,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_decode.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(rep_decode.diagnostic.contains("event decode error"));

        // 3. Fixture panic (non-string panic payload) -> Exit 3, expected=null, fixture_expected=Some
        let valid_cases = write_cases(tmp.path(), VALID_FIXTURES);
        let cfg_fix_panic = base_config(&tmp, "run-fix-panic", valid_cases.clone());
        let rep_fix_panic = run_harness(
            &cfg_fix_panic,
            &CounterCodec,
            &mut oracle,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            |_s, _e| std::panic::panic_any(99u32),
        );
        assert_eq!(rep_fix_panic.exit_code, ExitCode::ConformanceFailure);
        let rec = rep_fix_panic.counterexample.as_ref().unwrap();
        assert_eq!(rec.stage, CaseStage::Fixtures);
        assert_eq!(rec.failure_code, HarnessFailureCode::RustPanic);
        assert_eq!(rec.expected, None);
        assert!(rec.fixture_expected.is_some());
        assert_eq!(
            rec.actual,
            RecordedActual::panic("<non-string panic payload>")
        );

        // 4. Fixture Phase 2 validate IPC error & Phase 3 check IPC error -> Exit 6 + completion.json
        let mut oracle_p2 = MockOracle::healthy(3);
        oracle_p2.fail_validate_at = Some(1);
        let rep_p2 = run_harness(
            &base_config(&tmp, "run-fix-val-ipc", valid_cases.clone()),
            &CounterCodec,
            &mut oracle_p2,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_p2.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(rep_p2.completion_path.is_some());

        let mut oracle_p3 = MockOracle::healthy(3);
        oracle_p3.fail_check_at = Some(1);
        let rep_p3 = run_harness(
            &base_config(&tmp, "run-fix-chk-ipc", valid_cases),
            &CounterCodec,
            &mut oracle_p3,
            Just((DomainState { count: 0 }, DomainEvent::Inc)),
            healthy_step,
        );
        assert_eq!(rep_p3.exit_code, ExitCode::RuntimeOrIpcError);
        assert!(rep_p3.completion_path.is_some());
    }

    #[test]
    fn run_replay_covers_reproduction_resolution_exit4_validation_and_ipc_errors() {
        let tmp = TestTempDir::new("p1-6b-run-replay");
        let base_case = CounterexampleRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            run_id: "orig-1".to_owned(),
            ir_digest: "digest-v1".to_owned(),
            stage: CaseStage::Proptest,
            failure_code: HarnessFailureCode::ResultTagMismatch,
            original_input: CaseInput {
                state: serde_json::json!({"count":"3"}),
                event: serde_json::json!({"tag":"Inc"}),
            },
            shrunk_input: CaseInput {
                state: serde_json::json!({"count":"3"}),
                event: serde_json::json!({"tag":"Inc"}),
            },
            shrink_steps: 2,
            expected: Some(serde_json::json!({"err":{"tag":"Full"}})),
            fixture_expected: None,
            actual: RecordedActual::Ok(serde_json::json!({"count":"0"})),
            invariant_passed: true,
            postcondition_passed: false,
            seed: 777,
            rng_algorithm: "ChaCha".to_owned(),
            dependency_versions: build_dependency_versions(&BTreeMap::new()),
        };

        let case_path = tmp.path().join("saved_case.json");
        write_json_atomic(&case_path, &base_case).unwrap();

        let make_cfg = |run_id: &str, ir: &str, path: &PathBuf| {
            let mut c = ReplayConfig::new("Counter", run_id, ir, path);
            c.fallback_seed = 99;
            c.artifact_dir = tmp.path().join("artifacts");
            c
        };

        // 1. Same failure classification reproduced (Exit 3, preserves seed/stage/shrink_steps)
        let mut oracle = MockOracle::healthy(3);
        let rep_tag = run_replay(
            &make_cfg("replay-tag", "digest-v1", &case_path),
            &CounterCodec,
            &mut oracle,
            |s, e| match e {
                DomainEvent::Inc if s.count < 3 => Ok(DomainState { count: s.count + 1 }),
                DomainEvent::Inc => Ok(DomainState { count: 0 }),
                DomainEvent::Dec if s.count > 0 => Ok(DomainState { count: s.count - 1 }),
                DomainEvent::Dec => Err(DomainError::Empty),
            },
        );
        assert_eq!(rep_tag.exit_code, ExitCode::ConformanceFailure);
        let rec_tag = rep_tag.counterexample.as_ref().unwrap();
        assert_eq!(rec_tag.failure_code, HarnessFailureCode::ResultTagMismatch);
        assert_eq!(rec_tag.seed, 777);
        assert_eq!(rec_tag.stage, CaseStage::Proptest);
        assert_eq!(rec_tag.shrink_steps, 2);

        // 2. Resolved -> Exit 0, no case.json, completion preserves seed=777 & random_valid=1
        let rep_ok = run_replay(
            &make_cfg("replay-ok", "digest-v1", &case_path),
            &CounterCodec,
            &mut oracle,
            healthy_step,
        );
        assert_eq!(rep_ok.exit_code, ExitCode::Success);
        assert!(rep_ok.case_path.is_none());
        let comp_ok = verify_completion_record(
            rep_ok.completion_path.as_ref().unwrap(),
            "Counter",
            "replay-ok",
            "digest-v1",
        )
        .unwrap();
        assert_eq!(comp_ok.seed, 777);
        assert_eq!(comp_ok.random_valid_cases_executed, 1);
        assert_eq!(comp_ok.fixture_cases_executed, 0);

        // 3. Panic reproduction -> Exit 3 with expected=None
        let rep_panic = run_replay(
            &make_cfg("replay-panic", "digest-v1", &case_path),
            &CounterCodec,
            &mut oracle,
            |_s, _e| panic!("boom"),
        );
        assert_eq!(rep_panic.exit_code, ExitCode::ConformanceFailure);
        let rec_panic = rep_panic.counterexample.as_ref().unwrap();
        assert_eq!(rec_panic.failure_code, HarnessFailureCode::RustPanic);
        assert_eq!(rec_panic.expected, None);
        assert!(!rec_panic.invariant_passed);

        // 4. FixtureModelMismatch reproduced & tampered missing fixture_expected -> Exit 4
        let mut fix_case = base_case.clone();
        fix_case.stage = CaseStage::Fixtures;
        fix_case.failure_code = HarnessFailureCode::FixtureModelMismatch;
        fix_case.shrunk_input.state = serde_json::json!({"count":"0"});
        fix_case.fixture_expected = Some(serde_json::json!({"ok":{"count":"2"}}));
        let fix_path = tmp.path().join("fix_case.json");
        write_json_atomic(&fix_path, &fix_case).unwrap();
        let rep_fix = run_replay(
            &make_cfg("replay-fix", "digest-v1", &fix_path),
            &CounterCodec,
            &mut oracle,
            healthy_step,
        );
        assert_eq!(rep_fix.exit_code, ExitCode::ConformanceFailure);
        assert_eq!(
            rep_fix.counterexample.as_ref().unwrap().failure_code,
            HarnessFailureCode::FixtureModelMismatch
        );
        assert_eq!(
            rep_fix.completion.as_ref().unwrap().fixture_cases_executed,
            1
        );

        fix_case.fixture_expected = None;
        write_json_atomic(&fix_path, &fix_case).unwrap();
        assert_eq!(
            run_replay(
                &make_cfg("replay-tampered", "digest-v1", &fix_path),
                &CounterCodec,
                &mut oracle,
                healthy_step,
            )
            .exit_code,
            ExitCode::ConfigOrSyntaxError
        );

        // 5. IR digest mismatch, target mismatch, missing file, inv=false -> Exit 4; unsafe run_id -> Exit 4 no disk
        assert_eq!(
            run_replay(
                &make_cfg("replay-ir", "digest-v2", &case_path),
                &CounterCodec,
                &mut oracle,
                healthy_step,
            )
            .exit_code,
            ExitCode::ConfigOrSyntaxError
        );
        let mut bad_target_cfg = make_cfg("replay-tgt", "digest-v1", &case_path);
        bad_target_cfg.target_id = "Other".to_owned();
        assert_eq!(
            run_replay(&bad_target_cfg, &CounterCodec, &mut oracle, healthy_step).exit_code,
            ExitCode::ConfigOrSyntaxError
        );
        let rep_missing = run_replay(
            &make_cfg("replay-missing", "digest-v1", &tmp.path().join("nope.json")),
            &CounterCodec,
            &mut oracle,
            healthy_step,
        );
        assert_eq!(rep_missing.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(rep_missing.completion.as_ref().unwrap().seed, 99);

        let mut inv_bad_case = base_case;
        inv_bad_case.shrunk_input.state = serde_json::json!({"count":"9"});
        let inv_bad_path = tmp.path().join("inv_bad.json");
        write_json_atomic(&inv_bad_path, &inv_bad_case).unwrap();
        assert_eq!(
            run_replay(
                &make_cfg("replay-inv", "digest-v1", &inv_bad_path),
                &CounterCodec,
                &mut oracle,
                healthy_step,
            )
            .exit_code,
            ExitCode::ConfigOrSyntaxError
        );

        let unsafe_rep = run_replay(
            &make_cfg("../bad", "digest-v1", &case_path),
            &CounterCodec,
            &mut oracle,
            healthy_step,
        );
        assert_eq!(unsafe_rep.exit_code, ExitCode::ConfigOrSyntaxError);
        assert!(unsafe_rep.completion_path.is_none());

        // 6. Oracle IPC failure -> Exit 6
        let mut fail_oracle = MockOracle::healthy(3);
        fail_oracle.fail_check_at = Some(1);
        assert_eq!(
            run_replay(
                &make_cfg("replay-ipc", "digest-v1", &case_path),
                &CounterCodec,
                &mut fail_oracle,
                healthy_step,
            )
            .exit_code,
            ExitCode::RuntimeOrIpcError
        );
    }

    fn counter_coverage_spec(
        mode: VerificationMode,
        threshold: u64,
        min: u64,
        max: u64,
    ) -> CoverageSpec {
        use crate::coverage::DomainSchema;
        let state_space = u128::from(max - min) + 1;
        let mut boundaries = BTreeSet::new();
        for v in [min, min.saturating_add(1), max.saturating_sub(1), max] {
            if (min..=max).contains(&v) {
                boundaries.insert(v);
            }
        }
        CoverageSpec {
            requested_mode: mode,
            exhaustive_threshold: threshold,
            event_tags: vec!["Inc".to_owned(), "Dec".to_owned()],
            error_tags: vec!["Full".to_owned(), "Empty".to_owned()],
            error_struct_name: None,
            state_type_name: "State".to_owned(),
            state_schema: Some(DomainSchema::Struct {
                fields: vec![(
                    "count".to_owned(),
                    DomainSchema::Uint {
                        min,
                        max,
                        boundaries: boundaries.into_iter().collect(),
                    },
                )],
            }),
            event_schema: Some(DomainSchema::Enum {
                variants: vec![("Inc".to_owned(), None), ("Dec".to_owned(), None)],
            }),
            configured_state_space: Some(state_space),
            configured_event_space: Some(2),
            configured_input_space: Some(state_space * 2),
            configured_ranges: BTreeMap::from([("State.count".to_owned(), (min, max))]),
            unbounded_fields: Vec::new(),
        }
    }

    #[test]
    fn transition_coverage_excludes_fixed_events_outside_the_configured_domain() {
        let mut spec = counter_coverage_spec(VerificationMode::Random, 100, 0, 0);
        spec.event_tags = vec!["Set".to_owned()];
        spec.event_schema = Some(crate::coverage::DomainSchema::Enum {
            variants: vec![(
                "Set".to_owned(),
                Some(crate::coverage::DomainSchema::Struct {
                    fields: vec![(
                        "n".to_owned(),
                        crate::coverage::DomainSchema::Uint {
                            min: 0,
                            max: 1,
                            boundaries: Vec::new(),
                        },
                    )],
                }),
            )],
        });
        spec.configured_ranges.insert("Amount.n".to_owned(), (0, 1));
        let state = CanonicalValue::Struct(BTreeMap::from([(
            "count".to_owned(),
            CanonicalValue::U8(0),
        )]));
        let event = |n| CanonicalValue::Enum {
            tag: "Set".to_owned(),
            value: Some(Box::new(CanonicalValue::Struct(BTreeMap::from([(
                "n".to_owned(),
                CanonicalValue::U8(n),
            )])))),
        };
        let mut counters = RunCounters::from_spec(Some(&spec));
        counters.record_valid_case_random_or_fixture(Some(&spec), state.clone(), event(2), true);
        for _ in 0..2 {
            counters.record_valid_case_random_or_fixture(
                Some(&spec),
                state.clone(),
                event(0),
                false,
            );
        }
        counters.fixture_cases_executed = 1;
        counters.random_valid_cases_executed = 2;
        let report =
            counters.build_coverage_report(&spec, ExecutionMode::Random, None, ExitCode::Success);
        assert_eq!(report.total_valid_cases_executed, 3);
        assert_eq!(report.unique_inputs, 2);
        assert_eq!(report.states.covered, 1);
        assert_eq!(report.transitions.total.as_deref(), Some("2"));
        assert_eq!(report.transitions.covered, 1);
        assert_eq!(report.transitions.pct_bps, Some(5_000));

        counters.record_valid_case_random_or_fixture(Some(&spec), state.clone(), event(1), false);
        let report =
            counters.build_coverage_report(&spec, ExecutionMode::Random, None, ExitCode::Success);
        assert_eq!(report.transitions.covered, 2);
        assert_eq!(report.transitions.pct_bps, Some(10_000));

        let mut exhaustive = RunCounters::from_spec(Some(&spec));
        for n in [0, 2] {
            exhaustive.record_valid_case_random_or_fixture(
                Some(&spec),
                state.clone(),
                event(n),
                true,
            );
        }
        exhaustive.fixture_cases_executed = 2;
        let state_in_domain = exhaustive.record_exhaustive_valid_state(Some(&spec), &state);
        for n in [0, 1] {
            exhaustive.record_exhaustive_valid_input(state_in_domain, true, &state, &event(n));
        }
        exhaustive.exhaustive_valid_cases_executed = 2;
        exhaustive.exhaustive_scan_completed = true;
        let report = exhaustive.build_coverage_report(
            &spec,
            ExecutionMode::Exhaustive,
            None,
            ExitCode::Success,
        );
        assert_eq!(report.total_valid_cases_executed, 4);
        assert_eq!(report.unique_inputs, 3);
        assert_eq!(report.transitions.total.as_deref(), Some("2"));
        assert_eq!(report.transitions.covered, 2);
    }

    #[test]
    fn coverage_telemetry_and_exhaustive_auto_modes_work_end_to_end() {
        let tmp = TestTempDir::new("p2-7-harness-cov");
        let valid_cases = tmp.path().join("cases.jsonl");
        fs::write(
            &valid_cases,
            r#"{"state":{"count":"0"},"event":{"tag":"Inc"},"expected":{"ok":{"count":"1"}}}
{"state":{"count":"3"},"event":{"tag":"Inc"},"expected":{"err":{"tag":"Full"}}}
{"state":{"count":"1"},"event":{"tag":"Dec"},"expected":{"ok":{"count":"0"}}}
"#,
        )
        .unwrap();

        let state_enum_0_5 = || -> Box<dyn Iterator<Item = DomainState>> {
            Box::new((0u8..=5).map(|c| DomainState { count: c }))
        };
        let state_enum_4_5 = || -> Box<dyn Iterator<Item = DomainState>> {
            Box::new((4u8..=5).map(|c| DomainState { count: c }))
        };
        let event_enum = || -> Box<dyn Iterator<Item = DomainEvent>> {
            Box::new([DomainEvent::Inc, DomainEvent::Dec].into_iter())
        };
        let empty_strat = Just((DomainState { count: 0 }, DomainEvent::Inc));

        // 1. Random mode on [0, 3] with 60 proptest cases -> unique_inputs capped <= 8
        let mut cfg_rand = base_config(&tmp, "cov-random", valid_cases.clone());
        cfg_rand.proptest_cases = 60;
        cfg_rand.coverage_spec = Some(counter_coverage_spec(VerificationMode::Random, 100, 0, 3));
        let strat = (
            (0u8..=3).prop_map(|count| DomainState { count }),
            prop_oneof![Just(DomainEvent::Inc), Just(DomainEvent::Dec)],
        );
        let mut oracle = MockOracle::healthy(3);
        let rep_rand = run_harness(
            &cfg_rand,
            &CounterCodec,
            &mut oracle,
            strat.clone(),
            healthy_step,
        );
        assert_eq!(rep_rand.exit_code, ExitCode::Success);
        let cov_rand = rep_rand.completion.unwrap().coverage.unwrap();
        assert_eq!(cov_rand.total_valid_cases_executed, 63);
        assert!(cov_rand.unique_inputs <= 8);
        assert_eq!(cov_rand.domain_scope.effective_mode, ExecutionMode::Random);
        assert!(!cov_rand.domain_scope.exhaustive_within_configured_domain);

        // 2. Auto mode on [0, 5] (12 inputs <= 20, max_count=3 so states 4..=5 fail inv)
        let mut cfg_auto = base_config(&tmp, "cov-auto-ok", valid_cases.clone());
        cfg_auto.max_rejects = 0; // Ignored in exhaustive mode!
        cfg_auto.coverage_spec = Some(counter_coverage_spec(VerificationMode::Auto, 20, 0, 5));
        let rep_auto = run_harness_with_enumerator(
            &cfg_auto,
            &CounterCodec,
            &mut oracle,
            empty_strat.clone(),
            state_enum_0_5,
            event_enum,
            healthy_step,
        );
        assert_eq!(rep_auto.exit_code, ExitCode::Success);
        let comp_auto = rep_auto.completion.unwrap();
        assert_eq!(comp_auto.exhaustive_valid_cases_executed, 8);
        assert_eq!(comp_auto.exhaustive_rejected_cases, 4);
        assert_eq!(comp_auto.random_valid_cases_executed, 0);
        let cov_auto = comp_auto.coverage.unwrap();
        assert_eq!(cov_auto.unique_states, 4);
        assert_eq!(cov_auto.unique_inputs, 8);
        assert_eq!(cov_auto.states.pct_display.as_deref(), Some("100.00%"));
        assert_eq!(cov_auto.transitions.pct_display.as_deref(), Some("100.00%"));
        assert_eq!(cov_auto.events.pct_display.as_deref(), Some("100.00%"));
        assert_eq!(cov_auto.errors.pct_display.as_deref(), Some("100.00%"));
        assert_eq!(cov_auto.error_counts.get("Full"), Some(&2));
        assert_eq!(cov_auto.error_counts.get("Empty"), Some(&1));
        assert!(cov_auto.domain_scope.exhaustive_within_configured_domain);
        assert_eq!(
            cov_auto.domain_scope.valid_state_space_in_domain.as_deref(),
            Some("4")
        );
        assert_eq!(
            cov_auto.domain_scope.valid_input_space_in_domain.as_deref(),
            Some("8")
        );

        // 3. Auto fallback when space (12) > threshold (10)
        let mut cfg_fb = base_config(&tmp, "cov-auto-fb", valid_cases.clone());
        cfg_fb.proptest_cases = 16;
        cfg_fb.coverage_spec = Some(counter_coverage_spec(VerificationMode::Auto, 10, 0, 5));
        let rep_fb = run_harness_with_enumerator(
            &cfg_fb,
            &CounterCodec,
            &mut oracle,
            strat,
            state_enum_0_5,
            event_enum,
            healthy_step,
        );
        assert_eq!(rep_fb.exit_code, ExitCode::Success);
        let cov_fb = rep_fb.completion.unwrap().coverage.unwrap();
        assert_eq!(cov_fb.domain_scope.effective_mode, ExecutionMode::Random);
        assert!(cov_fb.domain_scope.fallback_reason.is_some());

        // 4. Exhaustive threshold exceeded -> Exit 4 with completion written
        let mut cfg_exc = base_config(&tmp, "cov-exh-exit4", valid_cases.clone());
        cfg_exc.coverage_spec = Some(counter_coverage_spec(
            VerificationMode::Exhaustive,
            10,
            0,
            5,
        ));
        let rep_exc = run_harness_with_enumerator(
            &cfg_exc,
            &CounterCodec,
            &mut oracle,
            empty_strat.clone(),
            state_enum_0_5,
            event_enum,
            healthy_step,
        );
        assert_eq!(rep_exc.exit_code, ExitCode::ConfigOrSyntaxError);
        assert_eq!(rep_exc.completion.unwrap().exit_code, 4);

        // 5. Exhaustive all-invalid states -> Exit 7 (InsufficientCases), pct_bps = None
        let mut cfg_zero = base_config(&tmp, "cov-exh-exit7", valid_cases.clone());
        cfg_zero.coverage_spec = Some(counter_coverage_spec(
            VerificationMode::Exhaustive,
            20,
            4,
            5,
        ));
        let rep_zero = run_harness_with_enumerator(
            &cfg_zero,
            &CounterCodec,
            &mut oracle,
            empty_strat.clone(),
            state_enum_4_5,
            event_enum,
            healthy_step,
        );
        assert_eq!(rep_zero.exit_code, ExitCode::InsufficientCases);
        let cov_zero = rep_zero.completion.unwrap().coverage.unwrap();
        assert!(!cov_zero.domain_scope.exhaustive_within_configured_domain);
        assert_eq!(cov_zero.states.pct_bps, None);

        // 6. Exhaustive bug detection -> Exit 3, CaseStage::Exhaustive, and clean replay
        let mut cfg_bug = base_config(&tmp, "cov-exh-bug", valid_cases.clone());
        cfg_bug.coverage_spec = Some(counter_coverage_spec(
            VerificationMode::Exhaustive,
            20,
            0,
            3,
        ));
        let rep_bug = run_harness_with_enumerator(
            &cfg_bug,
            &CounterCodec,
            &mut oracle,
            empty_strat.clone(),
            || Box::new((0u8..=3).map(|count| DomainState { count })),
            event_enum,
            |s, e| match e {
                DomainEvent::Inc if s.count < 3 => Ok(DomainState { count: s.count + 1 }),
                DomainEvent::Inc => Err(DomainError::Full),
                // Subtle bug at state=2, Dec (not in fixtures) -> caught by Exhaustive!
                DomainEvent::Dec if s.count == 2 => Ok(DomainState { count: 2 }),
                DomainEvent::Dec if s.count > 0 => Ok(DomainState { count: s.count - 1 }),
                DomainEvent::Dec => Err(DomainError::Empty),
            },
        );
        assert_eq!(rep_bug.exit_code, ExitCode::ConformanceFailure);
        let case_rec = rep_bug.counterexample.unwrap();
        assert_eq!(case_rec.stage, CaseStage::Exhaustive);
        assert_eq!(case_rec.shrink_steps, 0);
        let cov_bug = rep_bug.completion.unwrap().coverage.unwrap();
        assert!(!cov_bug.domain_scope.exhaustive_within_configured_domain);
        assert_eq!(cov_bug.domain_scope.valid_input_space_in_domain, None);

        let mut replay_cfg = ReplayConfig::new(
            "Counter",
            "cov-exh-replay",
            "digest-v1",
            rep_bug.case_path.unwrap(),
        );
        replay_cfg.artifact_dir = tmp.path().join("artifacts");
        let rep_replay = run_replay(&replay_cfg, &CounterCodec, &mut oracle, healthy_step);
        assert_eq!(rep_replay.exit_code, ExitCode::Success);
        assert_eq!(
            rep_replay
                .completion
                .unwrap()
                .exhaustive_valid_cases_executed,
            1
        );

        // 7. Exhaustive mode with `state_schema: None` still tracks `unique_states`/`unique_inputs`
        //    while keeping in-domain `states.covered` / `transitions.covered` symmetric (0).
        let mut cfg_unbounded_exh = base_config(&tmp, "cov-exh-noschema", valid_cases);
        let mut spec_noschema = counter_coverage_spec(VerificationMode::Exhaustive, 20, 0, 3);
        spec_noschema.state_schema = None;
        cfg_unbounded_exh.coverage_spec = Some(spec_noschema);
        let rep_noschema = run_harness_with_enumerator(
            &cfg_unbounded_exh,
            &CounterCodec,
            &mut oracle,
            empty_strat,
            || Box::new((0u8..=3).map(|count| DomainState { count })),
            event_enum,
            healthy_step,
        );
        assert_eq!(rep_noschema.exit_code, ExitCode::Success);
        let cov_ns = rep_noschema.completion.unwrap().coverage.unwrap();
        assert_eq!(cov_ns.unique_states, 4);
        assert_eq!(cov_ns.unique_inputs, 8);
        assert_eq!(cov_ns.states.covered, 0);
        assert_eq!(cov_ns.transitions.covered, 0);
        assert_eq!(cov_ns.transitions.pct_bps, None);
        assert!(!cov_ns.domain_scope.exhaustive_within_configured_domain);
    }
    #[test]
    fn trace_error_policy_controls_which_steps_are_counted() {
        use crate::record::TraceErrorPolicy::{KeepState, Stop};

        let tmp = TestTempDir::new("trace-policy");
        let cases = write_cases(tmp.path(), VALID_FIXTURES);
        for (id, policy, expected_ok) in [("keep", KeepState, 3), ("stop", Stop, 1)] {
            let mut cfg = base_config(&tmp, id, cases.clone());
            cfg.proptest_cases = 1;
            let report = run_harness_with_traces(
                &cfg,
                &CounterCodec,
                &mut MockOracle::healthy(3),
                Just((
                    DomainState { count: 0 },
                    vec![DomainEvent::Dec, DomainEvent::Inc, DomainEvent::Inc],
                )),
                healthy_step,
                policy,
            );

            assert_eq!(report.exit_code, ExitCode::Success);
            let completion = report.completion.unwrap();
            assert_eq!(completion.fixture_cases_executed, 2);
            assert_eq!(completion.random_valid_cases_executed, 1);
            assert_eq!(completion.result_counts.err, 2);
            assert_eq!(completion.result_counts.ok, expected_ok);
            assert!(completion.coverage.is_none());
        }
    }

    #[test]
    fn trace_rejects_invalid_candidates_and_preserves_infrastructure_errors() {
        use crate::record::{TraceErrorPolicy::KeepState, MAX_TRACE_EVENTS};

        let tmp = TestTempDir::new("trace-invalid");
        let cases = write_cases(tmp.path(), VALID_FIXTURES);
        for (id, count, events, fail_validate, fail_check, expected) in [
            ("empty", 0, 0, None, None, ExitCode::ConfigOrSyntaxError),
            (
                "oversize",
                0,
                MAX_TRACE_EVENTS + 1,
                None,
                None,
                ExitCode::ConfigOrSyntaxError,
            ),
            ("invalid", 4, 1, None, None, ExitCode::InsufficientCases),
            ("validate", 0, 1, Some(3), None, ExitCode::RuntimeOrIpcError),
            ("check", 0, 1, None, Some(3), ExitCode::RuntimeOrIpcError),
        ] {
            let mut cfg = base_config(&tmp, id, cases.clone());
            cfg.proptest_cases = 1;
            cfg.max_rejects = 1;
            let mut oracle = MockOracle::healthy(3);
            oracle.fail_validate_at = fail_validate;
            oracle.fail_check_at = fail_check;
            let report = run_harness_with_traces(
                &cfg,
                &CounterCodec,
                &mut oracle,
                Just((DomainState { count }, vec![DomainEvent::Inc; events])),
                healthy_step,
                KeepState,
            );

            assert_eq!(report.exit_code, expected, "{id}: {}", report.diagnostic);
            assert!(report.case_path.is_none());
            let completion = report.completion.unwrap();
            assert_eq!(completion.fixture_cases_executed, 2);
            assert_eq!(
                completion.random_valid_cases_executed,
                usize::from(id == "check")
            );
            if id == "invalid" {
                assert!(completion.random_rejected_cases > 0);
            }
        }
    }

    #[test]
    fn trace_reports_the_failing_step_and_replays_the_fix() {
        use crate::record::TraceErrorPolicy::KeepState;

        let tmp = TestTempDir::new("trace-replay");
        let cases = write_cases(tmp.path(), VALID_FIXTURES);
        for (id, step, code) in [
            (
                "mismatch",
                (|s: DomainState, e| {
                    if s.count == 1 {
                        return Err(DomainError::Full);
                    }
                    healthy_step(s, e)
                })
                    as fn(DomainState, DomainEvent) -> Result<DomainState, DomainError>,
                HarnessFailureCode::ResultTagMismatch,
            ),
            (
                "panic",
                (|s: DomainState, e| {
                    assert_ne!(s.count, 1, "transition panics on the second step");
                    healthy_step(s, e)
                })
                    as fn(DomainState, DomainEvent) -> Result<DomainState, DomainError>,
                HarnessFailureCode::RustPanic,
            ),
        ] {
            let cfg = base_config(&tmp, id, cases.clone());
            let strategy = prop::collection::vec(Just(DomainEvent::Inc), 2..=8)
                .prop_map(|events| (DomainState { count: 0 }, events));
            let failed = run_harness_with_traces(
                &cfg,
                &CounterCodec,
                &mut MockOracle::healthy(3),
                strategy,
                step,
                KeepState,
            );
            assert_eq!(failed.exit_code, ExitCode::ConformanceFailure);
            let case = failed.counterexample.unwrap();
            assert_eq!(case.failure_code, code);
            assert_eq!(case.stage, CaseStage::Trace);
            if code == HarnessFailureCode::RustPanic {
                assert!(case.expected.is_none());
                assert!(matches!(case.actual, RecordedActual::Panic(_)));
            }
            assert_eq!(case.shrunk_input.event["failed_step"], 1);
            assert_eq!(case.shrunk_input.event["step_state"]["count"], "1");
            assert_eq!(
                case.shrunk_input.event["events"].as_array().unwrap().len(),
                2
            );

            let mut replay = ReplayConfig::new(
                "Counter",
                format!("{id}-replay"),
                "digest-v1",
                failed.case_path.unwrap(),
            );
            replay.artifact_dir = cfg.artifact_dir;
            let reproduced =
                run_replay_with_traces(&replay, &CounterCodec, &mut MockOracle::healthy(3), step);
            assert_eq!(reproduced.exit_code, ExitCode::ConformanceFailure);
            assert_eq!(reproduced.counterexample.unwrap().failure_code, code);

            replay.run_id.push_str("-fixed");
            let fixed = run_replay_with_traces(
                &replay,
                &CounterCodec,
                &mut MockOracle::healthy(3),
                healthy_step,
            );
            assert_eq!(fixed.exit_code, ExitCode::Success, "{}", fixed.diagnostic);
            assert_eq!(fixed.completion.unwrap().random_valid_cases_executed, 1);
        }
    }
}
