use super::{BridgeCodec, HarnessConfig, OracleSession, RunCounters};
use crate::coverage::DomainSchema;
use crate::record::{run_dir, write_json_atomic, CaseInput, UncoveredReport, UncoveredScanStatus};
use crate::value::{CanonicalValue, ToCanonicalValue};
use std::collections::{BTreeSet, HashSet};

const SCAN_LIMIT: usize = 4096;
const EXAMPLE_LIMIT: usize = 100;
const SAMPLE_BYTES: usize = 128 * 1024;

pub(super) fn record_random<C, O, SE, EE>(
    config: &HarnessConfig,
    counters: &RunCounters,
    codec: &C,
    oracle: &mut O,
    states: &SE,
    events: &EE,
) -> Result<(), String>
where
    C: BridgeCodec,
    O: OracleSession,
    SE: Fn() -> Box<dyn Iterator<Item = C::State>>,
    EE: Fn() -> Box<dyn Iterator<Item = C::Event>>,
{
    let observed = counters
        .in_domain_inputs_random
        .iter()
        .map(|(_, event)| event);
    let Some(mut report) = new_report(config, counters, observed) else {
        return Ok(());
    };
    let spec = config
        .coverage_spec
        .as_ref()
        .expect("report requires coverage spec");
    if let Some((state_count, event_count)) = spec
        .configured_state_space
        .zip(spec.configured_event_space)
        .filter(|(states, events)| *states > 0 && *events > 0)
    {
        let events = events()
            .take(SCAN_LIMIT)
            .map(|event| codec.encode_event(&event).to_canonical_value())
            .collect::<Vec<_>>();
        let mut unique_events = HashSet::new();
        if events.len() as u128 != event_count.min(SCAN_LIMIT as u128)
            || events.iter().any(|event| {
                !unique_events.insert(event)
                    || !spec
                        .event_schema
                        .as_ref()
                        .is_some_and(|schema| schema.is_in_domain(event))
            })
        {
            return Err("coverage event enumerator disagrees with configured domain".to_owned());
        }
        let mut unique_states = HashSet::new();
        let mut missing = 0usize;
        let mut excluded = 0usize;
        let mut sample_bytes = 0usize;
        let states_to_scan = SCAN_LIMIT / events.len();
        for state in states().take(states_to_scan) {
            let wire = codec.encode_state(&state);
            let state = wire.to_canonical_value();
            if !unique_states.insert(state.clone())
                || !spec
                    .state_schema
                    .as_ref()
                    .is_some_and(|schema| schema.is_in_domain(&state))
            {
                return Err("coverage state enumerator disagrees with configured domain".to_owned());
            }
            report.scanned_pairs += events.len();
            if !oracle.validate(&wire).map_err(|err| err.to_string())? {
                excluded += events.len();
                continue;
            }
            for event in &events {
                if !counters
                    .in_domain_inputs_random
                    .contains(&(state.clone(), event.clone()))
                {
                    missing += 1;
                    if report.missing_examples.len() >= EXAMPLE_LIMIT {
                        continue;
                    }
                    let candidate = CaseInput {
                        state: state.to_json_value(),
                        event: event.to_json_value(),
                    };
                    let size = serde_json::to_vec(&candidate)
                        .map_err(|err| err.to_string())?
                        .len();
                    if sample_bytes + size <= SAMPLE_BYTES {
                        sample_bytes += size;
                        report.missing_examples.push(candidate);
                    }
                }
            }
        }
        if unique_states.len() as u128 != state_count.min(states_to_scan as u128) {
            return Err("coverage state enumerator ended before the configured domain".to_owned());
        }
        if unique_states.len() as u128 == state_count && events.len() as u128 == event_count {
            report.scan_status = UncoveredScanStatus::Complete;
            report.missing_pairs = Some(missing);
            report.invariant_excluded_pairs = Some(excluded);
        } else {
            report.scan_status = UncoveredScanStatus::ScanLimit;
        }
        report.examples_truncated = report.missing_examples.len() < missing;
    }
    write(config, &report)
}

pub(super) fn record_exhaustive<'a>(
    config: &HarnessConfig,
    counters: &RunCounters,
    events: impl Iterator<Item = &'a CanonicalValue>,
) -> Result<(), String> {
    if let Some(mut report) = new_report(config, counters, events) {
        report.scan_status = UncoveredScanStatus::Complete;
        report.scanned_pairs =
            counters.exhaustive_valid_cases_executed + counters.exhaustive_rejected_cases;
        report.missing_pairs = Some(0);
        report.invariant_excluded_pairs = Some(counters.exhaustive_rejected_cases);
        write(config, &report)?;
    }
    Ok(())
}

fn new_report<'a>(
    config: &HarnessConfig,
    counters: &RunCounters,
    events: impl Iterator<Item = &'a CanonicalValue>,
) -> Option<UncoveredReport> {
    let spec = config.coverage_spec.as_ref()?;
    if std::env::var_os("LEAN_BRIDGE_RECORD_UNCOVERED").as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return None;
    }
    let mut boundary_targets = BTreeSet::new();
    if let Some(schema) = &spec.state_schema {
        boundary_names(schema, &spec.state_type_name, &mut boundary_targets);
    }
    let boundaries = boundary_targets.difference(&counters.boundary_hits);
    let errors = counters
        .error_counts
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(name, _)| name);
    let (unobserved_state_boundaries, boundaries_truncated) = bounded_names(boundaries);
    let (unobserved_errors, errors_truncated) = bounded_names(errors);
    let mut event_targets = BTreeSet::new();
    let mut event_hits = BTreeSet::new();
    if let Some(schema) = &spec.event_schema {
        boundary_names(schema, "event", &mut event_targets);
        for event in events {
            schema.collect_boundary_hits(event, "event", &mut event_hits);
        }
    }
    let (unobserved_event_boundaries, event_boundaries_truncated) =
        bounded_names(event_targets.difference(&event_hits));

    Some(UncoveredReport {
        schema_version: 1,
        target_id: config.target_id.clone(),
        run_id: config.run_id.clone(),
        ir_digest: config.ir_digest.clone(),
        scan_status: UncoveredScanStatus::EnumerationUnavailable,
        configured_pairs: spec.configured_input_space.map(|count| count.to_string()),
        scanned_pairs: 0,
        missing_pairs: None,
        invariant_excluded_pairs: None,
        missing_examples: Vec::new(),
        examples_truncated: false,
        unobserved_state_boundaries,
        boundaries_truncated,
        unobserved_event_boundaries,
        event_boundaries_truncated,
        unobserved_errors,
        errors_truncated,
    })
}

fn bounded_names<'a>(names: impl Iterator<Item = &'a String>) -> (Vec<String>, bool) {
    let mut bytes = 0;
    let mut kept = Vec::new();
    for name in names {
        if kept.len() == EXAMPLE_LIMIT || bytes + name.len() > SAMPLE_BYTES {
            return (kept, true);
        }
        bytes += name.len();
        kept.push(name.clone());
    }
    (kept, false)
}

fn boundary_names(schema: &DomainSchema, path: &str, out: &mut BTreeSet<String>) {
    match schema {
        DomainSchema::Bool => out.extend([format!("{path}=false"), format!("{path}=true")]),
        DomainSchema::Uint { boundaries, .. } => {
            out.extend(boundaries.iter().map(|n| format!("{path}={n}")));
        }
        DomainSchema::Int { boundaries, .. } => {
            out.extend(boundaries.iter().map(|n| format!("{path}={n}")));
        }
        DomainSchema::BoundedString { max_bytes: max }
        | DomainSchema::BoundedVec { max_len: max, .. } => {
            out.extend([0, 1.min(*max), *max].map(|n| format!("{path}.length={n}")));
        }
        DomainSchema::Struct { fields } => {
            for (name, schema) in fields {
                boundary_names(schema, &format!("{path}.{name}"), out);
            }
        }
        DomainSchema::Enum { variants } => {
            for (name, schema) in variants {
                if let Some(schema) = schema {
                    boundary_names(schema, &format!("{path}::{name}"), out);
                }
            }
        }
    }
}

fn write(config: &HarnessConfig, report: &UncoveredReport) -> Result<(), String> {
    let path = run_dir(&config.artifact_dir, &config.run_id)
        .map_err(|err| err.to_string())?
        .join("uncovered.json");
    write_json_atomic(&path, report).map_err(|err| err.to_string())
}
