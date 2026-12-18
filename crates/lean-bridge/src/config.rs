//! Parser and static validator for `lean-bridge.toml` (`schema_version = 1`).

use crate::ident::{
    is_reserved_generated_module_name, is_rust_ident, is_rust_lean_ident, is_valid_module_path,
    is_valid_target_id_ident,
};
use crate::ir::normalize_source_rel_path;
use lean_bridge_runtime::coverage::{VerificationMode, DEFAULT_EXHAUSTIVE_THRESHOLD};
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::strict_json::parse_u64_str;
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Expected configuration schema version.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Inclusive `[min, max]` generation bounds for a scalar field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeSpec {
    pub min: u64,
    pub max: u64,
}

struct U64Flex(u64);

impl<'de> Deserialize<'de> for U64Flex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FlexVisitor;
        impl<'de> Visitor<'de> for FlexVisitor {
            type Value = U64Flex;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-negative integer or canonical base-10 unsigned integer string")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .map(U64Flex)
                    .map_err(|_| E::custom(format!("negative integer {v} is out of range for u64")))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(U64Flex(v))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                parse_u64_str(v)
                    .map(U64Flex)
                    .map_err(|e| E::custom(e.to_string()))
            }
        }
        deserializer.deserialize_any(FlexVisitor)
    }
}

fn deserialize_u64_flex<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    U64Flex::deserialize(deserializer).map(|v| v.0)
}

impl<'de> Deserialize<'de> for RangeSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RangeVisitor;
        impl<'de> Visitor<'de> for RangeVisitor {
            type Value = RangeSpec;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a 2-element array [min, max] of non-negative integers or u64 strings")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let min = seq
                    .next_element::<U64Flex>()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let max = seq
                    .next_element::<U64Flex>()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(3, &self));
                }
                Ok(RangeSpec {
                    min: min.0,
                    max: max.0,
                })
            }
        }
        deserializer.deserialize_seq(RangeVisitor)
    }
}

/// `[project]` section of `lean-bridge.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub rust_manifest: String,
    pub lean_dir: String,
    pub generated_tests_path: String,
}

/// `[target]` section of `lean-bridge.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    pub id: String,
    pub source: String,
    pub module: String,
    pub transition: String,
    pub cases_file: String,
}

/// `[generation]` section of `lean-bridge.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GenerationConfig {
    pub ranges: BTreeMap<String, RangeSpec>,
    pub state_generator: Option<String>,
    pub max_lengths: BTreeMap<String, u32>,
}

/// Optional random event traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceConfig {
    pub max_events: usize,
    pub on_error: lean_bridge_runtime::record::TraceErrorPolicy,
}

/// `[verification]` section of `lean-bridge.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct VerificationConfig {
    pub oracle_mode: String,
    pub trace: Option<TraceConfig>,
    pub mode: VerificationMode,
    #[serde(deserialize_with = "deserialize_u64_flex")]
    pub exhaustive_threshold: u64,
    pub proptest_cases: u32,
    pub max_rejects: u32,
    #[serde(deserialize_with = "deserialize_u64_flex")]
    pub seed: u64,
    pub oracle_timeout_ms: u64,
    pub test_timeout_ms: u64,
}

impl Default for VerificationConfig {
    fn default() -> Self {
        Self {
            oracle_mode: "bridge".to_owned(),
            trace: None,
            mode: VerificationMode::Random,
            exhaustive_threshold: DEFAULT_EXHAUSTIVE_THRESHOLD,
            proptest_cases: 1000,
            max_rejects: 10_000,
            seed: 42,
            oracle_timeout_ms: 5_000,
            test_timeout_ms: 120_000,
        }
    }
}

/// Raw parsed `lean-bridge.toml` preserving original config-relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub project: ProjectConfig,
    pub target: TargetConfig,
    #[serde(default)]
    pub generation: GenerationConfig,
    #[serde(default)]
    pub verification: VerificationConfig,
}

/// Paths resolved relative to the directory containing `lean-bridge.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPaths {
    pub rust_manifest: PathBuf,
    pub lean_dir: PathBuf,
    pub generated_tests_path: PathBuf,
    pub target_source: PathBuf,
    pub cases_file: PathBuf,
}

/// Validated `lean-bridge.toml` along with both original relative and resolved paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    pub config_path: PathBuf,
    pub base_dir: PathBuf,
    pub config: Config,
    pub resolved: ResolvedPaths,
}

/// Configuration loading and static validation errors (all map to `Exit 4`).
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{path}: failed to read config file: {reason}. Hint: verify the path exists and is valid UTF-8.")]
    ReadFile { path: PathBuf, reason: String },
    #[error("{path}: invalid TOML syntax or unknown/duplicate key: {reason}")]
    ParseToml { path: PathBuf, reason: String },
    #[error("{path} [{field}]: {reason}. Hint: {hint}")]
    Validation {
        path: PathBuf,
        field: String,
        reason: String,
        hint: String,
    },
}

impl ConfigError {
    /// All configuration and syntax errors map to `ExitCode::ConfigOrSyntaxError` (4).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::ConfigOrSyntaxError
    }
}

impl Config {
    /// Parses and statically validates `lean-bridge.toml` content.
    pub fn parse_str(input: &str, source_label: &Path) -> Result<Self, ConfigError> {
        let cfg: Config = toml::from_str(input).map_err(|e| ConfigError::ParseToml {
            path: source_label.to_path_buf(),
            reason: e.to_string(),
        })?;
        cfg.validate(source_label)?;
        Ok(cfg)
    }

    fn validate(&self, source_label: &Path) -> Result<(), ConfigError> {
        let err = |field: &str, reason: &str, hint: &str| ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: field.to_owned(),
            reason: reason.to_owned(),
            hint: hint.to_owned(),
        };

        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(err(
                "schema_version",
                &format!(
                    "unsupported schema_version {} (expected {CONFIG_SCHEMA_VERSION})",
                    self.schema_version
                ),
                "set `schema_version = 1`",
            ));
        }

        validate_rel_path(
            source_label,
            "project.rust_manifest",
            &self.project.rust_manifest,
        )?;
        validate_rel_path(source_label, "project.lean_dir", &self.project.lean_dir)?;
        validate_rs_path(
            source_label,
            "project.generated_tests_path",
            &self.project.generated_tests_path,
            false,
        )?;
        validate_rel_path(source_label, "target.cases_file", &self.target.cases_file)?;
        validate_rs_path(source_label, "target.source", &self.target.source, true)?;

        validate_target_id(source_label, &self.target.id)?;
        validate_module_path(source_label, &self.target.module)?;
        if !is_rust_ident(&self.target.transition) {
            return Err(err(
                "target.transition",
                &format!(
                    "'{}' is not a valid ASCII Rust function identifier",
                    self.target.transition
                ),
                "use a valid ASCII Rust identifier such as `step`",
            ));
        }

        if let Some(generator) = &self.generation.state_generator {
            if !is_valid_module_path(generator) {
                return Err(err(
                    "generation.state_generator",
                    &format!("invalid crate-relative Rust function path '{generator}'"),
                    "use plain ASCII Rust identifiers separated by `::`, such as `generators::state`",
                ));
            }
        }

        for (key, range) in &self.generation.ranges {
            validate_range_key(source_label, key)?;
            if range.min > range.max {
                return Err(err(
                    &format!("generation.ranges.{key}"),
                    &format!("empty range: min ({}) > max ({})", range.min, range.max),
                    "ensure `[min, max]` satisfies `min <= max` (bounds are inclusive)",
                ));
            }
        }

        if self.verification.oracle_mode != "bridge" {
            return Err(err(
                "verification.oracle_mode",
                &format!(
                    "unsupported oracle_mode '{}' (only \"bridge\" is supported in MVP)",
                    self.verification.oracle_mode
                ),
                "set `oracle_mode = \"bridge\"`",
            ));
        }
        if let Some(trace) = self.verification.trace {
            use lean_bridge_runtime::record::MAX_TRACE_EVENTS;
            if !(2..=MAX_TRACE_EVENTS).contains(&trace.max_events) {
                return Err(err(
                    "verification.trace.max_events",
                    "trace length bound is outside the supported range",
                    "set max_events between 2 and 64",
                ));
            }
            if self.verification.mode != VerificationMode::Random {
                return Err(err(
                    "verification.mode",
                    "trace testing requires random mode",
                    "set mode = \"random\" with verification.trace",
                ));
            }
        }
        if self.verification.proptest_cases == 0 {
            return Err(err(
                "verification.proptest_cases",
                "proptest_cases must be greater than 0",
                "set `proptest_cases` to a positive integer such as 1000",
            ));
        }
        if self.verification.exhaustive_threshold == 0 {
            return Err(err(
                "verification.exhaustive_threshold",
                "exhaustive_threshold must be greater than 0",
                "set `exhaustive_threshold` to a positive integer such as 100000",
            ));
        }
        if self.verification.oracle_timeout_ms == 0 {
            return Err(err(
                "verification.oracle_timeout_ms",
                "oracle_timeout_ms must be greater than 0",
                "set `oracle_timeout_ms` to a positive millisecond duration such as 5000",
            ));
        }
        if self.verification.test_timeout_ms == 0 {
            return Err(err(
                "verification.test_timeout_ms",
                "test_timeout_ms must be greater than 0",
                "set `test_timeout_ms` to a positive millisecond duration such as 120000",
            ));
        }
        Ok(())
    }
}

/// Normalizes `config_path.parent()`, turning `""` (bare filename) into `"."`.
pub fn normalize_base_dir(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

impl LoadedConfig {
    /// Reads, parses, validates, and resolves relative paths from `config_path`.
    pub fn load_from_file(config_path: &Path) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(config_path).map_err(|e| ConfigError::ReadFile {
            path: config_path.to_path_buf(),
            reason: e.to_string(),
        })?;
        let config = Config::parse_str(&content, config_path)?;
        Ok(Self::from_config(config_path, config))
    }

    fn from_config(config_path: &Path, config: Config) -> Self {
        let base_dir = normalize_base_dir(config_path);
        let resolved = ResolvedPaths {
            rust_manifest: base_dir.join(&config.project.rust_manifest),
            lean_dir: base_dir.join(&config.project.lean_dir),
            generated_tests_path: base_dir.join(&config.project.generated_tests_path),
            target_source: base_dir.join(&config.target.source),
            cases_file: base_dir.join(&config.target.cases_file),
        };
        Self {
            config_path: config_path.to_path_buf(),
            base_dir,
            config,
            resolved,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiConfig {
    schema_version: u32,
    project: MultiProject,
    #[serde(default)]
    generation: GenerationConfig,
    #[serde(default)]
    verification: VerificationConfig,
    targets: Vec<MultiEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiProject {
    rust_manifest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiEntry {
    id: String,
    source: String,
    module: String,
    transition: String,
    cases_file: String,
    lean_dir: String,
    generated_tests_path: String,
    generation: Option<GenerationConfig>,
    verification: Option<VerificationConfig>,
}

impl MultiConfig {
    fn into_configs(self, path: &Path) -> Result<Vec<Config>, ConfigError> {
        if self.targets.is_empty() {
            return Err(multi_error(
                path,
                "targets",
                "at least one [[targets]] entry is required",
            ));
        }
        let mut ids = BTreeSet::new();
        let mut lean_dirs = BTreeSet::<String>::new();
        let mut tests = BTreeSet::<String>::new();
        let mut test_names = BTreeSet::new();
        let mut cases = BTreeSet::new();
        let mut configs = Vec::with_capacity(self.targets.len());

        for entry in self.targets {
            let mut config = Config {
                schema_version: self.schema_version,
                project: ProjectConfig {
                    rust_manifest: self.project.rust_manifest.clone(),
                    lean_dir: entry.lean_dir,
                    generated_tests_path: entry.generated_tests_path,
                },
                target: TargetConfig {
                    id: entry.id,
                    source: entry.source,
                    module: entry.module,
                    transition: entry.transition,
                    cases_file: entry.cases_file,
                },
                generation: entry.generation.unwrap_or_else(|| self.generation.clone()),
                verification: entry
                    .verification
                    .unwrap_or_else(|| self.verification.clone()),
            };

            config.validate(path)?;
            for (field, value) in [
                ("lean_dir", &mut config.project.lean_dir),
                (
                    "generated_tests_path",
                    &mut config.project.generated_tests_path,
                ),
                ("cases_file", &mut config.target.cases_file),
                ("source", &mut config.target.source),
            ] {
                *value = normalize_source_rel_path(value)
                    .map_err(|reason| multi_error(path, field, &reason))?;
            }
            let id = &config.target.id;
            if !ids.insert(id.to_ascii_lowercase()) {
                return Err(multi_error(path, "id", &format!("duplicate ID '{id}'")));
            }
            let dir = config.project.lean_dir.to_lowercase();
            if lean_dirs.iter().any(|other| {
                Path::new(other).starts_with(&dir) || Path::new(&dir).starts_with(other)
            }) {
                return Err(multi_error(
                    path,
                    "lean_dir",
                    &format!("target '{id}' overlaps another target's Lean directory"),
                ));
            }
            lean_dirs.insert(dir);
            let test = config.project.generated_tests_path.to_lowercase();
            let test_name = Path::new(&test).file_stem();
            if tests.iter().any(|other| {
                Path::new(other).starts_with(&test) || Path::new(&test).starts_with(other)
            }) || !test_names.insert(test_name.expect("validated .rs path").to_owned())
            {
                return Err(multi_error(
                    path,
                    "generated_tests_path",
                    &format!("target '{id}' needs a unique Cargo integration test filename"),
                ));
            }
            tests.insert(test);
            if !cases.insert(config.target.cases_file.to_lowercase()) {
                return Err(multi_error(
                    path,
                    "cases_file",
                    &format!("target '{id}' needs its own fixtures file"),
                ));
            }
            configs.push(config);
        }

        for config in &configs {
            let cases = config.target.cases_file.to_lowercase();
            if lean_dirs.iter().any(|dir| {
                let path = Path::new(&cases);
                ["Generated", "Models", "Proofs", ".lake"]
                    .into_iter()
                    .any(|reserved| {
                        path.starts_with(Path::new(dir).join(reserved.to_ascii_lowercase()))
                    })
                    || [
                        "lakefile.lean",
                        "lakefile.toml",
                        "lake-manifest.json",
                        "lean-toolchain",
                    ]
                    .into_iter()
                    .any(|reserved| path == Path::new(dir).join(reserved))
            }) {
                return Err(multi_error(
                    path,
                    "cases_file",
                    "fixtures must not overlap Lean sources, toolchain files, or build output",
                ));
            }
            if tests.contains(&config.target.source.to_lowercase())
                || tests.contains(&cases)
                || lean_dirs.iter().any(|dir| {
                    Path::new(&config.project.generated_tests_path.to_lowercase()).starts_with(dir)
                })
            {
                return Err(multi_error(
                    path,
                    "generated_tests_path",
                    "generated tests must not overlap target sources, fixtures, or Lean directories",
                ));
            }
        }
        Ok(configs)
    }
}

fn multi_error(path: &Path, field: &str, reason: &str) -> ConfigError {
    ConfigError::Validation {
        path: path.to_owned(),
        field: format!("targets.{field}"),
        reason: reason.to_owned(),
        hint: "use independent target IDs, Lake packages, integration tests and fixture paths"
            .to_owned(),
    }
}

/// Parses both config layouts for authority matching against a Git ref.
pub(crate) fn parse_config_set(input: &str, path: &Path) -> Result<Vec<Config>, ConfigError> {
    match toml::from_str::<toml::Table>(input) {
        Ok(table) if table.contains_key("targets") => parse_multi_config(table, path),
        _ => Config::parse_str(input, path).map(|cfg| vec![cfg]),
    }
}

fn parse_multi_config(table: toml::Table, path: &Path) -> Result<Vec<Config>, ConfigError> {
    let parsed: MultiConfig =
        table
            .try_into()
            .map_err(|e: toml::de::Error| ConfigError::ParseToml {
                path: path.to_owned(),
                reason: e.to_string(),
            })?;
    parsed.into_configs(path)
}

pub(crate) struct MultiConfigSet {
    pub(crate) targets: Vec<LoadedConfig>,
    pub(crate) tests: BTreeSet<String>,
}

pub(crate) fn load_multi_config(path: &Path) -> Option<Result<MultiConfigSet, ConfigError>> {
    let input = fs::read_to_string(path).ok()?;
    let table: toml::Table = toml::from_str(&input).ok()?;
    if !table.contains_key("targets") {
        return None;
    }
    Some(parse_multi_config(table, path).and_then(|configs| {
        let targets: Vec<_> = configs
            .into_iter()
            .map(|config| LoadedConfig::from_config(path, config))
            .collect();
        preflight_target_paths(&targets)?;
        let tests = targets
            .iter()
            .map(|loaded| loaded.config.project.generated_tests_path.clone())
            .collect();
        Ok(MultiConfigSet { targets, tests })
    }))
}

fn preflight_target_paths(targets: &[LoadedConfig]) -> Result<(), ConfigError> {
    for loaded in targets {
        let artifact_dir = format!("target/lean-bridge/{}", loaded.config.target.id);
        for (field, rel) in [
            ("lean_dir", &loaded.config.project.lean_dir),
            (
                "generated_tests_path",
                &loaded.config.project.generated_tests_path,
            ),
            ("cases_file", &loaded.config.target.cases_file),
            ("source", &loaded.config.target.source),
            ("artifact_dir", &artifact_dir),
        ] {
            let mut absolute = loaded.base_dir.clone();
            for component in Path::new(rel).components() {
                absolute.push(component);
                match fs::symlink_metadata(&absolute) {
                    Ok(meta) if meta.is_symlink() => {
                        return Err(multi_error(
                            &loaded.config_path,
                            field,
                            &format!(
                                "symbolic link '{}' in target '{}' layout",
                                absolute.display(),
                                loaded.config.target.id
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err(multi_error(&loaded.config_path, field, &err.to_string()));
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_rel_path(source_label: &Path, field: &str, raw: &str) -> Result<(), ConfigError> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: field.to_owned(),
            reason: "path must be non-empty and free of NUL bytes".to_owned(),
            hint: "provide a relative path from lean-bridge.toml".to_owned(),
        });
    }
    let mut has_drive_prefix = false;
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        has_drive_prefix = true;
    }
    let has_parent_traversal = raw.split(['/', '\\']).any(|seg| seg == "..");
    if Path::new(raw).is_absolute()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || has_drive_prefix
        || has_parent_traversal
    {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: field.to_owned(),
            reason: format!(
                "path '{raw}' must be relative within the workspace without `..` or absolute/drive prefixes"
            ),
            hint: "use a path relative to the directory containing lean-bridge.toml".to_owned(),
        });
    }
    Ok(())
}

fn validate_rs_path(
    source_label: &Path,
    field: &str,
    raw: &str,
    allow_mod_stem: bool,
) -> Result<(), ConfigError> {
    validate_rel_path(source_label, field, raw)?;
    if raw.ends_with('/') || raw.ends_with('\\') {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: field.to_owned(),
            reason: format!("expected a `.rs` file path, got directory-like path '{raw}'"),
            hint: "remove the trailing path separator".to_owned(),
        });
    }
    let p = Path::new(raw);
    if p.extension().and_then(|s| s.to_str()) != Some("rs") {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: field.to_owned(),
            reason: format!("expected a `.rs` file path, got '{raw}'"),
            hint: "use a Rust source path ending in `.rs`".to_owned(),
        });
    }
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let valid_stem = if allow_mod_stem && stem == "mod" {
        true
    } else {
        is_rust_ident(stem)
    };
    if !valid_stem {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: field.to_owned(),
            reason: format!(
                "file stem '{stem}' in '{raw}' is not a valid Rust module/test identifier"
            ),
            hint: "name the `.rs` file using a valid ASCII Rust identifier".to_owned(),
        });
    }
    Ok(())
}

fn validate_target_id(source_label: &Path, id: &str) -> Result<(), ConfigError> {
    if !is_valid_target_id_ident(id) {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: "target.id".to_owned(),
            reason: format!("'{id}' is not a valid ASCII Lean/Rust target identifier"),
            hint: "start with an ASCII letter and use only ASCII letters, digits, or `_`"
                .to_owned(),
        });
    }
    if is_reserved_generated_module_name(id) {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: "target.id".to_owned(),
            reason: format!(
                "'{id}' collides with reserved generated Lean module name (Goals/Audit/Oracle)"
            ),
            hint: "choose a domain target id such as `Counter`".to_owned(),
        });
    }
    Ok(())
}

fn validate_module_path(source_label: &Path, module: &str) -> Result<(), ConfigError> {
    if !is_valid_module_path(module) {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: "target.module".to_owned(),
            reason: format!("invalid Rust module path '{module}'"),
            hint: "provide `::`-separated plain ASCII identifiers without `crate`, `self`, `super`, or keywords"
                .to_owned(),
        });
    }
    Ok(())
}

fn validate_range_key(source_label: &Path, key: &str) -> Result<(), ConfigError> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() != 2 || !is_rust_lean_ident(parts[0]) || !is_rust_lean_ident(parts[1]) {
        return Err(ConfigError::Validation {
            path: source_label.to_path_buf(),
            field: format!("generation.ranges.{key}"),
            reason: format!("invalid range key '{key}' (expected `<Type>.<field>`)"),
            hint: "format keys as `\"State.count\"` using valid ASCII identifiers".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lean_bridge_runtime::test_support::TestTempDir;
    use std::fs;

    const VALID_TOML: &str = r#"
schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[generation.ranges]
"State.count" = [0, 3]

[verification]
oracle_mode = "bridge"
proptest_cases = 1000
max_rejects = 10000
seed = 42
oracle_timeout_ms = 5000
test_timeout_ms = 120000
"#;

    #[test]
    fn multi_target_config_rejects_conflicting_file_ownership() {
        const FIRST: &str = r#"
schema_version = 1
[project]
rust_manifest = "Cargo.toml"

[[targets]]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "cases/counter.jsonl"
lean_dir = "spec/counter"
generated_tests_path = "tests/counter.rs"
"#;
        const SECOND: &str = r#"
[[targets]]
id = "Ledger"
source = "src/ledger.rs"
module = "ledger"
transition = "step"
cases_file = "cases/ledger.jsonl"
lean_dir = "spec/ledger"
generated_tests_path = "tests/ledger.rs"
"#;
        let label = Path::new("lean-bridge.toml");
        assert_eq!(
            parse_config_set(&format!("{FIRST}{SECOND}"), label)
                .unwrap()
                .len(),
            2
        );
        let cases = [
            ("Ledger", "counter", "targets.id"),
            ("spec/ledger", "spec", "targets.lean_dir"),
            ("spec/ledger", "spec/counter/nested", "targets.lean_dir"),
            (
                "tests/ledger.rs",
                "other/counter.rs",
                "targets.generated_tests_path",
            ),
            (
                "cases/ledger.jsonl",
                "cases/counter.jsonl",
                "targets.cases_file",
            ),
            (
                "cases/ledger.jsonl",
                "spec/counter/Generated/ledger.jsonl",
                "targets.cases_file",
            ),
            (
                "cases/ledger.jsonl",
                "spec/counter/lakefile.toml",
                "targets.cases_file",
            ),
            (
                "src/ledger.rs",
                "tests/counter.rs",
                "targets.generated_tests_path",
            ),
            (
                "cases/ledger.jsonl",
                "tests/counter.rs",
                "targets.generated_tests_path",
            ),
            (
                "tests/ledger.rs",
                "spec/counter/ledger.rs",
                "targets.generated_tests_path",
            ),
        ];
        for (original, conflicting, expected_field) in cases {
            let source = format!("{FIRST}{}", SECOND.replace(original, conflicting));
            let err = parse_config_set(&source, label).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Validation { field, .. } if field == expected_field),
                "{conflicting}: {err}"
            );
        }
        let err = parse_config_set(
            "schema_version = 1\ntargets = []\n[project]\nrust_manifest = \"Cargo.toml\"\n",
            label,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::Validation { field, .. } if field == "targets.targets"));
    }

    #[test]
    fn config_reports_invalid_trace_settings_and_paths() {
        let label = Path::new("lean-bridge.toml");
        for (suffix, expected_field) in [
            ("\n[verification.trace]\nmax_events = 1\non_error = \"keep_state\"\n", "verification.trace.max_events"),
            ("\nmode = \"auto\"\n[verification.trace]\nmax_events = 8\non_error = \"keep_state\"\n", "verification.mode"),
        ] {
            let err = Config::parse_str(&format!("{VALID_TOML}{suffix}"), label).unwrap_err();
            assert!(matches!(&err, ConfigError::Validation { field, .. } if field == expected_field), "{err}");
        }
        for invalid in ["", "/Cargo.toml", "\\Cargo.toml", "C:/Cargo.toml"] {
            let config = VALID_TOML.replace("Cargo.toml", &invalid.replace('\\', "\\\\"));
            let err = Config::parse_str(&config, label).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Validation { field, .. } if field == "project.rust_manifest"),
                "{err}"
            );
        }
        let config = VALID_TOML.replace("src/counter.rs", "src/counter.rs/");
        let err = Config::parse_str(&config, label).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Validation { field, .. } if field == "target.source"),
            "{err}"
        );
    }

    #[test]
    fn parses_plain_crate_relative_state_generator_path() {
        let config_with_hook = |path| {
            VALID_TOML.replace(
                "[generation.ranges]",
                &format!("[generation]\nstate_generator = {path:?}\n\n[generation.ranges]"),
            )
        };
        let as_config = Path::new("lean-bridge.toml");
        assert!(Config::parse_str(&config_with_hook("counter::state_strategy"), as_config).is_ok());
        for path in [
            "",
            "crate::state_strategy",
            "::other::strategy",
            "make()",
            "生成",
        ] {
            assert!(
                matches!(
                    Config::parse_str(&config_with_hook(path), as_config),
                    Err(ConfigError::Validation { field, .. })
                        if field == "generation.state_generator"
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn parses_valid_full_config_and_minimal_defaults() {
        let cfg = Config::parse_str(VALID_TOML, Path::new("lean-bridge.toml")).unwrap();
        assert_eq!(cfg.schema_version, 1);
        assert_eq!(cfg.target.id, "Counter");
        assert_eq!(
            cfg.generation.ranges.get("State.count"),
            Some(&RangeSpec { min: 0, max: 3 })
        );
        assert_eq!(cfg.verification.seed, 42);

        let minimal = r#"
schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"
[target]
id = "Counter"
source = "src/counter/mod.rs"
module = "foo::bar"
transition = "step"
cases_file = "cases.jsonl"
"#;
        let min_cfg = Config::parse_str(minimal, Path::new("lean-bridge.toml")).unwrap();
        assert!(min_cfg.generation.ranges.is_empty());
        assert_eq!(min_cfg.verification, VerificationConfig::default());
        assert_eq!(
            normalize_base_dir(Path::new("lean-bridge.toml")),
            Path::new(".")
        );
    }

    #[test]
    fn supports_u64_max_strings_for_ranges_and_seed() {
        let toml = r#"
schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"
[target]
id = "BigUint"
source = "src/lib.rs"
module = "big"
transition = "step"
cases_file = "cases.jsonl"
[generation.ranges]
"State.val" = ["9007199254740991", "18446744073709551615"]
[verification]
max_rejects = 0
seed = "18446744073709551615"
"#;
        let cfg = Config::parse_str(toml, Path::new("lean-bridge.toml")).unwrap();
        assert_eq!(
            cfg.generation.ranges["State.val"],
            RangeSpec {
                min: 9_007_199_254_740_991,
                max: u64::MAX,
            }
        );
        assert_eq!(cfg.verification.max_rejects, 0);
        assert_eq!(cfg.verification.seed, u64::MAX);
    }

    #[test]
    fn rejects_unknown_keys_duplicate_keys_and_invalid_values() {
        let cases = [
            VALID_TOML.replace("schema_version = 1", "schema_version = 2"),
            format!("{VALID_TOML}\nextra_root = 1\n"),
            VALID_TOML.replace("seed = 42", "seed = 42\nunknown_ver = true"),
            VALID_TOML.replace("seed = 42", "seed = 42\nseed = 43"),
            VALID_TOML.replace(
                "\"State.count\" = [0, 3]",
                "\"State.count\" = [0, 3]\n\"State.count\" = [1, 2]",
            ),
            VALID_TOML.replace(r#"oracle_mode = "bridge""#, r#"oracle_mode = "transpile""#),
            VALID_TOML.replace("proptest_cases = 1000", "proptest_cases = 0"),
            VALID_TOML.replace("oracle_timeout_ms = 5000", "oracle_timeout_ms = 0"),
            VALID_TOML.replace("test_timeout_ms = 120000", "test_timeout_ms = 0"),
            VALID_TOML.replace("[0, 3]", "[]"),
            VALID_TOML.replace("[0, 3]", "[0]"),
            VALID_TOML.replace("[0, 3]", "[0, 1, 2]"),
            VALID_TOML.replace("[0, 3]", "[3, 0]"),
            VALID_TOML.replace("[0, 3]", "[-1, 3]"),
            VALID_TOML.replace("[0, 3]", r#"["01", "3"]"#),
            VALID_TOML.replace("[0, 3]", r#"["0", "18446744073709551616"]"#),
            VALID_TOML.replace("\"State.count\"", "\"count\""),
            VALID_TOML.replace("\"State.count\"", "\"State.a.b\""),
            VALID_TOML.replace("\"State.count\"", "\"type.count\""),
            VALID_TOML.replace(r#"lean_dir = "spec""#, r#"lean_dir = "/tmp/spec""#),
            VALID_TOML.replace(r#"lean_dir = "spec""#, r#"lean_dir = "../spec""#),
            VALID_TOML.replace(r#"lean_dir = "spec""#, r#"lean_dir = "   ""#),
            VALID_TOML.replace(
                r#"source = "src/counter.rs""#,
                r#"source = "../outside.rs""#,
            ),
            VALID_TOML.replace(
                r#"source = "src/counter.rs""#,
                r#"source = "src/../outside.rs""#,
            ),
            VALID_TOML.replace(
                r#"source = "src/counter.rs""#,
                r#"source = "src/counter.txt""#,
            ),
            VALID_TOML.replace(
                r#"source = "src/counter.rs""#,
                r#"source = "src/counter.rs/""#,
            ),
            VALID_TOML.replace(
                r#"generated_tests_path = "tests/lean_bridge_generated.rs""#,
                r#"generated_tests_path = "tests/mod.rs""#,
            ),
            VALID_TOML.replace(r#"id = "Counter""#, r#"id = "Goals""#),
            VALID_TOML.replace(r#"id = "Counter""#, r#"id = "audit""#),
            VALID_TOML.replace(r#"id = "Counter""#, r#"id = "ORACLE""#),
            VALID_TOML.replace(r#"id = "Counter""#, r#"id = "Type""#),
            VALID_TOML.replace(r#"id = "Counter""#, r#"id = "Sort""#),
            VALID_TOML.replace(r#"id = "Counter""#, r#"id = "1Bad""#),
            VALID_TOML.replace(r#"module = "counter""#, r#"module = "crate::counter""#),
            VALID_TOML.replace(r#"module = "counter""#, r#"module = "::counter""#),
            VALID_TOML.replace(r#"module = "counter""#, r#"module = "counter::""#),
            VALID_TOML.replace(r#"transition = "step""#, r#"transition = "fn""#),
        ];

        for (i, bad) in cases.iter().enumerate() {
            let err = Config::parse_str(bad, Path::new("lean-bridge.toml"))
                .expect_err(&format!("case #{i} should fail:\n{bad}"));
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        }
    }

    #[test]
    fn resolves_paths_relative_to_config_file_and_handles_missing_files() {
        let tmp = TestTempDir::new("p1-1-cfg-paths");
        let sub = tmp.path().join("nested");
        fs::create_dir_all(&sub).unwrap();
        let cfg_path = sub.join("lean-bridge.toml");
        fs::write(&cfg_path, VALID_TOML).unwrap();

        let loaded = LoadedConfig::load_from_file(&cfg_path).unwrap();
        assert_eq!(loaded.base_dir, sub);
        assert_eq!(loaded.config.project.lean_dir, "spec");
        assert_eq!(loaded.resolved.lean_dir, sub.join("spec"));
        assert_eq!(loaded.resolved.target_source, sub.join("src/counter.rs"));

        let missing = LoadedConfig::load_from_file(&tmp.path().join("missing.toml")).unwrap_err();
        assert_eq!(missing.exit_code(), ExitCode::ConfigOrSyntaxError);

        let dir_err = LoadedConfig::load_from_file(&sub).unwrap_err();
        assert_eq!(dir_err.exit_code(), ExitCode::ConfigOrSyntaxError);

        let bad_utf8 = tmp.path().join("bad.toml");
        fs::write(&bad_utf8, [0xFF, 0xFE, 0x00]).unwrap();
        let utf8_err = LoadedConfig::load_from_file(&bad_utf8).unwrap_err();
        assert_eq!(utf8_err.exit_code(), ExitCode::ConfigOrSyntaxError);
    }

    #[test]
    fn parses_verification_mode_and_exhaustive_threshold_flexibly() {
        let base_default = Config::parse_str(VALID_TOML, Path::new("lean-bridge.toml")).unwrap();
        assert_eq!(base_default.verification.mode, VerificationMode::Random);
        assert_eq!(base_default.verification.exhaustive_threshold, 100_000);

        let auto_toml = VALID_TOML.replacen(
            "seed = 42",
            "seed = 42\nmode = \"auto\"\nexhaustive_threshold = \"50000\"",
            1,
        );
        let parsed = Config::parse_str(&auto_toml, Path::new("lean-bridge.toml")).unwrap();
        assert_eq!(parsed.verification.mode, VerificationMode::Auto);
        assert_eq!(parsed.verification.exhaustive_threshold, 50_000);

        for bad in [
            VALID_TOML.replacen("seed = 42", "seed = 42\nmode = \"magic\"", 1),
            VALID_TOML.replacen("seed = 42", "seed = 42\nexhaustive_threshold = 0", 1),
        ] {
            let err = Config::parse_str(&bad, Path::new("lean-bridge.toml")).unwrap_err();
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        }
    }
}
