use crate::ir::{IrPrimitive, IrStructField, IrTypeDef, IrTypeKind, IrTypeRef};
use crate::lean_repro::load_case_target;
use crate::verify::{
    expected_managed_rel_paths, generate_run_id, hash_optional_file, init_execution_record,
    render_diagnostics, stage_audit, stage_drift, StageConfigOk, SystemVerifyRunner,
};
use crate::CliError;
use lean_bridge_runtime::cases::{load_regression_cases_from_str, RegressionCase};
use lean_bridge_runtime::oracle::{ExitCode, OracleClient, OracleConfig};
use lean_bridge_runtime::protocol::{WireEnum, WireResult};
use lean_bridge_runtime::record::{CaseStage, CounterexampleRecord};
use lean_bridge_runtime::strict_json::{parse_i64_str, parse_strict, parse_u64_str};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

type Expected = WireResult<Value, Value>;
type Fixture = RegressionCase<Value, WireEnum, Expected>;

pub(crate) fn run(
    case_file: &Path,
    config: &Path,
    approved_expected: Option<&Path>,
) -> Result<String, CliError> {
    let (saved, cfg) = load_case_target(case_file, config)?;
    if saved.stage == CaseStage::Trace {
        return Err(CliError::Usage(
            "a trace counterexample cannot be promoted to a single-transition fixture; use replay or write a reviewed regression manually".to_owned(),
        ));
    }
    let event: WireEnum = serde_json::from_value(saved.shrunk_input.event.clone())
        .map_err(|err| CliError::Usage(format!("invalid shrunk event: {err}")))?;
    let tags = configured_event_tags(&cfg, &event)?;
    let path = &cfg.loaded.resolved.cases_file;
    let ir = &cfg.extracted.ir;
    if !matches_model(
        &ir.types,
        &ir.transition.state_type,
        &saved.shrunk_input.state,
    ) {
        return Err(CliError::Usage(
            "shrunk state does not match the declared wire type".to_owned(),
        ));
    }
    let Some(expected_file) = approved_expected else {
        let action = if let Some(advisory) = &saved.expected {
            let expected: Expected = serde_json::from_value(advisory.clone())
                .map_err(|err| CliError::Usage(format!("invalid recorded expectation: {err}")))?;
            check_expected_type(&cfg, &expected)?;
            let candidate = Fixture {
                name: Some(case_name(&saved)),
                state: saved.shrunk_input.state.clone(),
                event: event.clone(),
                expected,
            };
            if append_candidate(&read(path)?, &candidate, &tags)?.is_none() {
                "A matching fixture is already present."
            } else {
                "Candidate would append one fixture."
            }
        } else {
            "No expectation was recorded. Review the input and supply an independent expectation before checking for duplicates."
        };
        let preview = serde_json::json!({
            "name": case_name(&saved),
            "state": saved.shrunk_input.state,
            "event": event,
            "expected": saved.expected,
        });
        return Ok(format!(
            "target={}\n--- {}\n+++ proposed fixture\n+{}\n{action}\nThe recorded Lean expectation is advisory. Write an independently reviewed result to a JSON file and use --approve --expected-file. The audited oracle checks typed values and semantics before append.",
            saved.target_id, path.display(), preview,
        ));
    };
    let expected: Expected = parse_strict(&read(expected_file)?)
        .map_err(|err| CliError::Usage(format!("invalid approved expected result: {err}")))?;
    check_expected_type(&cfg, &expected)?;
    let fixture = Fixture {
        name: Some(case_name(&saved)),
        state: saved.shrunk_input.state.clone(),
        event,
        expected,
    };
    let expected_path = fs::canonicalize(&cfg.loaded.base_dir)
        .map_err(|err| io_failure(&cfg.loaded.base_dir, err))?
        .join(&cfg.loaded.config.target.cases_file);
    let fixture_path = canonical_regular_file(path)?;
    if expected_path != fixture_path {
        return Err(CliError::Usage(
            "cases.jsonl is reached through a symbolic link".to_owned(),
        ));
    }
    let dir = fixture_path.parent().expect("canonical file has parent");
    let name = fixture_path
        .file_name()
        .expect("canonical file has name")
        .to_string_lossy();
    let (_lock, lock_file) = ExclusivePath::create(dir.join(format!(".{name}.promote.lock")))?;
    drop(lock_file);
    if canonical_regular_file(path)? != fixture_path {
        return Err(CliError::Usage(
            "cases.jsonl moved before the promotion lock was acquired".to_owned(),
        ));
    }
    let (original, destination) = fixture_snapshot(&fixture_path)?;
    for source in [case_file, expected_file] {
        let alias = fs::canonicalize(source).map_err(|err| io_failure(source, err))?;
        let source_metadata = fs::metadata(&alias).map_err(|err| io_failure(source, err))?;
        if alias == fixture_path || same_file(&source_metadata, &destination) {
            return Err(CliError::Usage(
                "an input file aliases cases.jsonl".to_owned(),
            ));
        }
    }
    let Some(updated) = append_candidate(&original, &fixture, &tags)? else {
        return Ok(format!(
            "target={} fixture already present",
            saved.target_id
        ));
    };

    let audit_inputs = audit_input_paths(&cfg);
    let before_audit = audit_inputs
        .iter()
        .map(|path| hash_optional_file(path))
        .collect::<Vec<_>>();
    validate_with_oracle(&cfg, &fixture)?;
    if audit_inputs
        .iter()
        .map(|path| hash_optional_file(path))
        .ne(before_audit)
    {
        return Err(CliError::Usage(
            "verification inputs changed during promotion; review them and rerun".to_owned(),
        ));
    }
    let (temporary, mut file) =
        ExclusivePath::create(dir.join(format!(".{name}.promote-{}", generate_run_id())))?;
    file.set_permissions(destination.permissions())
        .and_then(|()| file.write_all(updated.as_bytes()))
        .and_then(|()| file.sync_all())
        .map_err(|err| io_failure(&temporary.0, err))?;
    drop(file);

    let (current, metadata) = fixture_snapshot(&fixture_path)?;
    if canonical_regular_file(path)? != fixture_path
        || current != original
        || !unchanged_metadata(&destination, &metadata)
    {
        return Err(CliError::Usage(
            "cases.jsonl changed during promotion; review it and rerun".to_owned(),
        ));
    }
    fs::rename(&temporary.0, &fixture_path).map_err(|err| io_failure(&fixture_path, err))?;
    if read(&fixture_path)? != updated {
        return Err(io_failure(
            &fixture_path,
            "could not verify the appended fixture; inspect the file",
        ));
    }
    Ok(format!(
        "target={} appended regression fixture to {}",
        saved.target_id,
        path.display()
    ))
}

fn case_name(saved: &CounterexampleRecord) -> String {
    format!("promoted-{}-{}", saved.target_id, saved.run_id)
}

fn check_expected_type(cfg: &StageConfigOk, expected: &Expected) -> Result<(), CliError> {
    let ir = &cfg.extracted.ir;
    let (ty, value) = match expected {
        Expected::Ok(value) => (&ir.transition.state_type, value),
        Expected::Err(value) => (&ir.transition.error_type, value),
    };
    if matches_model(&ir.types, ty, value) {
        Ok(())
    } else {
        Err(CliError::Usage(
            "fixture expectation does not match the declared wire type".to_owned(),
        ))
    }
}

fn matches_model(types: &[IrTypeDef], name: &str, value: &Value) -> bool {
    match types.iter().find(|ty| ty.name == name).map(|ty| &ty.kind) {
        Some(IrTypeKind::Struct { fields }) => matches_fields(types, fields, value),
        Some(IrTypeKind::Enum { variants }) => serde_json::from_value::<WireEnum>(value.clone())
            .ok()
            .is_some_and(|wire| {
                variants
                    .iter()
                    .find(|variant| variant.name == wire.tag)
                    .is_some_and(|variant| {
                        match (&variant.payload, &variant.fields, wire.value.as_ref()) {
                            (None, None, None) => true,
                            (Some(ty), None, Some(value)) => matches_wire(types, ty, value),
                            (None, Some(fields), Some(value)) => {
                                matches_fields(types, fields.fields(), value)
                            }
                            _ => false,
                        }
                    })
            }),
        None => false,
    }
}

fn matches_fields(types: &[IrTypeDef], fields: &[IrStructField], value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        obj.len() == fields.len()
            && fields.iter().all(|field| {
                obj.get(&field.name)
                    .is_some_and(|value| matches_wire(types, &field.ty, value))
            })
    })
}

fn matches_wire(types: &[IrTypeDef], ty: &IrTypeRef, value: &Value) -> bool {
    match ty {
        IrTypeRef::Primitive(IrPrimitive::Bool) => value.is_boolean(),
        IrTypeRef::Primitive(prim) => value.as_str().is_some_and(|raw| {
            if let Some(max) = prim.max_uint_value() {
                parse_u64_str(raw).is_ok_and(|n| n <= max)
            } else if let Some((min, max)) = prim.signed_bounds() {
                parse_i64_str(raw).is_ok_and(|n| (min..=max).contains(&n))
            } else {
                false
            }
        }),
        IrTypeRef::Model(name) => matches_model(types, name, value),
        IrTypeRef::Option(inner) => serde_json::from_value::<WireEnum>(value.clone())
            .ok()
            .is_some_and(|wire| match (wire.tag.as_str(), wire.value.as_ref()) {
                ("None", None) => true,
                ("Some", Some(value)) => matches_wire(types, inner, value),
                _ => false,
            }),
        IrTypeRef::Vec { max_len, element } => value.as_array().is_some_and(|items| {
            items.len() <= *max_len as usize
                && items.iter().all(|item| matches_wire(types, element, item))
        }),
        IrTypeRef::String(max) => value.as_str().is_some_and(|s| s.len() <= *max as usize),
    }
}

fn configured_event_tags(cfg: &StageConfigOk, event: &WireEnum) -> Result<Vec<String>, CliError> {
    let ir = &cfg.extracted.ir;
    let variants = ir
        .types
        .iter()
        .find_map(|model| match &model.kind {
            IrTypeKind::Enum { variants } if model.name == ir.transition.event_type => {
                Some(variants)
            }
            _ => None,
        })
        .ok_or_else(|| CliError::Usage("target has no event enum".to_owned()))?;
    let value = serde_json::to_value(event).expect("wire enum serializes");
    if !matches_model(&ir.types, &ir.transition.event_type, &value) {
        return Err(CliError::Usage(format!(
            "invalid wire type for event '{}'",
            event.tag
        )));
    }
    Ok(variants
        .iter()
        .map(|variant| variant.name.clone())
        .collect())
}

fn append_candidate(
    existing: &str,
    fixture: &Fixture,
    required: &[String],
) -> Result<Option<String>, CliError> {
    let parse = |text| {
        load_regression_cases_from_str::<Value, WireEnum, Expected, _>(text, required, |event| {
            &event.tag
        })
        .map_err(|err| CliError::Usage(format!("invalid regression fixtures: {err}")))
    };
    let mut duplicate = false;
    for loaded in parse(existing)? {
        let old = loaded.case;
        if old.state == fixture.state && old.event == fixture.event {
            if old.expected != fixture.expected {
                return Err(CliError::Usage(format!(
                    "conflicting expectation for the same state and event on fixture line {}",
                    loaded.line_number,
                )));
            }
            duplicate = true;
        }
    }
    if duplicate {
        return Ok(None);
    }
    let mut updated = existing.to_owned();
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&serde_json::to_string(fixture).expect("fixture consists of JSON values"));
    updated.push('\n');
    parse(&updated)?;
    Ok(Some(updated))
}

fn audit_input_paths(cfg: &StageConfigOk) -> Vec<PathBuf> {
    let loaded = &cfg.loaded;
    let target = &loaded.config.target.id;
    let lean = &loaded.resolved.lean_dir;
    [
        loaded.config_path.clone(),
        loaded.resolved.target_source.clone(),
        lean.join(format!("Models/{target}.lean")),
        lean.join(format!("Proofs/{target}.lean")),
        lean.join("lean-toolchain"),
        lean.join("lakefile.toml"),
        lean.join("lakefile.lean"),
    ]
    .into_iter()
    .chain(
        expected_managed_rel_paths(loaded, target)
            .into_iter()
            .map(|path| loaded.base_dir.join(path)),
    )
    .collect()
}

fn validate_with_oracle(cfg: &StageConfigOk, fixture: &Fixture) -> Result<(), CliError> {
    let runner = SystemVerifyRunner;
    let mut record = init_execution_record(&runner);
    let mut diagnostics = Vec::new();
    let format_error = |code, diagnostics: &[_]| {
        let mut message = String::new();
        render_diagnostics(&mut message, diagnostics);
        CliError::VerifyFailure { code, message }
    };
    stage_drift(cfg, &mut record.hashes, &mut diagnostics)
        .map_err(|code| format_error(code, &diagnostics))?;
    let audit = stage_audit(
        &runner,
        cfg,
        &generate_run_id(),
        &mut record.hashes,
        &mut record.tool_versions,
        &mut None,
        &mut diagnostics,
    )
    .map_err(|code| format_error(code, &diagnostics))?;
    let config = &cfg.loaded.config;
    let mut oracle_config = OracleConfig::new(
        audit.oracle_bin,
        &config.target.id,
        &cfg.extracted.ir_digest,
    );
    oracle_config.cwd = Some(cfg.loaded.resolved.lean_dir.clone());
    oracle_config.timeout = Duration::from_millis(config.verification.oracle_timeout_ms);
    oracle_config.test_timeout = Duration::from_millis(config.verification.test_timeout_ms);
    let wrap = |err: lean_bridge_runtime::oracle::OracleError| CliError::VerifyFailure {
        code: err.exit_code(),
        message: err.to_string(),
    };
    let mut oracle = OracleClient::spawn(oracle_config).map_err(wrap)?;
    if !oracle.validate(&fixture.state).map_err(wrap)? {
        return Err(CliError::Usage(
            "shrunk state does not satisfy the current Lean invariant".to_owned(),
        ));
    }
    let checked = oracle
        .check(&fixture.state, &fixture.event, &fixture.expected)
        .map_err(wrap)?;
    if checked.expected != fixture.expected || !checked.actual_valid || !checked.post {
        return Err(CliError::Usage(
            "approved expectation disagrees with the audited Lean model".to_owned(),
        ));
    }
    oracle
        .shutdown()
        .map_err(|err| io_failure(&cfg.loaded.resolved.lean_dir, err))
}

fn canonical_regular_file(path: &Path) -> Result<PathBuf, CliError> {
    let meta = fs::symlink_metadata(path).map_err(|err| io_failure(path, err))?;
    if !meta.is_file() {
        return Err(CliError::Usage(format!(
            "{} must be a regular file",
            path.display()
        )));
    }
    fs::canonicalize(path).map_err(|err| io_failure(path, err))
}

fn fixture_snapshot(path: &Path) -> Result<(String, fs::Metadata), CliError> {
    let file = File::open(path).map_err(|err| io_failure(path, err))?;
    let metadata = file.metadata().map_err(|err| io_failure(path, err))?;
    if !metadata.is_file() {
        return Err(CliError::Usage(format!(
            "{} must be a regular file",
            path.display()
        )));
    }
    let mut file = file;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|err| io_failure(path, err))?;
    Ok((text, metadata))
}

fn unchanged_metadata(original: &fs::Metadata, current: &fs::Metadata) -> bool {
    (!cfg!(unix) || same_file(original, current))
        && original.permissions() == current.permissions()
        && original.modified().ok() == current.modified().ok()
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

struct ExclusivePath(PathBuf);

impl ExclusivePath {
    fn create(path: PathBuf) -> Result<(Self, File), CliError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| {
                if err.kind() == ErrorKind::AlreadyExists {
                    io_failure(&path, "file already exists; check for another promotion")
                } else {
                    io_failure(&path, err)
                }
            })?;
        Ok((Self(path), file))
    }
}

impl Drop for ExclusivePath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn read(path: &Path) -> Result<String, CliError> {
    fs::read_to_string(path).map_err(|err| io_failure(path, err))
}

fn io_failure(path: &Path, reason: impl std::fmt::Display) -> CliError {
    CliError::VerifyFailure {
        code: ExitCode::RuntimeOrIpcError,
        message: format!("{}: {reason}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(n: u8, expected: Expected) -> Fixture {
        Fixture {
            name: None,
            state: serde_json::json!({"count": n.to_string()}),
            event: WireEnum::unit("Inc"),
            expected,
        }
    }

    #[cfg(unix)]
    #[test]
    fn identifies_replaced_fixture_even_when_contents_match() {
        let dir = lean_bridge_runtime::test_support::TestTempDir::new("fixture-replacement");
        let path = dir.path().join("cases.jsonl");
        fs::write(&path, "same bytes").unwrap();
        let (old, metadata) = fixture_snapshot(&path).unwrap();
        let replacement = dir.path().join("replacement");
        fs::write(&replacement, &old).unwrap();
        fs::rename(&replacement, &path).unwrap();
        let (new, new_metadata) = fixture_snapshot(&path).unwrap();
        assert_eq!(old, new);
        assert!(!unchanged_metadata(&metadata, &new_metadata));
    }

    #[test]
    fn validates_nested_wire_types_without_applying_generation_ranges() {
        use serde_json::json;
        let state = IrTypeDef {
            name: "State".to_owned(),
            kind: IrTypeKind::Struct {
                fields: vec![IrStructField {
                    name: "samples".to_owned(),
                    ty: IrTypeRef::Vec {
                        max_len: 1,
                        element: Box::new(IrTypeRef::Option(Box::new(IrTypeRef::Primitive(
                            IrPrimitive::I8,
                        )))),
                    },
                }],
            },
        };
        let types = [state];
        let good = json!({"samples":[{"tag":"Some","value":"-128"}]});
        assert!(matches_model(&types, "State", &good));
        for malformed in [
            json!({"samples":[{"tag":"Some","value":"-129"}]}),
            json!({"samples":[{"tag":"Some","value":"-0"}]}),
            json!({"samples":[{"tag":"Some","value":-1}]}),
            json!({"samples":[{"tag":"None","value":null}]}),
            json!({"samples":[{"tag":"None"},{"tag":"None"}]}),
            json!({"samples":[],"extra":true}),
        ] {
            assert!(!matches_model(&types, "State", &malformed), "{malformed}");
        }
    }

    #[test]
    fn preserves_existing_bytes_and_distinguishes_duplicates_from_conflicts() {
        let tags = ["Inc".to_owned()];
        let initial = "  {\"state\":{\"count\":\"0\"},\"event\":{\"tag\":\"Inc\"},\"expected\":{\"ok\":{\"count\":\"1\"}}}";
        let new = fixture(1, Expected::Ok(serde_json::json!({"count": "2"})));
        let updated = append_candidate(initial, &new, &tags).unwrap().unwrap();
        assert!(updated.starts_with(&format!("{initial}\n")));
        assert_eq!(updated.lines().count(), 2);
        assert!(append_candidate(&updated, &new, &tags).unwrap().is_none());
        let conflict = fixture(1, Expected::Err(serde_json::json!({"tag": "Full"})));
        assert!(append_candidate(&updated, &conflict, &tags)
            .unwrap_err()
            .to_string()
            .contains("fixture line 2"));
        assert!(append_candidate("invalid", &new, &tags).is_err());
    }
}
