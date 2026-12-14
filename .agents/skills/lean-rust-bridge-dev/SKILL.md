---
name: lean-rust-bridge-dev
description: >-
  Runbook and pitfall checklist for developing, testing, and debugging
  Lean-Rust-Bridge across Rust CLI/runtime crates, Lean 4.34.1 models/proofs,
  offline `--locked` E2E sandboxes, and GitHub Actions workflows. Use when
  writing Lean 4 proofs/audit tests, adding E2E tests that modify Rust/Lean
  files in place, copying `examples/counter/`, debugging Stage 1-6 CLI
  pipelines, or editing `.github/workflows/`.
---

# Lean-Rust-Bridge Development Runbook

## 1. Host Resources & Temp Sandboxes
- Run Cargo, Lake, and `cargo llvm-cov` builds **sequentially** on 8 GiB hosts (never overlap two heavy builds).
- Share a `CARGO_TARGET_DIR` (`TestTempDir`) inside each E2E test to avoid rebuilding `proptest`/`serde` repeatedly, and serialize multi-test suites that invoke `lake build` using a `static SERIAL_GUARD: Mutex<()>` (`.lock().unwrap_or_else(|p| p.into_inner())`).
- Pass `LEAN_BRIDGE_TEST_TMPDIR=<fast-tmp-dir>` via the environment when running tests locally on macOS; never hardcode machine-local paths inside checked-in source, tests, or docs.

## 2. 1-Second Filesystem `mtime` Granularity in E2E Tests
- APFS, external drives, or CI filesystems with 1-second `mtime` resolution miss Cargo/Lake incremental rebuilds if a file is modified within the same second as the prior build.
- **Always sleep `1100ms`** (`thread::sleep(Duration::from_millis(1100))`) before:
  - Overwriting `src/*.rs`, `spec/Models/*.lean`, or `spec/Proofs/*.lean` in place inside an existing sandbox.
  - Running `lean-bridge gen-tests` followed by `cargo test` / `verify` (e.g., changing `[generation.ranges]` to `[4, 10]` and restoring `[0, 3]`).

## 3. Offline `--locked` Temp Projects & Reference Copies
- **New temp Cargo crate**: Generate a lockfile before invoking `verify` (`cargo generate-lockfile --offline`) because Stage 4 runs `cargo test --locked --no-run`.
- **Copying `examples/counter/`**:
  1. Exclude `target/`, `spec/.lake/`, and `.DS_Store`.
  2. Rewrite `path = "../../crates/lean-bridge-runtime"` in `Cargo.toml` to the absolute path `repo_root().join("crates/lean-bridge-runtime")`, keeping `Cargo.lock` untouched (valid for `--locked`).
- **Stubbing `VerifyRunner` for Stage 5/6 unit or acceptance tests**:
  - `stage_audit` requires `.lake/build/bin/audit` & `.lake/build/bin/oracle` files on disk AND `AuditReport` JSON with `"schema_version": 1` and `"target"` (not just `AuditSummary`).
  - `stage_rust_build` requires an existing file at the `"executable"` path in `cargo --message-format=json`.

## 4. Lean 4.34.1 (`Lake 5.0.0`) Proofs, Config & Audit Pitfalls
- **Target ID changes**: `lean-bridge init` hardcodes `Counter` in `spec/lakefile.toml` (`Models.Counter`, `Proofs.Counter`, `Generated.Counter`). Whenever `[target].id != "Counter"`, update `spec/lakefile.toml` roots accordingly.
- **Standalone Lean checks without project `lake env`**: Run `lean --stdin` inside a directory with `spec/lean-toolchain` (e.g., `examples/counter/spec/`) and end proofs with `#print axioms step_ok` to confirm only `[propext, Classical.choice, Quot.sound]`.
- **`UInt64` proofs (`A06`)**:
  - Avoid `bv_decide` and `native_decide` (they pull disallowed `Lean.ofReduceBool`).
  - Use `UInt64.lt_iff_toNat_lt` (`.mp` for forward `<`, `.mpr` for backward `<` in `¬ 0 < v`), `UInt64.toNat_add` + `Nat.mod_eq_of_lt`, `UInt64.toNat_sub_of_le`, `by decide` on closed bounds, and `omega` on `Nat`.
- **Audit (`A03`) trigger syntax**:
  - `partial`: must be genuinely recursive (`partial def sneakyLoop (n : Nat) : Nat := sneakyLoop (n + 1)`).
  - `@[extern]`: must match C symbol arity (`@[extern "lean_nat_add"] def fakeExtern (a b : Nat) : Nat := a + b`).
  - `partial`/`unsafe`/`@[extern]`/`@[implemented_by]` all fail runtime `Audit.lean` cleanly with `audit.passed == false`.
- **Managed drift marker (`A04`)**: Managed files begin with `-- @lean-bridge:managed DO NOT EDIT` (Lean) or `// @lean-bridge:managed DO NOT EDIT` (Rust).

## 5. GitHub Actions Workflow Checklist
- Run `actionlint .github/workflows/*.yml` before pushing:
  - Never reference `${{ runner.* }}` in job-level `env:`; place it in step-level `env:`.
  - Pass `${{ inputs.* }}` via step `env:` (`INPUT_SEED`), never inline inside `run:`.
  - Include `components: rustfmt, clippy` in `dtolnay/rust-toolchain`, add `$HOME/.elan/bin >> "$GITHUB_PATH"`, and pin third-party actions to full 40-char SHAs + `persist-credentials: false`.
  - Use explicit Check Run display `name:` strings (not YAML job IDs) in Branch Protection / Rulesets docs.
- In cross-OS `A09` jobs, regenerate in temp *before* `lean-bridge verify` populates `target/` or `.lake/`, validate exact expected paths (guarding against empty diffs), and compare with `diff -u`.
