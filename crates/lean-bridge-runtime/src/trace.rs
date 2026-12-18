use super::*;
use crate::record::{TraceErrorPolicy, TraceInput, MAX_TRACE_EVENTS};

/// Runs the usual regression fixtures, followed by seeded random event traces.
pub fn run_harness_with_traces<C, O, S, F, E>(
    config: &HarnessConfig,
    codec: &C,
    oracle: &mut O,
    strategy: S,
    step: F,
    on_error: TraceErrorPolicy,
) -> HarnessReport
where
    C: BridgeCodec<Output = Result<<C as BridgeCodec>::State, E>>,
    O: OracleSession,
    S: Strategy<Value = (C::State, Vec<C::Event>)>,
    F: Fn(C::State, C::Event) -> C::Output,
{
    let mut config = config.clone();
    config.coverage_spec = None;
    run_harness_inner(
        &config,
        codec,
        oracle,
        None::<(
            &fn() -> Box<dyn Iterator<Item = C::State>>,
            &fn() -> Box<dyn Iterator<Item = C::Event>>,
        )>,
        &step,
        |started_at, counters, _, oracle| {
            random_traces(
                &config, started_at, counters, codec, oracle, strategy, &step, on_error,
            )
        },
    )
}

/// Replays both legacy single-step cases and trace counterexamples.
pub fn run_replay_with_traces<C, O, F, E>(
    config: &ReplayConfig,
    codec: &C,
    oracle: &mut O,
    step: F,
) -> HarnessReport
where
    C: BridgeCodec<Output = Result<<C as BridgeCodec>::State, E>>,
    O: OracleSession,
    F: Fn(C::State, C::Event) -> C::Output,
{
    run_replay_inner(config, codec, oracle, &step, |saved, oracle| {
        replay_trace(saved, codec, oracle, &step)
    })
}

type TraceError = (ExitCode, String);

fn input_error(reason: impl Into<String>) -> TraceError {
    (ExitCode::ConfigOrSyntaxError, reason.into())
}

fn oracle_error(error: OracleError) -> TraceError {
    (error.exit_code(), error.to_string())
}

fn replay_trace<C, O, F, E>(
    saved: &CounterexampleRecord,
    codec: &C,
    oracle: &mut O,
    step: &F,
) -> Result<(RunCounters, Option<FailureSnapshot>), TraceError>
where
    C: BridgeCodec<Output = Result<<C as BridgeCodec>::State, E>>,
    O: OracleSession,
    F: Fn(C::State, C::Event) -> C::Output,
{
    let start: C::WireState =
        decode_strict_json_value(&saved.shrunk_input.state).map_err(input_error)?;
    let trace: TraceInput<C::WireEvent> =
        decode_strict_json_value(&saved.shrunk_input.event).map_err(input_error)?;
    let _: C::WireState = decode_strict_json_value(&trace.step_state).map_err(input_error)?;
    let state = codec.decode_state(&start).map_err(input_error)?;
    let events = trace
        .events
        .iter()
        .map(|e| codec.decode_event(e))
        .collect::<Result<Vec<_>, _>>()
        .map_err(input_error)?;
    if !oracle.validate(&start).map_err(oracle_error)? {
        return Err(input_error("saved trace start fails oracle invariant"));
    }
    let mut counters = RunCounters {
        random_valid_cases_executed: 1,
        ..RunCounters::default()
    };
    let failure = evaluate(
        codec,
        oracle,
        step,
        state,
        &events,
        trace.on_error,
        &mut counters,
    )
    .map_err(oracle_error)?;
    Ok((counters, failure))
}

#[allow(clippy::too_many_arguments)]
fn random_traces<C, O, S, F, E>(
    config: &HarnessConfig,
    started_at: Instant,
    mut counters: RunCounters,
    codec: &C,
    oracle: &mut O,
    strategy: S,
    step: &F,
    on_error: TraceErrorPolicy,
) -> HarnessReport
where
    C: BridgeCodec<Output = Result<<C as BridgeCodec>::State, E>>,
    O: OracleSession,
    S: Strategy<Value = (C::State, Vec<C::Event>)>,
    F: Fn(C::State, C::Event) -> C::Output,
{
    let loop_state = RefCell::new(ProptestLoopState {
        oracle,
        counters: &mut counters,
        first_failure: None,
        best_shrunk: None,
        fatal_error: None,
        shrink_steps: 0,
    });
    let invalid_length = std::cell::Cell::new(false);
    let result = proptest_runner(config).run(&strategy, |(state, events)| {
        let mut run = loop_state.borrow_mut();
        if run.fatal_error.is_some() || invalid_length.get() {
            return Ok(());
        }
        if events.is_empty() || events.len() > MAX_TRACE_EVENTS {
            invalid_length.set(true);
            return Err(TestCaseError::fail("invalid trace length"));
        }
        let is_shrinking = run.first_failure.is_some();
        match run.oracle.validate(&codec.encode_state(&state)) {
            Ok(true) => {}
            Ok(false) if is_shrinking => return Ok(()),
            Ok(false) => {
                run.counters.random_rejected_cases += 1;
                return Err(TestCaseError::reject("trace start fails invariant"));
            }
            Err(err) => {
                run.fatal_error = Some(err);
                return Err(TestCaseError::fail("trace validation failed"));
            }
        }

        let mut shrink_counters = RunCounters::default();
        let ProptestLoopState {
            oracle, counters, ..
        } = &mut *run;
        let tally: &mut RunCounters = if is_shrinking {
            &mut shrink_counters
        } else {
            counters.random_valid_cases_executed += 1;
            counters
        };
        let failure = match evaluate(codec, *oracle, step, state, &events, on_error, tally) {
            Ok(Some(failure)) => failure,
            Ok(None) => return Ok(()),
            Err(err) => {
                run.fatal_error = Some(err);
                return Err(TestCaseError::fail("trace oracle check failed"));
            }
        };
        if let Some(first) = &run.first_failure {
            if first.failure_code != failure.failure_code {
                return Ok(());
            }
            run.shrink_steps += 1;
        } else {
            run.first_failure = Some(failure.clone());
        }
        run.best_shrunk = Some(failure);
        Err(TestCaseError::fail("trace conformance failure"))
    });
    let run = loop_state.into_inner();
    let (code, case, reason) = if invalid_length.get() {
        (
            ExitCode::ConfigOrSyntaxError,
            None,
            "invalid generated trace length".to_owned(),
        )
    } else if let Some(err) = run.fatal_error {
        (err.exit_code(), None, err.to_string())
    } else if let (Some(original), Some(shrunk)) = (run.first_failure, run.best_shrunk) {
        let failure = shrunk.failure_code;
        let case = build_counterexample(
            config,
            CaseStage::Trace,
            shrunk,
            original.input,
            run.shrink_steps,
        );
        (
            ExitCode::ConformanceFailure,
            Some(case),
            format!("trace conformance failure: {failure}"),
        )
    } else if config.proptest_cases == 0
        || result.is_err()
        || counters.random_valid_cases_executed < config.proptest_cases as usize
    {
        (
            ExitCode::InsufficientCases,
            None,
            "insufficient valid traces".to_owned(),
        )
    } else {
        (
            ExitCode::Success,
            None,
            "all regression fixtures and traces passed".to_owned(),
        )
    };
    finalize_run(config, started_at, counters, None, code, case, reason)
}

fn evaluate<C, O, F, E>(
    codec: &C,
    oracle: &mut O,
    step: &F,
    mut state: C::State,
    events: &[C::Event],
    on_error: TraceErrorPolicy,
    counters: &mut RunCounters,
) -> Result<Option<FailureSnapshot>, OracleError>
where
    C: BridgeCodec<Output = Result<<C as BridgeCodec>::State, E>>,
    O: OracleSession,
    F: Fn(C::State, C::Event) -> C::Output,
{
    let start = codec
        .encode_state(&state)
        .to_canonical_value()
        .to_json_value();
    for (index, event) in events.iter().enumerate() {
        let wire_state = codec.encode_state(&state);
        let wire_event = codec.encode_event(event);
        *counters
            .event_counts
            .entry(codec.event_tag(&wire_event).to_owned())
            .or_insert(0) += 1;
        let input = || CaseInput {
            state: start.clone(),
            event: serde_json::to_value(TraceInput {
                events: events
                    .iter()
                    .map(|event| {
                        codec
                            .encode_event(event)
                            .to_canonical_value()
                            .to_json_value()
                    })
                    .collect(),
                on_error,
                failed_step: index,
                step_state: wire_state.to_canonical_value().to_json_value(),
            })
            .expect("trace input contains only JSON values"),
        };
        let output = match catch_unwind(AssertUnwindSafe(|| step(state.clone(), event.clone()))) {
            Ok(output) => output,
            Err(payload) => {
                counters.result_counts.panic += 1;
                return Ok(Some(FailureSnapshot {
                    input: input(),
                    expected: None,
                    fixture_expected: None,
                    actual: RecordedActual::panic(extract_panic_message(payload)),
                    invariant_passed: false,
                    postcondition_passed: false,
                    failure_code: HarnessFailureCode::RustPanic,
                }));
            }
        };
        match output {
            Ok(_) => counters.result_counts.ok += 1,
            Err(_) => counters.result_counts.err += 1,
        }
        let rust = codec.encode_output(&output);
        let checked = oracle.check(&wire_state, &wire_event, &rust)?;
        let rust = rust.to_canonical_result();
        let expected = checked.expected.to_canonical_result();
        if let ConformanceComparison::Mismatch(mismatch) =
            compare_outcome(&expected, &rust, checked.actual_valid, checked.post)
        {
            return Ok(Some(FailureSnapshot {
                input: input(),
                expected: Some(expected.to_json_value()),
                fixture_expected: None,
                actual: RecordedActual::from_canonical_result(&rust),
                invariant_passed: checked.actual_valid,
                postcondition_passed: checked.post,
                failure_code: mismatch.code.into(),
            }));
        }
        match output {
            Ok(next) => state = next,
            Err(_) if on_error == TraceErrorPolicy::Stop => break,
            Err(_) => {}
        }
    }
    Ok(None)
}
