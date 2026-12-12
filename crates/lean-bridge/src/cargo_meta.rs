//! `cargo metadata` resolver for target library crate metadata.

use lean_bridge_runtime::oracle::ExitCode;
use serde::Deserialize;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use thiserror::Error;

/// Resolved Rust library metadata for a target `Cargo.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoLibInfo {
    pub package_name: String,
    pub lib_name: String,
    pub lib_src_path: PathBuf,
    pub manifest_path: PathBuf,
}

/// Errors raised while resolving Cargo library metadata.
#[derive(Debug, Error)]
pub enum CargoMetaError {
    #[error("manifest not found or not a file: {0}")]
    MissingManifest(PathBuf),
    #[error("cargo metadata failed for {manifest_path}: {stderr}")]
    InvalidManifest {
        manifest_path: PathBuf,
        stderr: String,
    },
    #[error("virtual workspace manifest has no root package: {0}")]
    VirtualWorkspace(PathBuf),
    #[error("no linkable Rust library target (lib/rlib) found in {0}")]
    NoLibraryTarget(PathBuf),
    #[error("failed to invoke cargo metadata: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("cargo metadata terminated abnormally or produced invalid output: {0}")]
    Protocol(String),
}

impl CargoMetaError {
    /// Maps configuration/manifest issues to `Exit 4` and tooling/IPC errors to `Exit 6`.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::MissingManifest(_)
            | Self::InvalidManifest { .. }
            | Self::VirtualWorkspace(_)
            | Self::NoLibraryTarget(_) => ExitCode::ConfigOrSyntaxError,
            Self::Spawn(_) | Self::Protocol(_) => ExitCode::RuntimeOrIpcError,
        }
    }
}

#[derive(Debug, Deserialize)]
struct MetadataOutput {
    packages: Vec<MetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<MetadataTarget>,
}

#[derive(Debug, Deserialize)]
struct MetadataTarget {
    kind: Vec<String>,
    name: String,
    src_path: PathBuf,
}

/// Resolves library metadata using `CARGO` env var or `"cargo"`.
pub fn resolve_cargo_lib(manifest_path: &Path) -> Result<CargoLibInfo, CargoMetaError> {
    let bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    resolve_cargo_lib_with(&bin, manifest_path)
}

/// Resolves library metadata using an explicit `cargo_bin` executable.
pub fn resolve_cargo_lib_with(
    cargo_bin: &OsStr,
    manifest_path: &Path,
) -> Result<CargoLibInfo, CargoMetaError> {
    if !manifest_path.is_file() {
        return Err(CargoMetaError::MissingManifest(manifest_path.to_path_buf()));
    }
    let output = Command::new(cargo_bin)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(manifest_path)
        .output()?;

    if !output.status.success() {
        if output.status.code().is_none() {
            return Err(CargoMetaError::Protocol(
                "cargo metadata terminated by signal".to_owned(),
            ));
        }
        return Err(CargoMetaError::InvalidManifest {
            manifest_path: manifest_path.to_path_buf(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|e| CargoMetaError::Protocol(format!("non-UTF-8 stdout: {e}")))?;
    parse_cargo_metadata_json(stdout, manifest_path)
}

/// Parses `cargo metadata --format-version 1 --no-deps` JSON output against `manifest_path`.
pub fn parse_cargo_metadata_json(
    json: &str,
    manifest_path: &Path,
) -> Result<CargoLibInfo, CargoMetaError> {
    let parsed: MetadataOutput = serde_json::from_str(json)
        .map_err(|e| CargoMetaError::Protocol(format!("invalid JSON from cargo metadata: {e}")))?;

    let target_norm = normalize_path_for_match(manifest_path);
    let pkg = parsed
        .packages
        .into_iter()
        .find(|p| normalize_path_for_match(&p.manifest_path) == target_norm)
        .ok_or_else(|| CargoMetaError::VirtualWorkspace(manifest_path.to_path_buf()))?;

    let lib_target = pkg
        .targets
        .into_iter()
        .find(|t| t.kind.iter().any(|k| k == "lib" || k == "rlib"))
        .ok_or_else(|| CargoMetaError::NoLibraryTarget(manifest_path.to_path_buf()))?;

    Ok(CargoLibInfo {
        package_name: pkg.name,
        lib_name: lib_target.name.replace('-', "_"),
        lib_src_path: lib_target.src_path,
        manifest_path: pkg.manifest_path,
    })
}

fn normalize_path_for_match(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let root = PathBuf::from("/Volumes/Storage/private/lean-rust-bridge-tmp");
            fs::create_dir_all(&root).unwrap();
            let dir = root.join(format!(
                "p1-1-meta-{name}-{}-{}",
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
    fn parses_standard_hyphenated_custom_rlib_and_rejects_non_lib_or_virtual() {
        let fixture = r#"{
  "packages": [
    {
      "name": "my-crate",
      "manifest_path": "/repo/Cargo.toml",
      "targets": [
        { "kind": ["bin"], "name": "my-crate", "src_path": "/repo/src/main.rs" },
        { "kind": ["cdylib", "rlib"], "name": "custom_lib_name", "src_path": "/repo/src/lib.rs" }
      ]
    }
  ]
}"#;
        let info = parse_cargo_metadata_json(fixture, Path::new("/repo/./Cargo.toml")).unwrap();
        assert_eq!(info.package_name, "my-crate");
        assert_eq!(info.lib_name, "custom_lib_name");

        let hyphen = r#"{
  "packages": [
    {
      "name": "my-crate",
      "manifest_path": "/repo/Cargo.toml",
      "targets": [
        { "kind": ["lib"], "name": "my-crate", "src_path": "/repo/src/lib.rs" }
      ]
    }
  ]
}"#;
        let hinfo = parse_cargo_metadata_json(hyphen, Path::new("/repo/Cargo.toml")).unwrap();
        assert_eq!(hinfo.lib_name, "my_crate");

        // Virtual workspace -> Exit 4
        let virt = r#"{
  "packages": [
    {
      "name": "member-a",
      "manifest_path": "/repo/crates/a/Cargo.toml",
      "targets": [{ "kind": ["lib"], "name": "member-a", "src_path": "/repo/crates/a/src/lib.rs" }]
    }
  ]
}"#;
        let verr = parse_cargo_metadata_json(virt, Path::new("/repo/Cargo.toml")).unwrap_err();
        assert_eq!(verr.exit_code(), ExitCode::ConfigOrSyntaxError);
        assert!(matches!(verr, CargoMetaError::VirtualWorkspace(_)));

        for kind in [
            r#"["bin"]"#,
            r#"["cdylib"]"#,
            r#"["staticlib"]"#,
            r#"["proc-macro"]"#,
        ] {
            let non_lib = format!(
                r#"{{"packages":[{{"name":"x","manifest_path":"/repo/Cargo.toml","targets":[{{"kind":{kind},"name":"x","src_path":"/repo/src/lib.rs"}}]}}]}}"#
            );
            let err =
                parse_cargo_metadata_json(&non_lib, Path::new("/repo/Cargo.toml")).unwrap_err();
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
            assert!(matches!(err, CargoMetaError::NoLibraryTarget(_)));
        }

        let bad =
            parse_cargo_metadata_json("{not json", Path::new("/repo/Cargo.toml")).unwrap_err();
        assert_eq!(bad.exit_code(), ExitCode::RuntimeOrIpcError);

        assert_eq!(
            normalize_path_for_match(Path::new("../../nonexistent-workspace/Cargo.toml")),
            PathBuf::from("../../nonexistent-workspace/Cargo.toml")
        );
        assert_eq!(
            normalize_path_for_match(Path::new("/../repo/Cargo.toml")),
            PathBuf::from("/repo/Cargo.toml")
        );
    }

    #[test]
    fn resolves_real_counter_poc_and_classifies_error_exit_codes() {
        let counter_manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/counter-poc/Cargo.toml");
        let info = resolve_cargo_lib(&counter_manifest).unwrap();
        assert_eq!(info.package_name, "counter-poc");
        assert_eq!(info.lib_name, "counter_poc");

        let tmp = TempDir::new("errors");
        let miss = resolve_cargo_lib(&tmp.0.join("Cargo.toml")).unwrap_err();
        assert_eq!(miss.exit_code(), ExitCode::ConfigOrSyntaxError);

        let broken = tmp.0.join("Cargo.toml");
        fs::write(&broken, "not valid toml [[[").unwrap();
        let broken_err = resolve_cargo_lib(&broken).unwrap_err();
        assert_eq!(broken_err.exit_code(), ExitCode::ConfigOrSyntaxError);
        assert!(matches!(broken_err, CargoMetaError::InvalidManifest { .. }));

        let valid_toml = tmp.0.join("OkCargo.toml");
        fs::write(&valid_toml, "[package]\nname=\"x\"\nversion=\"0.1.0\"\n").unwrap();
        let spawn_err =
            resolve_cargo_lib_with(OsStr::new("/nonexistent/cargo-bin-xyz"), &valid_toml)
                .unwrap_err();
        assert_eq!(spawn_err.exit_code(), ExitCode::RuntimeOrIpcError);

        let stub = tmp.0.join("stub-cargo.sh");
        fs::write(&stub, "#!/bin/sh\necho 'not-json'\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bad_out = resolve_cargo_lib_with(stub.as_os_str(), &valid_toml).unwrap_err();
        assert_eq!(bad_out.exit_code(), ExitCode::RuntimeOrIpcError);
    }
}
