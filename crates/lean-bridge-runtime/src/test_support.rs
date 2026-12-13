//! Shared cross-platform test temporary directory utilities (`test-support` feature / tests only).

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Environment variable overriding the root directory for Lean-Rust-Bridge test sandboxes.
pub const TEST_TMPDIR_ENV: &str = "LEAN_BRIDGE_TEST_TMPDIR";

static SEQ: AtomicU64 = AtomicU64::new(1);

/// Resolves the test temporary root directory from an optional env override and fallback base dir.
///
/// Relative paths (from either the override or fallback) are anchored against `cwd` so
/// subprocess tests that change working directories still receive absolute paths.
pub fn resolve_test_tmp_root_with(
    override_val: Option<OsString>,
    fallback_base: PathBuf,
    cwd: &Path,
) -> PathBuf {
    let raw = match override_val {
        Some(v) if !v.is_empty() => match v.to_str() {
            Some(s) if s.trim().is_empty() => fallback_base.join("lean-rust-bridge-tmp"),
            _ => PathBuf::from(v),
        },
        _ => fallback_base.join("lean-rust-bridge-tmp"),
    };
    if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    }
}

/// Resolves the active test temporary root directory using `LEAN_BRIDGE_TEST_TMPDIR` or `std::env::temp_dir()`.
pub fn test_tmp_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_test_tmp_root_with(
        std::env::var_os(TEST_TMPDIR_ENV),
        std::env::temp_dir(),
        &cwd,
    )
}

/// Isolated RAII-cleaned temporary directory created atomically under a test root.
pub struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    /// Creates an isolated directory under [`test_tmp_root()`] using a safe single-component prefix.
    pub fn new(prefix: &str) -> Self {
        Self::new_in(&test_tmp_root(), prefix)
    }

    /// Creates an isolated directory atomically under `root` via `fs::create_dir` and retries on `AlreadyExists`.
    pub fn new_in(root: &Path, prefix: &str) -> Self {
        assert!(
            !prefix.is_empty()
                && prefix != "."
                && prefix != ".."
                && !prefix.contains(['/', '\\', '\0']),
            "invalid test temp dir prefix: {prefix:?}"
        );
        fs::create_dir_all(root).expect("create test temporary root");
        loop {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("{prefix}-{}-{seq}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self { path: dir },
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("failed to create test temporary dir {dir:?}: {e}"),
            }
        }
    }

    /// Returns the path of this temporary sandbox directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_env_override_whitespace_none_and_anchors_relative_paths() {
        let cwd = Path::new("/workspace/project");
        let fallback = PathBuf::from("/system/tmp");

        // Absolute override used directly
        assert_eq!(
            resolve_test_tmp_root_with(
                Some(OsString::from("/custom/tmp-root")),
                fallback.clone(),
                cwd,
            ),
            PathBuf::from("/custom/tmp-root")
        );

        // Relative override anchored to cwd
        assert_eq!(
            resolve_test_tmp_root_with(
                Some(OsString::from("target/test-tmp")),
                fallback.clone(),
                cwd
            ),
            PathBuf::from("/workspace/project/target/test-tmp")
        );

        // Empty and whitespace-only overrides fall back to fallback_base/lean-rust-bridge-tmp
        assert_eq!(
            resolve_test_tmp_root_with(Some(OsString::from("")), fallback.clone(), cwd),
            PathBuf::from("/system/tmp/lean-rust-bridge-tmp")
        );
        assert_eq!(
            resolve_test_tmp_root_with(Some(OsString::from("   \t")), fallback.clone(), cwd),
            PathBuf::from("/system/tmp/lean-rust-bridge-tmp")
        );
        assert_eq!(
            resolve_test_tmp_root_with(None, fallback, cwd),
            PathBuf::from("/system/tmp/lean-rust-bridge-tmp")
        );

        // Relative fallback base is also anchored to cwd
        assert_eq!(
            resolve_test_tmp_root_with(None, PathBuf::from("rel-tmp"), cwd),
            PathBuf::from("/workspace/project/rel-tmp/lean-rust-bridge-tmp")
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw_non_utf8 = OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xFF, 0xFE]);
            assert_eq!(
                resolve_test_tmp_root_with(Some(raw_non_utf8.clone()), PathBuf::from("/sys"), cwd),
                PathBuf::from(raw_non_utf8)
            );
        }
    }

    #[test]
    fn creates_unique_dirs_under_root_and_cleans_up_on_drop_preserving_root() {
        let outer = TestTempDir::new("support-unit");
        let root = outer.path().join("nested-root");

        let sub1_path;
        let sub2_path;
        {
            let d1 = TestTempDir::new_in(&root, "alpha");
            let d2 = TestTempDir::new_in(&root, "alpha");
            sub1_path = d1.path().to_path_buf();
            sub2_path = d2.path().to_path_buf();

            assert_ne!(sub1_path, sub2_path);
            assert!(sub1_path.starts_with(&root));
            assert!(sub2_path.starts_with(&root));
            assert!(sub1_path.is_dir());
            assert!(sub2_path.is_dir());
            fs::write(d1.path().join("file.txt"), b"ok").unwrap();
        }

        assert!(!sub1_path.exists());
        assert!(!sub2_path.exists());
        assert!(root.is_dir());
    }

    #[test]
    fn rejects_unsafe_prefixes() {
        let outer = TestTempDir::new("bad-prefix");
        for bad in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            let res = std::panic::catch_unwind(|| {
                let _ = TestTempDir::new_in(outer.path(), bad);
            });
            assert!(res.is_err(), "expected panic for bad prefix {bad:?}");
        }
    }
}
