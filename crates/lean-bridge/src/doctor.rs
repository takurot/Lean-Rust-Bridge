use crate::cargo_meta::{
    parse_cargo_metadata_json, resolve_cargo_bin, CargoLibInfo, CargoMetaError,
};
use crate::config::{load_multi_config, LoadedConfig};
use crate::init::normalize_lean_version;
use crate::ir::IrTypeKind;
use crate::verify::{
    render_diagnostics, run_command_captured, stage_drift, stage_target_config_with_cargo,
    ExecutionHashes, VerifyFormat,
};
use crate::CliResponse;
use lean_bridge_runtime::cases::load_regression_cases_from_file;
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::protocol::{WireEnum, WireResult};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pass,
    Warning,
    Fail,
    Unverified,
}

#[derive(Serialize)]
struct Check {
    target: Option<String>,
    check: &'static str,
    status: Status,
    detail: String,
    hint: &'static str,
}

#[derive(Serialize)]
struct Report {
    schema_version: u32,
    passed: bool,
    exit_code: i32,
    checks: Vec<Check>,
}

impl Report {
    fn add(
        &mut self,
        target: Option<&str>,
        check: &'static str,
        status: Status,
        detail: impl Into<String>,
        hint: &'static str,
    ) {
        self.checks.push(Check {
            target: target.map(str::to_owned),
            check,
            status,
            detail: detail.into(),
            hint,
        });
    }

    fn result(
        &mut self,
        target: Option<&str>,
        check: &'static str,
        result: Result<String, String>,
        hint: &'static str,
    ) {
        let (status, detail) = match result {
            Ok(detail) => (Status::Pass, detail),
            Err(detail) => (Status::Fail, detail),
        };
        self.add(target, check, status, detail, hint);
    }
}

pub(crate) fn run(config: &Path, format: VerifyFormat) -> CliResponse {
    let mut report = Report {
        schema_version: 1,
        passed: false,
        exit_code: 4,
        checks: Vec::new(),
    };
    let config = crate::verify::abs_path(config);
    let cwd = config
        .parent()
        .filter(|path| path.is_dir())
        .unwrap_or(Path::new("."));
    check_rust(&mut report, None, cwd);

    let loaded = match load_multi_config(&config) {
        Some(set) => set.map(|set| (set.targets, Some(set.tests))),
        None => LoadedConfig::load_from_file(&config).map(|target| (vec![target], None)),
    };
    match loaded {
        Ok((targets, tests)) => {
            report.add(
                None,
                "config",
                Status::Pass,
                format!("{} target(s)", targets.len()),
                "",
            );
            for target in targets {
                check_target(&mut report, target, tests.as_ref());
            }
        }
        Err(err) => {
            report.add(
                None,
                "config",
                Status::Fail,
                err.to_string(),
                "Correct the bridge configuration",
            );
            for item in [
                "lean",
                "lake",
                "target",
                "lockfile",
                "fixtures",
                "fixture_semantics",
                "generated",
            ] {
                report.add(
                    None,
                    item,
                    Status::Unverified,
                    "Project configuration could not be loaded",
                    "Fix the configuration and rerun doctor",
                );
            }
        }
    }
    report.passed = !report
        .checks
        .iter()
        .any(|check| check.status == Status::Fail);
    let exit_code = if report.passed {
        ExitCode::Success
    } else {
        ExitCode::ConfigOrSyntaxError
    };
    report.exit_code = exit_code.as_i32();
    let stdout = match format {
        VerifyFormat::Json => {
            serde_json::to_string_pretty(&report).expect("serializable diagnostic report")
        }
        VerifyFormat::Human => {
            let mut text = String::new();
            for check in report.checks {
                let status = match check.status {
                    Status::Pass => "PASS",
                    Status::Warning => "WARN",
                    Status::Fail => "FAIL",
                    Status::Unverified => "UNVERIFIED",
                };
                let target = check.target.as_deref().unwrap_or("project");
                let _ = writeln!(
                    text,
                    "[{status}] {target}/{}: {}",
                    check.check, check.detail
                );
                if !check.hint.is_empty() && check.status != Status::Pass {
                    let _ = writeln!(text, "  {}", check.hint);
                }
            }
            text
        }
    };
    CliResponse {
        exit_code,
        stdout,
        stderr: String::new(),
    }
}

fn check_rust(report: &mut Report, target: Option<&str>, cwd: &Path) {
    let pin = if target.is_some() {
        match rust_pin(cwd) {
            Ok(pin) => pin,
            Err(err) => {
                report.add(
                    target,
                    "rust_pin",
                    Status::Fail,
                    err,
                    "Fix rust-toolchain or rust-toolchain.toml",
                );
                None
            }
        }
    } else {
        None
    };
    for (name, bin) in [("rustc", "rustc".into()), ("cargo", resolve_cargo_bin())] {
        let output = probe(&bin, cwd, &["--version"]);
        let result = output.and_then(|output| {
            let version = output.split_whitespace().nth(1).unwrap_or_default();
            if let Some(pin) = pin.as_deref() {
                if pin.split('.').count() == 3
                    && pin.split('.').all(|part| part.parse::<u32>().is_ok())
                    && version != pin
                {
                    return Err(format!(
                        "selected {name} {version} differs from pinned Rust {pin}"
                    ));
                }
            }
            let mut parts = version.split('.');
            let major = parts.next().and_then(|v| v.parse::<u32>().ok());
            let minor = parts.next().and_then(|v| v.parse::<u32>().ok());
            match major.zip(minor) {
                Some(v) if v >= (1, 90) => Ok(output),
                Some(_) => Err(format!("{output} is below the Bridge MSRV 1.90")),
                None => Err(format!("could not identify version in {output:?}")),
            }
        });
        report.result(
            target,
            name,
            result,
            "Install or select Rust 1.90 or newer and rerun doctor",
        );
    }
}

fn rust_pin(cwd: &Path) -> Result<Option<String>, String> {
    for dir in cwd.ancestors() {
        let text_pin = dir.join("rust-toolchain");
        let toml_pin = dir.join("rust-toolchain.toml");
        let path = if text_pin.is_file() {
            if toml_pin.is_file() {
                return Err(format!(
                    "multiple Rust toolchain files in {}",
                    dir.display()
                ));
            }
            text_pin
        } else if toml_pin.is_file() {
            toml_pin
        } else {
            continue;
        };
        let text = fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        let text = text.trim();
        if path.extension().is_some() || text.starts_with('[') {
            let data: toml::Table =
                toml::from_str(text).map_err(|err| format!("{}: {err}", path.display()))?;
            return Ok(data
                .get("toolchain")
                .and_then(|table| table.get("channel"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned));
        }
        return Ok(Some(text.to_owned()));
    }
    Ok(None)
}

fn probe(bin: &OsStr, cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("RUSTUP_AUTO_INSTALL", "0");
    capture(cmd, 1024 * 1024)
}

fn capture(cmd: Command, max_bytes: usize) -> Result<String, String> {
    let result = run_command_captured(cmd, Some(Duration::from_secs(5)), max_bytes);
    if result.timed_out {
        return Err("command timed out".to_owned());
    }
    if result.status_code == Some(0) {
        return Ok(result.stdout.trim().to_owned());
    }
    Err(result.spawn_error.unwrap_or_else(|| {
        format!(
            "command exited {:?}: {}",
            result.status_code,
            result.stderr.trim()
        )
    }))
}

fn cargo_metadata(manifest: &Path) -> Result<CargoLibInfo, CargoMetaError> {
    let mut cmd = Command::new(resolve_cargo_bin());
    cmd.current_dir(manifest.parent().unwrap_or(Path::new(".")))
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .arg("--manifest-path")
        .arg(manifest);
    let output = capture(cmd, 4 * 1024 * 1024).map_err(CargoMetaError::Protocol)?;
    parse_cargo_metadata_json(&output, manifest)
}

fn check_target(report: &mut Report, loaded: LoadedConfig, tests: Option<&BTreeSet<String>>) {
    let id = loaded.config.target.id.clone();
    let target = Some(id.as_str());
    if let Some(cwd) = loaded
        .resolved
        .rust_manifest
        .parent()
        .filter(|path| path.is_dir())
    {
        check_rust(report, target, cwd);
    }
    check_lean(report, target, &loaded.resolved.lean_dir);
    let cases = loaded.resolved.cases_file.clone();
    let mut hashes = ExecutionHashes::default();
    let mut diagnostics = Vec::new();
    let prepared = stage_target_config_with_cargo(
        Ok(loaded),
        tests,
        &mut None,
        &mut None,
        &mut hashes,
        &mut diagnostics,
        cargo_metadata,
    );
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(_) => {
            let mut detail = String::new();
            render_diagnostics(&mut detail, &diagnostics);
            report.add(
                target,
                "target",
                Status::Fail,
                detail,
                "Correct the manifest or target definition",
            );
            for item in ["lockfile", "generated"] {
                report.add(
                    target,
                    item,
                    Status::Unverified,
                    "Target metadata is unavailable",
                    "Resolve the target error",
                );
            }
            check_cases(report, target, &cases, &[]);
            return;
        }
    };
    report.add(
        target,
        "target",
        Status::Pass,
        "Rust target and configuration agree",
        "",
    );
    let lock = fs::read_to_string(&prepared.cargo_lock_path)
        .map_err(|err| format!("{}: {err}", prepared.cargo_lock_path.display()))
        .and_then(|data| {
            let table: toml::Table = toml::from_str(&data).map_err(|err| err.to_string())?;
            if table
                .get("version")
                .and_then(toml::Value::as_integer)
                .is_some_and(|v| (1..=4).contains(&v))
                || (table.get("version").is_none()
                    && table.get("package").is_some_and(toml::Value::is_array))
            {
                Ok(format!(
                    "{} is present and parses",
                    prepared.cargo_lock_path.display()
                ))
            } else {
                Err("unrecognized Cargo.lock structure".to_owned())
            }
        });
    report.result(
        target,
        "lockfile",
        lock,
        "Generate or repair Cargo.lock with Cargo",
    );
    report.add(
        target,
        "lockfile_freshness",
        Status::Unverified,
        "Dependency lock freshness requires locked Cargo resolution",
        "Run lean-bridge verify",
    );
    let tags = prepared
        .extracted
        .ir
        .types
        .iter()
        .find_map(|ty| {
            if ty.name == prepared.extracted.ir.transition.event_type {
                if let IrTypeKind::Enum { variants } = &ty.kind {
                    return Some(
                        variants
                            .iter()
                            .map(|variant| variant.name.clone())
                            .collect::<Vec<_>>(),
                    );
                }
            }
            None
        })
        .unwrap_or_default();
    check_cases(report, target, &cases, &tags);

    diagnostics.clear();
    let drift = stage_drift(&prepared, &mut hashes, &mut diagnostics)
        .map(|()| "Generated files match".to_owned())
        .map_err(|_| {
            let mut detail = String::new();
            render_diagnostics(&mut detail, &diagnostics);
            detail
        });
    report.result(
        target,
        "generated",
        drift,
        "Inspect the reported changes and run sync and gen-tests",
    );
}

fn check_cases(report: &mut Report, target: Option<&str>, path: &Path, tags: &[String]) {
    let result = load_regression_cases_from_file::<Value, WireEnum, WireResult<Value, Value>, _>(
        path,
        tags,
        |event| &event.tag,
    )
    .map(|cases| format!("{} JSONL records parse", cases.len()))
    .map_err(|err| err.to_string());
    report.result(
        target,
        "fixtures",
        result,
        "Correct cases.jsonl and ensure each declared event has a fixture",
    );
    report.add(
        target,
        "fixture_semantics",
        Status::Unverified,
        "Typed payloads and expected behavior require the audited oracle",
        "Run lean-bridge verify",
    );
}

fn check_lean(report: &mut Report, target: Option<&str>, dir: &Path) {
    let toolchain = fs::read_to_string(dir.join("lean-toolchain"))
        .map_err(|err| err.to_string())
        .and_then(|content| normalize_lean_version(content.trim()).map_err(|err| err.to_string()));
    let pin = match toolchain {
        Ok(pin) => pin,
        Err(err) => {
            report.add(
                target,
                "lean_pin",
                Status::Fail,
                err,
                "Use a supported exact Lean toolchain in lean-toolchain",
            );
            for tool in ["lean", "lake"] {
                report.add(
                    target,
                    tool,
                    Status::Unverified,
                    "Lean pin is unavailable",
                    "Fix lean-toolchain",
                );
            }
            return;
        }
    };
    let expected = pin.rsplit_once(":v").expect("normalized Lean pin").1;
    report.add(target, "lean_pin", Status::Pass, &pin, "");

    for tool in ["lean", "lake"] {
        let result = match executable_on_path(tool) {
            Some(bin) if is_elan_proxy(&bin) => {
                probe(OsStr::new("elan"), dir, &["run", &pin, tool, "--version"])
            }
            Some(bin) => probe(bin.as_os_str(), dir, &["--version"]),
            None => Err(format!("{tool} is missing from PATH")),
        }
        .and_then(|output| {
            let version = if tool == "lean" {
                output
                    .strip_prefix("Lean (version ")
                    .and_then(|s| s.split([',', ' ', ')']).next())
            } else {
                output
                    .split_once("Lean version ")
                    .and_then(|(_, s)| s.split([' ', ')']).next())
            };
            if version == Some(expected) {
                Ok(output)
            } else {
                Err(format!("{output} is not built for Lean {expected}"))
            }
        });
        report.result(
            target,
            tool,
            result,
            "Install the pinned Lean toolchain and check PATH or Elan overrides",
        );
    }
    report.add(
        target,
        "lean_active_override",
        Status::Warning,
        "An Elan version check uses the pinned installation",
        "Check any active Elan override before verify",
    );
}

fn executable_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path).find_map(|dir| {
            let bin = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            bin.is_file().then_some(bin)
        })
    })
}

fn is_elan_proxy(path: &Path) -> bool {
    let Some(elan) = executable_on_path("elan") else {
        return path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            == Some(OsStr::new(".elan"));
    };
    if fs::canonicalize(path)
        .ok()
        .zip(fs::canonicalize(&elan).ok())
        .is_some_and(|(a, b)| a == b)
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fs::metadata(path)
            .ok()
            .zip(fs::metadata(elan).ok())
            .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
        {
            return true;
        }
    }
    path.parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        == Some(OsStr::new(".elan"))
}
