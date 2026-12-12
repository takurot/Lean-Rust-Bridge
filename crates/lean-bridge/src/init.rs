//! Starter project initializer (`lean-bridge init --lean-version VERSION`).

use lean_bridge_runtime::oracle::ExitCode;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Exact verified Lean 4 versions supported by `lean-bridge init`.
pub const SUPPORTED_LEAN_VERSIONS: &[&str] = &["4.34.1"];

const STARTER_LAKEFILE_TOML: &str = r#"# Update `roots` if you change `[target].id` in lean-bridge.toml.
name = "spec"
version = "0.1.0"
defaultTargets = ["Generated", "Models", "Proofs"]

[[lean_lib]]
name = "Generated"
roots = ["Generated.Counter", "Generated.Goals"]

[[lean_lib]]
name = "Models"
roots = ["Models.Counter"]

[[lean_lib]]
name = "Proofs"
roots = ["Proofs.Counter"]

[[lean_exe]]
name = "audit"
root = "Generated.Audit"
supportInterpreter = true

[[lean_exe]]
name = "oracle"
root = "Generated.Oracle"
"#;

const STARTER_CONFIG_TOML: &str = r#"schema_version = 1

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

/// Input options for `lean-bridge init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOptions {
    pub project_dir: PathBuf,
    pub lean_version: String,
}

/// Summary produced after `lean-bridge init` completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOutcome {
    pub lean_toolchain: String,
    pub created_files: Vec<PathBuf>,
    pub guidance: String,
}

/// Errors raised by `lean-bridge init`.
#[derive(Debug, Error)]
pub enum InitError {
    #[error("invalid or unsupported --lean-version '{version}': {reason}. Supported exact versions: {}", SUPPORTED_LEAN_VERSIONS.join(", "))]
    InvalidLeanVersion { version: String, reason: String },
    #[error("target project path is missing or not a directory: {0}")]
    InvalidProjectDir(PathBuf),
    #[error("cannot initialize over existing path without overwriting: {0}")]
    AlreadyExists(PathBuf),
    #[error("I/O error during init ({path}): {reason}")]
    Io { path: PathBuf, reason: String },
}

impl InitError {
    /// Maps user/project pre-flight violations to `Exit 4` and unexpected write errors to `Exit 6`.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::InvalidLeanVersion { .. }
            | Self::InvalidProjectDir(_)
            | Self::AlreadyExists(_) => ExitCode::ConfigOrSyntaxError,
            Self::Io { .. } => ExitCode::RuntimeOrIpcError,
        }
    }
}

/// Validates and normalizes an exact Lean 4 version into `leanprover/lean4:v<VERSION>`.
pub fn normalize_lean_version(raw: &str) -> Result<String, InitError> {
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return Err(InitError::InvalidLeanVersion {
            version: raw.to_owned(),
            reason: "version must be non-empty and contain no whitespace".to_owned(),
        });
    }
    for &ver in SUPPORTED_LEAN_VERSIONS {
        let v_prefixed = format!("v{ver}");
        let full_toolchain = format!("leanprover/lean4:v{ver}");
        if raw == ver || raw == v_prefixed || raw == full_toolchain {
            return Ok(full_toolchain);
        }
    }
    Err(InitError::InvalidLeanVersion {
        version: raw.to_owned(),
        reason: "floating tags (e.g. stable/nightly) and unverified Lean versions are rejected"
            .to_owned(),
    })
}

/// Runs `lean-bridge init` safely without modifying `Cargo.toml` or overwriting existing files.
pub fn run_init(opts: &InitOptions) -> Result<InitOutcome, InitError> {
    let lean_toolchain = normalize_lean_version(&opts.lean_version)?;
    if !opts.project_dir.is_dir() {
        return Err(InitError::InvalidProjectDir(opts.project_dir.clone()));
    }

    let spec_dir = opts.project_dir.join("spec");
    let spec_exists = match fs::symlink_metadata(&spec_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(InitError::InvalidProjectDir(spec_dir));
            }
            true
        }
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => {
            return Err(InitError::Io {
                path: spec_dir,
                reason: e.to_string(),
            })
        }
    };

    let config_path = opts.project_dir.join("lean-bridge.toml");
    let toolchain_path = spec_dir.join("lean-toolchain");
    let lakefile_path = spec_dir.join("lakefile.toml");

    for path in [&config_path, &toolchain_path, &lakefile_path] {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(InitError::AlreadyExists(path.clone())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(InitError::Io {
                    path: path.clone(),
                    reason: e.to_string(),
                })
            }
        }
    }

    let mut created_spec_dir = false;
    if !spec_exists {
        fs::create_dir(&spec_dir).map_err(|e| InitError::Io {
            path: spec_dir.clone(),
            reason: e.to_string(),
        })?;
        created_spec_dir = true;
    }

    let mut created_files: Vec<PathBuf> = Vec::new();
    let toolchain_body = format!("{lean_toolchain}\n");
    let plan: [(&PathBuf, &str); 3] = [
        (&toolchain_path, &toolchain_body),
        (&lakefile_path, STARTER_LAKEFILE_TOML),
        (&config_path, STARTER_CONFIG_TOML),
    ];

    for (path, content) in plan {
        if let Err(err) = create_exclusive_utf8(path, content) {
            let leftover = rollback(&created_files, created_spec_dir.then_some(&spec_dir));
            let reason = if leftover.is_empty() {
                err.to_string()
            } else {
                format!(
                    "{err}; rollback left files requiring manual cleanup: {:?}",
                    leftover
                )
            };
            return Err(InitError::Io {
                path: path.clone(),
                reason,
            });
        }
        created_files.push(path.clone());
    }

    let guidance = build_guidance(&lean_toolchain, &created_files);
    Ok(InitOutcome {
        lean_toolchain,
        created_files,
        guidance,
    })
}

fn create_exclusive_utf8(path: &Path, content: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Err(err) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.flush())
    {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

fn rollback(created_files: &[PathBuf], created_spec_dir: Option<&PathBuf>) -> Vec<PathBuf> {
    let mut leftover = Vec::new();
    for p in created_files.iter().rev() {
        if fs::remove_file(p).is_err() && p.exists() {
            leftover.push(p.clone());
        }
    }
    if let Some(dir) = created_spec_dir {
        if fs::remove_dir(dir).is_err() && dir.exists() {
            leftover.push(dir.clone());
        }
    }
    leftover
}

fn build_guidance(lean_toolchain: &str, created_files: &[PathBuf]) -> String {
    let files_list = created_files
        .iter()
        .map(|p| format!("  - {}", p.display()))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "Initialized Lean-Rust-Bridge (toolchain: {lean_toolchain}).\n\n\
Created files (existing Cargo.toml was not modified):\n{files_list}\n\n\
Add the following to your Cargo.toml `[dev-dependencies]`:\n\n\
[dev-dependencies]\n\
lean-bridge-runtime = \"0.1\"\n\
proptest = \"1\"\n\
serde = {{ version = \"1.0\", features = [\"derive\"] }}\n\
serde_json = \"1.0\"\n\n\
Next steps:\n\
  1. Edit `lean-bridge.toml` (`[target]` / `[generation.ranges]`); if you rename `[target].id`, update `spec/lakefile.toml` roots.\n\
  2. Run `lean-bridge sync` to generate Lean definitions and starter `Models`/`Proofs`.\n\
  3. Run `lean-bridge gen-tests` to generate `tests/lean_bridge_generated.rs`.\n\
  4. Run `lean-bridge verify --format json` for full proof audit and conformance testing.\n\n\
CI note: Running plain `cargo test` without an oracle configured will fail `lean_bridge_generated` with guidance; in Rust-only CI jobs, pass `--lib --bins` or exclude `--test lean_bridge_generated` and run `lean-bridge verify` in a Lean-equipped job."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LoadedConfig;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let root = PathBuf::from("/Volumes/Storage/private/lean-rust-bridge-tmp");
            fs::create_dir_all(&root).unwrap();
            let dir = root.join(format!(
                "p1-1-init-{name}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn normalizes_exact_lean_versions_and_rejects_floating_or_whitespace() {
        for ok in ["4.34.1", "v4.34.1", "leanprover/lean4:v4.34.1"] {
            assert_eq!(
                normalize_lean_version(ok).unwrap(),
                "leanprover/lean4:v4.34.1"
            );
        }
        for bad in [
            "",
            " 4.34.1",
            "4.34.1\n",
            "stable",
            "nightly",
            "latest",
            "leanprover/lean4:4.34.1",
            "4.0.0",
        ] {
            let err = normalize_lean_version(bad).unwrap_err();
            assert_eq!(
                err.exit_code(),
                ExitCode::ConfigOrSyntaxError,
                "for {bad:?}"
            );
        }
    }

    #[test]
    fn init_creates_valid_starter_files_protects_cargo_toml_and_reports_guidance() {
        let tmp = TempDir::new("happy");
        let cargo_toml = tmp.0.join("Cargo.toml");
        let original_cargo = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n";
        fs::write(&cargo_toml, original_cargo).unwrap();

        let out = run_init(&InitOptions {
            project_dir: tmp.0.clone(),
            lean_version: "4.34.1".to_owned(),
        })
        .unwrap();

        assert_eq!(out.lean_toolchain, "leanprover/lean4:v4.34.1");
        assert_eq!(out.created_files.len(), 3);
        assert_eq!(fs::read_to_string(&cargo_toml).unwrap(), original_cargo);
        assert_eq!(
            fs::read_to_string(tmp.0.join("spec/lean-toolchain")).unwrap(),
            "leanprover/lean4:v4.34.1\n"
        );
        let lakefile = fs::read_to_string(tmp.0.join("spec/lakefile.toml")).unwrap();
        assert!(lakefile.contains("supportInterpreter = true"));
        assert!(lakefile.contains("Generated.Audit"));

        let loaded = LoadedConfig::load_from_file(&tmp.0.join("lean-bridge.toml")).unwrap();
        assert_eq!(loaded.config.target.id, "Counter");

        assert!(out.guidance.contains("[dev-dependencies]"));
        assert!(out.guidance.contains("lean-bridge-runtime"));
        assert!(out.guidance.contains("proptest"));
        assert!(out.guidance.contains("serde"));
        assert!(out.guidance.contains("derive"));
        assert!(out.guidance.contains("serde_json"));
        assert!(out.guidance.contains("cargo test"));
    }

    #[test]
    fn init_aborts_on_existing_files_broken_symlinks_or_file_at_spec_without_partial_writes() {
        // Missing project dir -> InvalidProjectDir
        let missing = TempDir::new("missing-base").0.join("does-not-exist");
        let err = run_init(&InitOptions {
            project_dir: missing,
            lean_version: "4.34.1".into(),
        })
        .unwrap_err();
        assert!(matches!(err, InitError::InvalidProjectDir(_)));

        // Pre-existing lean-bridge.toml -> AlreadyExists
        let t1 = TempDir::new("exists-cfg");
        fs::write(t1.0.join("lean-bridge.toml"), "existing").unwrap();
        let err = run_init(&InitOptions {
            project_dir: t1.0.clone(),
            lean_version: "4.34.1".into(),
        })
        .unwrap_err();
        assert!(matches!(err, InitError::AlreadyExists(_)));
        assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        assert!(!t1.0.join("spec").exists());

        // File at `spec` -> InvalidProjectDir
        let t2 = TempDir::new("spec-is-file");
        fs::write(t2.0.join("spec"), "not a dir").unwrap();
        let err = run_init(&InitOptions {
            project_dir: t2.0.clone(),
            lean_version: "4.34.1".into(),
        })
        .unwrap_err();
        assert!(matches!(err, InitError::InvalidProjectDir(_)));
        assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        assert!(!t2.0.join("lean-bridge.toml").exists());

        // Pre-existing spec/lakefile.toml -> AlreadyExists
        let t3 = TempDir::new("exists-lakefile");
        fs::create_dir_all(t3.0.join("spec")).unwrap();
        fs::write(t3.0.join("spec/lakefile.toml"), "existing").unwrap();
        let err = run_init(&InitOptions {
            project_dir: t3.0.clone(),
            lean_version: "4.34.1".into(),
        })
        .unwrap_err();
        assert!(matches!(err, InitError::AlreadyExists(_)));
        assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
        assert!(!t3.0.join("lean-bridge.toml").exists());
        assert!(!t3.0.join("spec/lean-toolchain").exists());

        // Broken symlink at lean-bridge.toml -> AlreadyExists
        #[cfg(unix)]
        {
            let t4 = TempDir::new("broken-symlink");
            std::os::unix::fs::symlink("/nonexistent/target", t4.0.join("lean-bridge.toml"))
                .unwrap();
            let err = run_init(&InitOptions {
                project_dir: t4.0.clone(),
                lean_version: "4.34.1".into(),
            })
            .unwrap_err();
            assert!(matches!(err, InitError::AlreadyExists(_)));
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
            assert!(!t4.0.join("spec").exists());
        }
    }
}
