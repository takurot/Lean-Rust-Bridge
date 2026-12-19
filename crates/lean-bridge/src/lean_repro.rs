use crate::config::{load_multi_config, LoadedConfig};
use crate::ir::IrTransition;
use crate::verify::{render_diagnostics, stage_target_config, ExecutionHashes, StageConfigOk};
use crate::CliError;
use lean_bridge_runtime::record::{
    load_counterexample_record, CaseStage, CounterexampleRecord, RecordedActual, TraceInput,
};
use serde::Serialize;
use std::path::Path;

pub(crate) fn run(case_file: &Path, config: &Path) -> Result<String, CliError> {
    let (saved, cfg) = load_case_target(case_file, config)?;
    render(&saved, &cfg.extracted.ir.transition)
}

pub(crate) fn load_case_target(
    case_file: &Path,
    config: &Path,
) -> Result<(CounterexampleRecord, StageConfigOk), CliError> {
    let saved = load_counterexample_record(case_file)
        .map_err(|err| CliError::Usage(format!("{}: {err}", case_file.display())))?;
    let (loaded, tests) = match load_multi_config(config) {
        Some(set) => {
            let set = set?;
            let loaded = set
                .targets
                .into_iter()
                .find(|target| target.config.target.id == saved.target_id)
                .ok_or_else(|| CliError::Usage(format!("unknown target '{}'", saved.target_id)))?;
            (Ok(loaded), Some(set.tests))
        }
        None => (LoadedConfig::load_from_file(config), None),
    };
    let mut diagnostics = Vec::new();
    let cfg = stage_target_config(
        loaded,
        tests.as_ref(),
        &mut None,
        &mut None,
        &mut ExecutionHashes::default(),
        &mut diagnostics,
    )
    .map_err(|(code, _)| {
        let mut message = String::new();
        render_diagnostics(&mut message, &diagnostics);
        CliError::ReplayFailure { code, message }
    })?;
    if saved.target_id != cfg.loaded.config.target.id || saved.ir_digest != cfg.extracted.ir_digest
    {
        return Err(CliError::Usage(format!(
            "counterexample target/digest {}/{} does not match configured target/digest {}/{}",
            saved.target_id, saved.ir_digest, cfg.loaded.config.target.id, cfg.extracted.ir_digest
        )));
    }
    Ok((saved, cfg))
}

fn json_literal(value: &impl Serialize) -> String {
    let json = serde_json::to_string(value).expect("case data is JSON");
    format!("\"{}\"", json.replace('\\', "\\\\").replace('"', "\\\""))
}

fn render(saved: &CounterexampleRecord, transition: &IrTransition) -> Result<String, CliError> {
    let input = &saved.shrunk_input;
    let trace = if saved.stage == CaseStage::Trace {
        let trace: TraceInput<serde_json::Value> = serde_json::from_value(input.event.clone())
            .map_err(|err| CliError::Usage(format!("invalid trace: {err}")))?;
        Some(trace)
    } else {
        None
    };
    let (state, event, trace_metadata) = match trace.as_ref() {
        Some(trace) => (
            &trace.step_state,
            trace.events.get(trace.failed_step).ok_or_else(|| {
                CliError::Usage("trace failure index is out of bounds".to_owned())
            })?,
            serde_json::json!({"failedStep": trace.failed_step, "onError": trace.on_error}),
        ),
        None => (&input.state, &input.event, serde_json::Value::Null),
    };
    let state = json_literal(state);
    let event = json_literal(event);
    let trace = json_literal(&trace_metadata);
    let expected = json_literal(&saved.expected);
    let actual = json_literal(&saved.actual);
    let fixture = json_literal(&saved.fixture_expected);
    let failure = json_literal(&saved.failure_code);
    let recorded_post = saved.postcondition_passed;
    let state_ty = &transition.state_type;
    let event_ty = &transition.event_type;
    let actual_post = match saved.actual {
        RecordedActual::Panic(_) => "let actualPost := Json.null",
        _ => "let actualResult ← BridgeCodec.decodeResult savedActual\n  let actualPost := Json.bool (Spec.post state event actualResult)",
    };

    Ok(format!(
        r#"import Generated.Goals
import Lean.Data.Json

open Lean

namespace BridgeCounterexample

def evaluate : Except String Json := do
  let state ← BridgeCodec.decodeType_{state_ty} (← BridgeCodec.parseStrictJson {state})
  let event ← BridgeCodec.decodeType_{event_ty} (← BridgeCodec.parseStrictJson {event})
  let savedExpected ← BridgeCodec.parseStrictJson {expected}
  let savedActual ← BridgeCodec.parseStrictJson {actual}
  let savedFixtureExpected ← BridgeCodec.parseStrictJson {fixture}
  let failure ← BridgeCodec.parseStrictJson {failure}
  let trace ← BridgeCodec.parseStrictJson {trace}
  let expected := Spec.step state event
  {actual_post}
  return Json.mkObj [
    ("failure", failure),
    ("trace", trace),
    ("valid", Json.bool (Spec.inv state)),
    ("expected", BridgeCodec.encodeResult expected),
    ("expectedValid", Json.bool (Spec.validResult expected)),
    ("expectedPost", Json.bool (Spec.post state event expected)),
    ("savedExpected", savedExpected),
    ("savedActual", savedActual),
    ("savedFixtureExpected", savedFixtureExpected),
    ("savedPost", Json.bool {recorded_post}),
    ("actualPost", actualPost)]

#eval show IO Unit from
  match evaluate with
  | .ok report => IO.println report.compress
  | .error message => throw (IO.userError message)

end BridgeCounterexample
"#
    ))
}
