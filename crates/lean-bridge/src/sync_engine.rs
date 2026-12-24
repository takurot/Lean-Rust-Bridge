//! Deterministic file synchronization engine shared across Lean and Rust generators.

use crate::ir::normalize_source_rel_path;
use lean_bridge_runtime::oracle::ExitCode;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

const MARKER_SCAN_LIMIT: usize = 256;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Managed-file comment marker flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MarkerKind {
    Lean,
    Rust,
}

impl MarkerKind {
    /// Returns the comment marker prefix expected at byte 0 of managed files.
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Lean => "-- @lean-bridge:managed",
            Self::Rust => "// @lean-bridge:managed",
        }
    }

    /// Formats line 1 of a generated file with schema version and IR digest.
    pub fn format_header(self, schema_version: u32, ir_digest: &str) -> String {
        format!(
            "{} DO NOT EDIT (schema_version={schema_version}, ir_digest={ir_digest})\n",
            self.prefix()
        )
    }
}

/// Checks byte-level marker prefix with a strict token boundary (space, LF, CR, or EOF).
pub fn has_managed_marker_prefix(bytes: &[u8], kind: MarkerKind) -> bool {
    let prefix = kind.prefix().as_bytes();
    if !bytes.starts_with(prefix) {
        return false;
    }
    matches!(bytes.get(prefix.len()), None | Some(b' ' | b'\n' | b'\r'))
}

/// A tool-owned file managed by `sync` / `gen-tests`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedFile {
    pub content: Vec<u8>,
    pub marker_kind: MarkerKind,
}

/// A user-owned starter file created exclusively on first sync when missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldFile {
    pub content: Vec<u8>,
}

/// Directory monitored for orphaned/extra files bearing a managed marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedDirScan {
    pub rel_dir: String,
    pub marker_kind: MarkerKind,
}

/// Complete deterministic sync input plan rooted at `base_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    pub base_dir: PathBuf,
    pub managed_files: BTreeMap<String, ManagedFile>,
    pub scaffold_files: BTreeMap<String, ScaffoldFile>,
    pub managed_dirs: Vec<ManagedDirScan>,
}

/// Deterministic outcome summary of a `sync` or `sync --check` pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncReport {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    pub missing_managed: Vec<String>,
    pub scaffolds_created: Vec<String>,
    pub scaffolds_existing: Vec<String>,
    pub missing_scaffolds: Vec<String>,
    pub extra_managed: Vec<String>,
    pub diffs: BTreeMap<String, String>,
}

impl SyncReport {
    /// Returns `true` if `sync --check` detected missing, drifted, or extra managed files.
    pub fn has_drift(&self) -> bool {
        !self.missing_managed.is_empty()
            || !self.updated.is_empty()
            || !self.missing_scaffolds.is_empty()
            || !self.extra_managed.is_empty()
    }

    /// Formats a deterministic human-readable report suitable for CLI stdout/stderr.
    pub fn format_summary(&self, check_mode: bool) -> String {
        let mut out = String::new();
        if check_mode {
            if self.has_drift() {
                out.push_str("Drift detected:\n");
            } else {
                out.push_str("In sync (check passed).\n");
            }
        } else {
            out.push_str("Synchronization complete:\n");
        }

        append_list(&mut out, "  created", &self.created);
        append_list(&mut out, "  updated", &self.updated);
        append_list(&mut out, "  unchanged", &self.unchanged);
        append_list(&mut out, "  missing_managed", &self.missing_managed);
        append_list(&mut out, "  scaffolds_created", &self.scaffolds_created);
        append_list(&mut out, "  scaffolds_existing", &self.scaffolds_existing);
        append_list(&mut out, "  missing_scaffolds", &self.missing_scaffolds);
        if !self.extra_managed.is_empty() {
            append_list(&mut out, "  extra_managed", &self.extra_managed);
            out.push_str(
                "Hint: remove unused generated files manually (automatic deletion is disabled):\n",
            );
            for path in &self.extra_managed {
                let _ = writeln!(out, "  rm {path}");
            }
        }
        for (path, diff) in &self.diffs {
            let _ = writeln!(out, "\nDiff ({path}):\n{diff}");
        }
        out
    }
}

fn append_list(out: &mut String, label: &str, items: &[String]) {
    if !items.is_empty() {
        let _ = writeln!(out, "{label}: {}", items.join(", "));
    }
}

/// Errors returned by `execute_sync`.
#[derive(Debug, Error)]
pub enum SyncEngineError {
    #[error("invalid sync plan for '{path}': {reason}")]
    InvalidPlan { path: String, reason: String },
    #[error("unmanaged collision at '{path}': {reason}")]
    UnmanagedCollision { path: String, reason: String },
    #[error("generated output drift detected:\n{}", .report.format_summary(true))]
    Drift { report: Box<SyncReport> },
    #[error("I/O failure while syncing '{path}': {reason} (already written: {written_paths:?})")]
    Io {
        path: String,
        reason: String,
        written_paths: Vec<String>,
    },
}

impl SyncEngineError {
    /// Maps drift to `Exit 1`, plan/collision violations to `Exit 4`, and I/O errors to `Exit 6`.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Drift { .. } => ExitCode::Drift,
            Self::InvalidPlan { .. } | Self::UnmanagedCollision { .. } => {
                ExitCode::ConfigOrSyntaxError
            }
            Self::Io { .. } => ExitCode::RuntimeOrIpcError,
        }
    }
}

struct NormalizedPlan {
    managed_files: BTreeMap<String, ManagedFile>,
    scaffold_files: BTreeMap<String, ScaffoldFile>,
    managed_dirs: Vec<ManagedDirScan>,
}

/// Executes deterministic verification (`check_mode = true`) or atomic file sync (`check_mode = false`).
pub fn execute_sync(plan: &SyncPlan, check_mode: bool) -> Result<SyncReport, SyncEngineError> {
    execute_sync_ignoring(plan, check_mode, &BTreeSet::new())
}

pub(crate) fn execute_sync_ignoring(
    plan: &SyncPlan,
    check_mode: bool,
    known_other_paths: &BTreeSet<String>,
) -> Result<SyncReport, SyncEngineError> {
    let base_meta = fs::metadata(&plan.base_dir).map_err(|e| SyncEngineError::Io {
        path: ".".to_owned(),
        reason: format!("failed to access base directory: {e}"),
        written_paths: Vec::new(),
    })?;
    if !base_meta.is_dir() {
        return Err(SyncEngineError::InvalidPlan {
            path: ".".to_owned(),
            reason: "sync base_dir is not a directory".to_owned(),
        });
    }

    let norm = normalize_and_validate_plan(plan)?;
    preflight_check_plan(&plan.base_dir, &norm)?;

    let mut report = SyncReport::default();

    for (rel_path, expected) in &norm.managed_files {
        let abs_path = join_rel(&plan.base_dir, rel_path);
        match fs::read(&abs_path) {
            Ok(existing) => {
                if existing == expected.content {
                    report.unchanged.push(rel_path.clone());
                } else {
                    let diff = render_diff(rel_path, &existing, &expected.content);
                    report.updated.push(rel_path.clone());
                    report.diffs.insert(rel_path.clone(), diff);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if check_mode {
                    report.missing_managed.push(rel_path.clone());
                } else {
                    report.created.push(rel_path.clone());
                }
            }
            Err(e) => {
                return Err(SyncEngineError::Io {
                    path: rel_path.clone(),
                    reason: e.to_string(),
                    written_paths: Vec::new(),
                });
            }
        }
    }

    for rel_path in norm.scaffold_files.keys() {
        let abs_path = join_rel(&plan.base_dir, rel_path);
        match fs::symlink_metadata(&abs_path) {
            Ok(_) => report.scaffolds_existing.push(rel_path.clone()),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if check_mode {
                    report.missing_scaffolds.push(rel_path.clone());
                }
            }
            Err(e) => {
                return Err(SyncEngineError::Io {
                    path: rel_path.clone(),
                    reason: e.to_string(),
                    written_paths: Vec::new(),
                });
            }
        }
    }

    let mut extra_set = BTreeSet::new();
    for scan in &norm.managed_dirs {
        collect_extra_managed(
            &plan.base_dir,
            scan,
            &norm.managed_files,
            known_other_paths,
            &mut extra_set,
        )?;
    }
    report.extra_managed = extra_set.into_iter().collect();

    if check_mode {
        if report.has_drift() {
            return Err(SyncEngineError::Drift {
                report: Box::new(report),
            });
        }
        return Ok(report);
    }

    let mut written_paths = Vec::new();
    let files_to_write: Vec<String> = report
        .created
        .iter()
        .chain(report.updated.iter())
        .cloned()
        .collect();

    for rel_path in files_to_write {
        let expected = &norm.managed_files[&rel_path];
        let abs_path = join_rel(&plan.base_dir, &rel_path);
        if let Some(parent) = abs_path.parent() {
            fs::create_dir_all(parent).map_err(|e| SyncEngineError::Io {
                path: rel_path.clone(),
                reason: format!("failed to create parent directory: {e}"),
                written_paths: written_paths.clone(),
            })?;
        }
        atomic_replace_file(&abs_path, &expected.content).map_err(|e| SyncEngineError::Io {
            path: rel_path.clone(),
            reason: e.to_string(),
            written_paths: written_paths.clone(),
        })?;
        written_paths.push(rel_path);
    }

    for (rel_path, scaffold) in &norm.scaffold_files {
        let abs_path = join_rel(&plan.base_dir, rel_path);
        match fs::symlink_metadata(&abs_path) {
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(SyncEngineError::Io {
                    path: rel_path.clone(),
                    reason: e.to_string(),
                    written_paths,
                });
            }
        }
        if let Some(parent) = abs_path.parent() {
            fs::create_dir_all(parent).map_err(|e| SyncEngineError::Io {
                path: rel_path.clone(),
                reason: format!("failed to create parent directory: {e}"),
                written_paths: written_paths.clone(),
            })?;
        }
        create_exclusive_file(&abs_path, &scaffold.content).map_err(|e| SyncEngineError::Io {
            path: rel_path.clone(),
            reason: e.to_string(),
            written_paths: written_paths.clone(),
        })?;
        written_paths.push(rel_path.clone());
        report.scaffolds_created.push(rel_path.clone());
    }

    Ok(report)
}

fn normalize_sync_dir_path(raw: &str) -> Result<String, String> {
    if raw.trim() == "." {
        return Ok(".".to_owned());
    }
    normalize_source_rel_path(raw)
}

fn normalize_and_validate_plan(plan: &SyncPlan) -> Result<NormalizedPlan, SyncEngineError> {
    let mut managed_files = BTreeMap::new();
    let mut scaffold_files = BTreeMap::new();
    let mut all_file_paths = BTreeSet::new();

    for (raw_path, file) in &plan.managed_files {
        let norm_path =
            normalize_source_rel_path(raw_path).map_err(|reason| SyncEngineError::InvalidPlan {
                path: raw_path.clone(),
                reason,
            })?;
        if !has_managed_marker_prefix(&file.content, file.marker_kind) {
            return Err(SyncEngineError::InvalidPlan {
                path: norm_path,
                reason: "managed file content must start with a valid @lean-bridge:managed header"
                    .to_owned(),
            });
        }
        if !all_file_paths.insert(norm_path.clone()) || managed_files.contains_key(&norm_path) {
            return Err(SyncEngineError::InvalidPlan {
                path: norm_path,
                reason: "duplicate normalized path in sync plan".to_owned(),
            });
        }
        managed_files.insert(norm_path, file.clone());
    }

    for (raw_path, scaffold) in &plan.scaffold_files {
        let norm_path =
            normalize_source_rel_path(raw_path).map_err(|reason| SyncEngineError::InvalidPlan {
                path: raw_path.clone(),
                reason,
            })?;
        if !all_file_paths.insert(norm_path.clone()) || scaffold_files.contains_key(&norm_path) {
            return Err(SyncEngineError::InvalidPlan {
                path: norm_path,
                reason: "duplicate normalized path across managed/scaffold files".to_owned(),
            });
        }
        scaffold_files.insert(norm_path, scaffold.clone());
    }

    // Reject path-prefix collisions where one planned file is an ancestor dir of another.
    let paths: Vec<&String> = all_file_paths.iter().collect();
    for pair in paths.windows(2) {
        let prefix = format!("{}/", pair[0]);
        if pair[1].starts_with(&prefix) {
            return Err(SyncEngineError::InvalidPlan {
                path: pair[0].clone(),
                reason: format!("file path conflicts with nested path '{}'", pair[1]),
            });
        }
    }

    let mut managed_dirs = Vec::with_capacity(plan.managed_dirs.len());
    for scan in &plan.managed_dirs {
        let rel_dir = normalize_sync_dir_path(&scan.rel_dir).map_err(|reason| {
            SyncEngineError::InvalidPlan {
                path: scan.rel_dir.clone(),
                reason,
            }
        })?;
        if all_file_paths.contains(&rel_dir) {
            return Err(SyncEngineError::InvalidPlan {
                path: rel_dir,
                reason: "managed directory conflicts with a planned file path".to_owned(),
            });
        }
        managed_dirs.push(ManagedDirScan {
            rel_dir,
            marker_kind: scan.marker_kind,
        });
    }

    Ok(NormalizedPlan {
        managed_files,
        scaffold_files,
        managed_dirs,
    })
}

fn preflight_check_plan(base_dir: &Path, norm: &NormalizedPlan) -> Result<(), SyncEngineError> {
    for (rel_path, file) in &norm.managed_files {
        preflight_check_path(base_dir, rel_path, Some(file.marker_kind), false)?;
    }
    for rel_path in norm.scaffold_files.keys() {
        preflight_check_path(base_dir, rel_path, None, false)?;
    }
    for scan in &norm.managed_dirs {
        if scan.rel_dir != "." {
            preflight_check_path(base_dir, &scan.rel_dir, None, true)?;
        }
    }
    Ok(())
}

fn preflight_check_path(
    base_dir: &Path,
    rel_path: &str,
    managed_marker: Option<MarkerKind>,
    expect_leaf_dir: bool,
) -> Result<(), SyncEngineError> {
    let segs: Vec<&str> = rel_path.split('/').collect();
    let mut cur = base_dir.to_path_buf();

    for (idx, seg) in segs.iter().enumerate() {
        cur.push(seg);
        let is_last = idx + 1 == segs.len();
        let meta = match fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(SyncEngineError::Io {
                    path: rel_path.to_owned(),
                    reason: e.to_string(),
                    written_paths: Vec::new(),
                });
            }
        };

        if meta.file_type().is_symlink() {
            return Err(SyncEngineError::UnmanagedCollision {
                path: rel_path.to_owned(),
                reason: format!(
                    "symlink encountered along path component '{}'",
                    segs[..=idx].join("/")
                ),
            });
        }

        if !is_last || expect_leaf_dir {
            if !meta.is_dir() {
                return Err(SyncEngineError::UnmanagedCollision {
                    path: rel_path.to_owned(),
                    reason: format!(
                        "expected directory at '{}', found non-directory",
                        segs[..=idx].join("/")
                    ),
                });
            }
            continue;
        }

        if !meta.is_file() {
            return Err(SyncEngineError::UnmanagedCollision {
                path: rel_path.to_owned(),
                reason: format!("expected regular file at '{rel_path}', found non-file"),
            });
        }

        if let Some(kind) = managed_marker {
            let prefix = read_prefix_bytes(&cur).map_err(|e| SyncEngineError::Io {
                path: rel_path.to_owned(),
                reason: e.to_string(),
                written_paths: Vec::new(),
            })?;
            if !has_managed_marker_prefix(&prefix, kind) {
                return Err(SyncEngineError::UnmanagedCollision {
                    path: rel_path.to_owned(),
                    reason: format!(
                        "existing file lacks required managed header `{}`",
                        kind.prefix()
                    ),
                });
            }
        }
    }

    Ok(())
}

fn read_prefix_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; MARKER_SCAN_LIMIT];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn collect_extra_managed(
    base_dir: &Path,
    scan: &ManagedDirScan,
    managed_files: &BTreeMap<String, ManagedFile>,
    known_other_paths: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) -> Result<(), SyncEngineError> {
    let abs_dir = if scan.rel_dir == "." {
        base_dir.to_path_buf()
    } else {
        join_rel(base_dir, &scan.rel_dir)
    };
    let prefix = if scan.rel_dir == "." {
        String::new()
    } else {
        scan.rel_dir.clone()
    };
    scan_dir_recursive(
        &abs_dir,
        &prefix,
        scan.marker_kind,
        managed_files,
        known_other_paths,
        out,
    )
}

fn scan_dir_recursive(
    abs_dir: &Path,
    rel_prefix: &str,
    marker_kind: MarkerKind,
    managed_files: &BTreeMap<String, ManagedFile>,
    known_other_paths: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) -> Result<(), SyncEngineError> {
    let entries = match fs::read_dir(abs_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(SyncEngineError::Io {
                path: if rel_prefix.is_empty() {
                    ".".to_owned()
                } else {
                    rel_prefix.to_owned()
                },
                reason: e.to_string(),
                written_paths: Vec::new(),
            });
        }
    };

    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| SyncEngineError::Io {
            path: rel_prefix.to_owned(),
            reason: e.to_string(),
            written_paths: Vec::new(),
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        children.push((name, entry.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, child_abs) in children {
        let child_rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if known_other_paths.contains(&child_rel) {
            continue;
        }
        let meta = fs::symlink_metadata(&child_abs).map_err(|e| SyncEngineError::Io {
            path: child_rel.clone(),
            reason: e.to_string(),
            written_paths: Vec::new(),
        })?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            scan_dir_recursive(
                &child_abs,
                &child_rel,
                marker_kind,
                managed_files,
                known_other_paths,
                out,
            )?;
        } else if meta.is_file() && !managed_files.contains_key(&child_rel) {
            let prefix = read_prefix_bytes(&child_abs).map_err(|e| SyncEngineError::Io {
                path: child_rel.clone(),
                reason: e.to_string(),
                written_paths: Vec::new(),
            })?;
            if has_managed_marker_prefix(&prefix, marker_kind) {
                out.insert(child_rel);
            }
        }
    }

    Ok(())
}

pub(crate) fn atomic_replace_file(target: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".lean-bridge.tmp.{}.{seq}", std::process::id()));
    create_exclusive_file(&tmp_path, content)?;
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn create_exclusive_file(target: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    if let Err(err) = file.write_all(content).and_then(|()| {
        file.flush()?;
        file.sync_data()
    }) {
        drop(file);
        let _ = fs::remove_file(target);
        return Err(err);
    }
    Ok(())
}

fn join_rel(base_dir: &Path, rel: &str) -> PathBuf {
    let mut out = base_dir.to_path_buf();
    for seg in rel.split('/') {
        out.push(seg);
    }
    out
}

fn render_diff(rel_path: &str, existing: &[u8], expected: &[u8]) -> String {
    let existing_lossy = String::from_utf8_lossy(existing);
    let expected_lossy = String::from_utf8_lossy(expected);
    let old_lines: Vec<&str> = existing_lossy.split('\n').collect();
    let new_lines: Vec<&str> = expected_lossy.split('\n').collect();

    let mut out = String::new();
    let _ = writeln!(out, "--- existing/{rel_path}");
    let _ = writeln!(out, "+++ generated/{rel_path}");

    let max_len = old_lines.len().max(new_lines.len());
    let mut emitted_line_diff = false;
    for idx in 0..max_len {
        let old = old_lines.get(idx).copied();
        let new = new_lines.get(idx).copied();
        if old != new {
            emitted_line_diff = true;
            if let Some(line) = old {
                let _ = writeln!(out, "-{}: {}", idx + 1, line.trim_end_matches('\r'));
            }
            if let Some(line) = new {
                let _ = writeln!(out, "+{}: {}", idx + 1, line.trim_end_matches('\r'));
            }
        }
    }

    let crlf_diff = existing.contains(&b'\r') != expected.contains(&b'\r');
    let trailing_nl_diff = existing.ends_with(b"\n") != expected.ends_with(b"\n");
    let invalid_utf8 = std::str::from_utf8(existing).is_err();
    if !emitted_line_diff || crlf_diff || trailing_nl_diff || invalid_utf8 {
        out.push_str(
            "! [raw byte difference: CRLF/LF line endings, trailing newline, or non-UTF-8 bytes]\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lean_bridge_runtime::test_support::TestTempDir;
    use std::time::{Duration, SystemTime};

    fn lean_managed(body: &str) -> ManagedFile {
        let header = MarkerKind::Lean.format_header(1, &"a".repeat(64));
        ManagedFile {
            content: format!("{header}{body}").into_bytes(),
            marker_kind: MarkerKind::Lean,
        }
    }

    fn sample_plan(base: &Path) -> SyncPlan {
        let mut managed_files = BTreeMap::new();
        managed_files.insert(
            "spec/Generated/Counter.lean".to_owned(),
            lean_managed("namespace Spec\nend Spec\n"),
        );
        let mut scaffold_files = BTreeMap::new();
        scaffold_files.insert(
            "spec/Models/Counter.lean".to_owned(),
            ScaffoldFile {
                content: b"-- user scaffold\ndef initial := 0\n".to_vec(),
            },
        );
        SyncPlan {
            base_dir: base.to_path_buf(),
            managed_files,
            scaffold_files,
            managed_dirs: vec![ManagedDirScan {
                rel_dir: "spec/Generated".to_owned(),
                marker_kind: MarkerKind::Lean,
            }],
        }
    }

    #[test]
    fn marker_prefix_checks_token_boundaries_and_non_utf8_bytes() {
        assert!(has_managed_marker_prefix(
            b"-- @lean-bridge:managed DO NOT EDIT\n",
            MarkerKind::Lean
        ));
        assert!(has_managed_marker_prefix(
            b"-- @lean-bridge:managed",
            MarkerKind::Lean
        ));
        assert!(has_managed_marker_prefix(
            b"// @lean-bridge:managed\r\n",
            MarkerKind::Rust
        ));
        assert!(!has_managed_marker_prefix(
            b"-- @lean-bridge:managed_custom\n",
            MarkerKind::Lean
        ));
        assert!(!has_managed_marker_prefix(
            &[0xFF, 0xFE, 0x00],
            MarkerKind::Lean
        ));
    }

    #[test]
    fn creates_preserves_mtime_detects_drift_and_leaves_scaffolds_and_extras() {
        let tmp = TestTempDir::new("p1-3-sync-eng-happy");
        let plan = sample_plan(tmp.path());

        // Missing managed dir in --check -> Drift (Exit 1), does NOT create dirs or exit 6.
        let missing_err = execute_sync(&plan, true).unwrap_err();
        assert_eq!(missing_err.exit_code(), ExitCode::Drift);
        assert!(!tmp.path().join("spec").exists());

        // First sync creates managed + scaffold.
        let first = execute_sync(&plan, false).unwrap();
        assert_eq!(first.created, vec!["spec/Generated/Counter.lean"]);
        assert_eq!(first.scaffolds_created, vec!["spec/Models/Counter.lean"]);
        assert!(first
            .format_summary(false)
            .contains("Synchronization complete"));

        // Second sync check -> Exit 0.
        let chk = execute_sync(&plan, true).unwrap();
        assert!(!chk.has_drift());

        // Backdate mtime and verify unchanged sync skips rewrite (mtime preserved).
        let gen_path = tmp.path().join("spec/Generated/Counter.lean");
        let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        OpenOptions::new()
            .write(true)
            .open(&gen_path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let before_mtime = fs::metadata(&gen_path).unwrap().modified().unwrap();

        let second = execute_sync(&plan, false).unwrap();
        assert_eq!(second.unchanged, vec!["spec/Generated/Counter.lean"]);
        let after_mtime = fs::metadata(&gen_path).unwrap().modified().unwrap();
        assert_eq!(before_mtime, after_mtime);

        // Edit user scaffold; neither sync nor sync --check touches it.
        let model_path = tmp.path().join("spec/Models/Counter.lean");
        fs::write(&model_path, "-- user customized\n").unwrap();
        assert!(execute_sync(&plan, true).is_ok());
        execute_sync(&plan, false).unwrap();
        assert_eq!(
            fs::read_to_string(&model_path).unwrap(),
            "-- user customized\n"
        );

        // CRLF drift only -> Drift with non-empty raw byte diff notice, repaired on sync.
        let crlf_bytes = fs::read_to_string(&gen_path).unwrap().replace('\n', "\r\n");
        fs::write(&gen_path, crlf_bytes).unwrap();
        let crlf_err = execute_sync(&plan, true).unwrap_err();
        assert_eq!(crlf_err.exit_code(), ExitCode::Drift);
        assert!(crlf_err.to_string().contains("raw byte difference"));
        execute_sync(&plan, false).unwrap();

        // Non-UTF-8 corruption after managed marker -> Drift (not UTF-8 crash) & repaired on sync.
        let mut corrupt = MarkerKind::Lean
            .format_header(1, &"a".repeat(64))
            .into_bytes();
        corrupt.extend_from_slice(&[0xFF, 0xFE, b'\n']);
        fs::write(&gen_path, corrupt).unwrap();
        let corrupt_err = execute_sync(&plan, true).unwrap_err();
        assert_eq!(corrupt_err.exit_code(), ExitCode::Drift);
        execute_sync(&plan, false).unwrap();

        // Extra managed file -> Exit 1 on --check, never auto-deleted on sync (hint emitted).
        let extra_path = tmp.path().join("spec/Generated/nested/Stale.lean");
        fs::create_dir_all(extra_path.parent().unwrap()).unwrap();
        fs::write(
            &extra_path,
            lean_managed("namespace Old\nend Old\n").content,
        )
        .unwrap();
        let extra_err = execute_sync(&plan, true).unwrap_err();
        assert_eq!(extra_err.exit_code(), ExitCode::Drift);
        let synced_with_extra = execute_sync(&plan, false).unwrap();
        assert_eq!(
            synced_with_extra.extra_managed,
            vec!["spec/Generated/nested/Stale.lean"]
        );
        assert!(extra_path.exists());
        assert!(synced_with_extra
            .format_summary(false)
            .contains("rm spec/Generated/nested/Stale.lean"));
    }

    #[test]
    fn aborts_with_exit_4_on_unmanaged_collisions_binary_files_and_symlinks() {
        let tmp = TestTempDir::new("p1-3-sync-eng-collisions");
        let plan = sample_plan(tmp.path());

        // Unmanaged regular file (including fake @lean-bridge:managed_custom and binary bytes).
        let target = tmp.path().join("spec/Generated/Counter.lean");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        for bad_bytes in [
            b"-- manual file\n".as_slice(),
            b"-- @lean-bridge:managed_custom\n".as_slice(),
            &[0xFF, 0xFE, 0x00, 0x01],
        ] {
            fs::write(&target, bad_bytes).unwrap();
            let err_check = execute_sync(&plan, true).unwrap_err();
            assert_eq!(err_check.exit_code(), ExitCode::ConfigOrSyntaxError);
            let err_sync = execute_sync(&plan, false).unwrap_err();
            assert_eq!(err_sync.exit_code(), ExitCode::ConfigOrSyntaxError);
            // Must not create scaffold when pre-flight aborts.
            assert!(!tmp.path().join("spec/Models/Counter.lean").exists());
        }

        // Duplicate normalized paths across plan -> InvalidPlan (Exit 4).
        let mut dup_plan = sample_plan(tmp.path());
        dup_plan.managed_files.insert(
            "./spec/Generated/Counter.lean".to_owned(),
            lean_managed("namespace Spec\nend Spec\n"),
        );
        assert_eq!(
            execute_sync(&dup_plan, false).unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = TestTempDir::new("p1-3-sync-eng-outside");
            let sym_ws = TestTempDir::new("p1-3-sync-eng-sym-dir");
            fs::create_dir_all(sym_ws.path().join("spec")).unwrap();
            symlink(outside.path(), sym_ws.path().join("spec/Generated")).unwrap();

            let sym_plan = sample_plan(sym_ws.path());
            for check_mode in [true, false] {
                let err = execute_sync(&sym_plan, check_mode).unwrap_err();
                assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
            }
            assert!(!outside.path().join("Counter.lean").exists());
        }
    }

    #[test]
    fn rejects_invalid_plan_variants_non_dir_and_handles_root_scan_and_missing_scaffold() {
        let tmp = TestTempDir::new("p1-3-sync-eng-invalid-plans");
        let file_base = tmp.path().join("not-a-dir");
        fs::write(&file_base, b"x").unwrap();

        let mut bad_base_plan = sample_plan(&file_base);
        assert_eq!(
            execute_sync(&bad_base_plan, true).unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );
        bad_base_plan.base_dir = tmp.path().join("missing-dir");
        assert_eq!(
            execute_sync(&bad_base_plan, true).unwrap_err().exit_code(),
            ExitCode::RuntimeOrIpcError
        );

        // ManagedFile without valid marker -> InvalidPlan
        let mut missing_marker = sample_plan(tmp.path());
        missing_marker.managed_files.insert(
            "spec/Generated/Counter.lean".to_owned(),
            ManagedFile {
                content: b"namespace Spec\nend Spec\n".to_vec(),
                marker_kind: MarkerKind::Lean,
            },
        );
        assert_eq!(
            execute_sync(&missing_marker, false)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        // Cross-set collision between managed_files and scaffold_files -> InvalidPlan
        let mut cross_dup = sample_plan(tmp.path());
        cross_dup.scaffold_files.insert(
            "spec/Generated/Counter.lean".to_owned(),
            ScaffoldFile {
                content: b"-- dup\n".to_vec(),
            },
        );
        assert_eq!(
            execute_sync(&cross_dup, false).unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        // Path prefix conflict (`spec/Generated` file vs `spec/Generated/Counter.lean`) -> InvalidPlan
        let mut prefix_conflict = sample_plan(tmp.path());
        prefix_conflict
            .managed_files
            .insert("spec/Generated".to_owned(), lean_managed("-- conflict\n"));
        assert_eq!(
            execute_sync(&prefix_conflict, false)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        // `managed_dirs` colliding with planned file -> InvalidPlan
        let mut dir_conflict = sample_plan(tmp.path());
        dir_conflict.managed_dirs.push(ManagedDirScan {
            rel_dir: "spec/Models/Counter.lean".to_owned(),
            marker_kind: MarkerKind::Lean,
        });
        assert_eq!(
            execute_sync(&dir_conflict, false).unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        // Intermediate dir replaced by regular file -> UnmanagedCollision (Exit 4)
        let ws_file = TestTempDir::new("p1-3-sync-eng-inter-file");
        fs::create_dir_all(ws_file.path().join("spec")).unwrap();
        fs::write(ws_file.path().join("spec/Generated"), b"not a dir").unwrap();
        assert_eq!(
            execute_sync(&sample_plan(ws_file.path()), true)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        // Directory where regular file is expected -> UnmanagedCollision (Exit 4)
        let ws_dir = TestTempDir::new("p1-3-sync-eng-leaf-dir");
        fs::create_dir_all(ws_dir.path().join("spec/Generated/Counter.lean")).unwrap();
        assert_eq!(
            execute_sync(&sample_plan(ws_dir.path()), true)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        // Root `"."` managed dir scan skips symlinks, detects line-content diff + missing scaffold in --check
        let ws_root = TestTempDir::new("p1-3-sync-eng-root-scan");
        let mut root_plan = sample_plan(ws_root.path());
        root_plan.managed_dirs = vec![ManagedDirScan {
            rel_dir: ".".to_owned(),
            marker_kind: MarkerKind::Lean,
        }];
        execute_sync(&root_plan, false).unwrap();
        fs::remove_file(ws_root.path().join("spec/Models/Counter.lean")).unwrap();
        let gen_file = ws_root.path().join("spec/Generated/Counter.lean");
        let modified = format!(
            "{}\n-- extra line\n",
            fs::read_to_string(&gen_file).unwrap()
        );
        fs::write(&gen_file, modified).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside_extra = TestTempDir::new("p1-3-sync-eng-sym-extra");
            fs::write(
                outside_extra.path().join("Ext.lean"),
                lean_managed("namespace Ext\nend Ext\n").content,
            )
            .unwrap();
            symlink(
                outside_extra.path().join("Ext.lean"),
                ws_root.path().join("Sym.lean"),
            )
            .unwrap();
        }

        let err = execute_sync(&root_plan, true).unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::Drift);
        assert!(err
            .to_string()
            .contains("Diff (spec/Generated/Counter.lean)"));
        assert!(err
            .to_string()
            .contains("missing_scaffolds: spec/Models/Counter.lean"));
    }
}
