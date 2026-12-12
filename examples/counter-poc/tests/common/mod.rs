#![allow(dead_code)]

use counter_poc::{Error, Event, State};
use lean_bridge_runtime::oracle::{OracleClient, OracleConfig};
use lean_bridge_runtime::protocol::{WireResult, WireUnitEnum};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

pub const IR_DIGEST: &str = "phase0-counter-v1";
pub const TMP_ROOT: &str = "/Volumes/Storage/private/lean-rust-bridge-tmp";

static BUILT_BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
static SANDBOX_SEQ: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireState {
    pub count: String,
}

pub type WireCounterResult = WireResult<WireState, WireUnitEnum>;

pub fn to_wire_state(s: &State) -> WireState {
    WireState {
        count: s.count.to_string(),
    }
}

pub fn to_wire_event(e: &Event) -> WireUnitEnum {
    WireUnitEnum {
        tag: match e {
            Event::Inc => "Inc".to_owned(),
            Event::Dec => "Dec".to_owned(),
        },
    }
}

pub fn to_wire_result(r: &Result<State, Error>) -> WireCounterResult {
    match r {
        Ok(s) => WireResult::Ok(to_wire_state(s)),
        Err(Error::Full) => WireResult::Err(WireUnitEnum {
            tag: "Full".to_owned(),
        }),
        Err(Error::Empty) => WireResult::Err(WireUnitEnum {
            tag: "Empty".to_owned(),
        }),
    }
}

pub fn spec_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spec")
}

/// Ensures the Lean `oracle` and `audit` executables are built once without `.lake` races.
pub fn ensure_lean_binaries() -> &'static (PathBuf, PathBuf) {
    BUILT_BINS.get_or_init(|| {
        let env_oracle = std::env::var_os("LEAN_BRIDGE_ORACLE_BIN").map(PathBuf::from);
        let env_audit = std::env::var_os("LEAN_BRIDGE_AUDIT_BIN").map(PathBuf::from);
        if let (Some(o), Some(a)) = (env_oracle, env_audit) {
            return (o, a);
        }

        let spec = spec_dir();
        let oracle_bin = spec.join(".lake/build/bin/oracle");
        let audit_bin = spec.join(".lake/build/bin/audit");

        fs::create_dir_all(TMP_ROOT).expect("create TMP_ROOT");
        let lock_path = PathBuf::from(TMP_ROOT).join("lake-build.lock");
        let _guard = acquire_file_lock(&lock_path);

        let status = Command::new("lake")
            .args(["build", "audit", "oracle"])
            .current_dir(&spec)
            .status()
            .expect("invoke lake build audit oracle");
        assert!(status.success(), "lake build audit oracle failed");
        assert!(
            oracle_bin.exists(),
            "oracle binary missing at {oracle_bin:?}"
        );
        assert!(audit_bin.exists(), "audit binary missing at {audit_bin:?}");

        // Warm first execution of newly linked Mach-O binary serially so concurrent
        // test threads do not contend on macOS first-exec verification.
        let mut warm_cfg = OracleConfig::new(&oracle_bin, "Counter", IR_DIGEST);
        warm_cfg.cwd = Some(spec);
        warm_cfg.timeout = Duration::from_secs(10);
        if let Ok(client) = OracleClient::spawn(warm_cfg) {
            let _ = client.shutdown();
        }
        (oracle_bin, audit_bin)
    })
}

pub fn spawn_counter_oracle() -> OracleClient {
    let (oracle_bin, _) = ensure_lean_binaries();
    let mut cfg = OracleConfig::new(oracle_bin, "Counter", IR_DIGEST);
    cfg.cwd = Some(spec_dir());
    OracleClient::spawn(cfg).expect("spawn real Lean counter oracle")
}

/// Isolated RAII-cleaned copy of `examples/counter-poc/spec/` under `/Volumes/Storage/private/lean-rust-bridge-tmp`.
pub struct TempSpecDir {
    pub path: PathBuf,
}

impl TempSpecDir {
    pub fn new(label: &str) -> Self {
        ensure_lean_binaries();
        fs::create_dir_all(TMP_ROOT).expect("create TMP_ROOT");
        let seq = SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            PathBuf::from(TMP_ROOT).join(format!("audit-{label}-{}-{seq}", std::process::id()));
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir).expect("create TempSpecDir");

        let src = spec_dir();
        for rel in ["Generated", "Models", "Proofs"] {
            copy_dir_all(&src.join(rel), &dir.join(rel)).expect("copy Lean sources");
        }
        for file in ["lakefile.toml", "lean-toolchain", "lake-manifest.json"] {
            fs::copy(src.join(file), dir.join(file)).expect("copy Lake config");
        }
        let build_dst = dir.join(".lake/build");
        fs::create_dir_all(&build_dst).expect("create .lake/build");
        copy_dir_all(&src.join(".lake/build/lib"), &build_dst.join("lib"))
            .expect("copy .lake/build/lib");
        copy_dir_all(&src.join(".lake/build/ir"), &build_dst.join("ir"))
            .expect("copy .lake/build/ir");

        Self { path: dir }
    }
}

impl Drop for TempSpecDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct FileLockGuard {
    path: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_file_lock(path: &Path) -> FileLockGuard {
    for _ in 0..600 {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(_) => {
                return FileLockGuard {
                    path: path.to_path_buf(),
                };
            }
            Err(_) => {
                if let Ok(meta) = fs::metadata(path) {
                    if let Ok(modified) = meta.modified() {
                        if modified.elapsed().unwrap_or_default() > Duration::from_secs(120) {
                            let _ = fs::remove_file(path);
                            continue;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    panic!("timed out waiting for lake build lock at {path:?}");
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}
