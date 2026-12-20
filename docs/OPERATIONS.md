# Lean-Rust-Bridge Operations & CI Guide

This guide covers installation, pinned Lean 4 / Rust toolchains, integrating `lean-bridge` into Rust repositories without breaking Rust-only CI, running the GitHub Actions verification workflows, and protecting Lean specifications when pairing with AI coding agents ([`docs/SPEC.md`](SPEC.md) §2, §8, §9).

---

## 1. Prerequisites & Installation

### Inspect untested inputs

Set `LEAN_BRIDGE_RECORD_UNCOVERED=1` for a verification run to record
the observations. Read them from the target's run directory after a
successful verification.

```sh
LEAN_BRIDGE_RECORD_UNCOVERED=1 lean-bridge verify
lean-bridge coverage --uncovered --run target/lean-bridge/run-<run-id>/verify.json --target Counter
```

A completed random run scans up to 4,096 configured state and event
pairs with its audited Lean oracle. For a complete scan, `missing_pairs`
counts valid pairs that the run did not exercise and
`invariant_excluded_pairs` counts pairs whose state failed the model
invariant. Exhaustive verification uses its completed scan. These
observations concern the configured domain. They do not establish which
states a real system can reach.

If the scan is capped or enumeration is unavailable, the full-domain
counts are null. The report limits input examples and lists of
unobserved error tags, state boundaries, and event payload boundaries independently, with
truncation flags. An unobserved error can still be possible.
Failed runs, older runs without observations, and trace runs have no
usable single-transition observation file. The command requires matching
verification, completion, and observation records for the selected target.

### Diagnose a project before verification

Run `lean-bridge doctor --config lean-bridge.toml` to diagnose the available
Rust and Cargo versions, the pinned Lean and Lake installation, target
configuration, Cargo.lock, fixture syntax, and generated files.
Use `--format json` for a versioned report with a `checks` array.
Each check has a name, status, detail, and a remediation hint when applicable.

The command exits 0 if no checks fail, or 4 if at least one check fails.
Warnings and unverified checks retain their individual statuses in both
formats. The command probes installed toolchains without requesting an
installation. An Elan probe checks the pinned toolchain explicitly. Check
directory and environment overrides before running `verify`.
Lockfile freshness and fixture semantics require `verify`, which builds
and checks the audited reference model.

### Promote a saved counterexample

Run `lean-bridge promote case.json --dry-run` to preview a fixture for
the saved target and its shrunk input. The displayed Lean result comes
from the saved record. Review the expectation against the requirements
and save the reviewed result as a separate JSON file such as
`expected.json`. A result must use the fixture's `{"ok": ...}` or
`{"err": ...}` representation.

Run `lean-bridge promote case.json --approve --expected-file expected.json`
to validate the candidate against the current audited Lean oracle and
append it to `cases.jsonl`. Existing matching fixtures are kept. A
conflicting expectation fails and includes the existing line number.
Review the resulting fixture diff under the project's spec-guard policy.
Use replay to reproduce a saved trace. Promotion supports single
transitions.

While promotion runs, keep the target's configuration and Lean sources
stable. Concurrent promotions respect the fixture lock. If the command
terminates abruptly and leaves `.<filename>.promote.lock`, check that
no promotion is active and inspect the fixture before removing the lock.

### Translate a limited Lean definition

Build the module with the pinned Lean 4.34.1 toolchain. Run this command
on a trusted Lake project whose public module contains the definition.

```sh
lean-bridge transpile --lean-dir spec --module Sample --definition Sample.transition --seed 42
```

The accepted expression language has up to four explicit `UInt8` or
`Bool` arguments and one result of either type. Write direct calls to
`UInt8.add`, `UInt8.sub`, `UInt8.mul`, `UInt8.ofNat` with a Nat
literal, `Bool.and`, `Bool.or`, `Bool.not`, and `cond`. The compiler
reports an error for unsupported elaborated expressions such as arbitrary
calls, overloaded operators, recursive definitions, and user execution
overrides. Arithmetic wraps modulo 256 in both languages.

The command evaluates boundary combinations and 128 inputs generated
from the seed, then compares the actual compiled Rust function against
the original Lean definition. A mismatch fails and identifies the input.
Standard output contains the emitted Rust on success. Pass `--json` for
a report with the seed, counts, guarantee, and Rust. Differential testing
covers the executed inputs. The result is empirical evidence and provides
no formal proof of the translation.

## Toolchains
- **Rust**: `rustc >= 1.90.0` (`edition = "2021"`, tested up to `1.99.0`), with `rustfmt` and `clippy`.
- **Lean 4 / Lake**: Installed via [`elan`](https://github.com/leanprover/elan) and **pinned per project** in `spec/lean-toolchain`. Phase 1 MVP is verified against:
  ```text
  leanprover/lean4:v4.34.1
  ```
- **Supported Platforms**: Linux (`ubuntu-latest`) and macOS (`macos-latest`).

### Installing `lean-bridge` from Source
`lean-bridge` is currently built from source using the locked workspace dependency graph:

```sh
# Build the CLI binary inside the repository
cargo build --release --locked -p lean-bridge

# Or install `lean-bridge` onto your PATH
cargo install --path crates/lean-bridge --locked
```

### Quick Verification Against the Reference Example
See [`examples/counter/README.md`](../examples/counter/README.md) for the bounded counter specification (`0..=3`):

```sh
./target/release/lean-bridge sync --check --config examples/counter/lean-bridge.toml
./target/release/lean-bridge gen-tests --check --config examples/counter/lean-bridge.toml
./target/release/lean-bridge verify --format json --config examples/counter/lean-bridge.toml
```

---

## 2. Project Integration & Plain `cargo test` Behavior (`docs/SPEC.md` §8)

When you run `lean-bridge gen-tests`, it writes a standalone integration test file (`tests/lean_bridge_generated.rs`). By design, running plain `cargo test` **without** an oracle environment configured fails `lean_bridge_conformance` intentionally with explicit guidance rather than silently passing without checking the Lean model.

### Choosing a CI Layout for Rust-Only Jobs
Use one of these three patterns for fast Rust unit-test / lint jobs that do not install Lean:

1. **Run unit tests and binaries only (recommended for fast lint/unit jobs)**:
   ```sh
   cargo test --locked --lib --bins
   ```
2. **Exclude only the Lean-backed conformance test target**:
   ```sh
   cargo test --locked -- --skip lean_bridge_conformance
   ```
3. **Keep the bridged harness in a separate `[workspace]` crate** (the pattern used by [`examples/counter/Cargo.toml`](../examples/counter/Cargo.toml) vs root [`Cargo.toml`](../Cargo.toml)), so `cargo test --workspace` on your main workspace succeeds cleanly without Lean while `lean-bridge verify` drives the bridged crate in Lean-equipped jobs.

### Offline / Locked Build Requirements (`--locked`)
Stage 4 of `lean-bridge verify` compiles integration tests with `cargo test --locked --no-run`. Before running `verify` or enabling CI:
- Commit an up-to-date `Cargo.lock` (e.g., `cargo generate-lockfile --offline` or `cargo check`).
- Commit `spec/lake-manifest.json` generated by Lake `5.0.0` (matches `leanprover/lean4:v4.34.1`) so `lake build` never mutates manifests or fetches dependencies unexpectedly.
- Optional: set `LEAN_BRIDGE_TEST_TMPDIR` when running test suites locally or in CI if you need test sandboxes on a specific filesystem volume.

---

### Verifying multiple targets in one Rust crate

Use one `[[targets]]` entry per transition, with a shared Cargo manifest and
distinct IDs, Lake package directories, generated integration tests, and
fixtures files. Existing single-target configurations use `[target]` and
keep their original report and artifact paths.

```toml
schema_version = 1

[project]
rust_manifest = "Cargo.toml"

[verification]
seed = 42

[[targets]]
id = "Orders"
source = "src/orders.rs"
module = "orders"
transition = "step"
cases_file = "cases/orders.jsonl"
lean_dir = "spec/orders"
generated_tests_path = "tests/orders_bridge.rs"

[[targets]]
id = "Inventory"
source = "src/inventory.rs"
module = "inventory"
transition = "step"
cases_file = "cases/inventory.jsonl"
lean_dir = "spec/inventory"
generated_tests_path = "tests/inventory_bridge.rs"

[targets.generation.ranges]
"State.stock" = [0, 8]
```

Paths are relative to `lean-bridge.toml`. Each Lake package needs a pinned
`lean-toolchain` and its own `lakefile.toml`. Use the
[counter Lake configuration](../examples/counter/spec/lakefile.toml) as a
starting point and replace `Counter` in the library roots with the target ID.
Both packages use `audit` and `oracle` as their local executable names.
Use test paths Cargo discovers automatically, such as `tests/<name>.rs`,
or register each custom path as a `[[test]]` with its filename stem as the name.
A target can replace either shared defaults table with its own
`[targets.generation]` or `[targets.verification]` table. Unspecified keys in
a replacement table take the built-in defaults.

Run `lean-bridge sync` and `lean-bridge gen-tests` once to generate files for
all targets. Maintain each package's `Models/<id>.lean` and `Proofs/<id>.lean`
before running `lean-bridge verify --format json`. The report has a `targets`
array of individual reports in configuration order. Verification runs every
target and returns the first failing target's exit code. Find `verify.json`,
`completion.json`, and any saved `case.json` under
`target/lean-bridge/<id>/run-<run_id>/`. Pass the saved case to
`lean-bridge replay`, which selects the configured target by the case's ID.

For a local check of one target, run `lean-bridge verify --target ID`.
The CLI validates the full configuration and runs the verification stages
for the selected target. Compilation of a shared Cargo library may still
compile modules that the library imports. An unknown ID exits with code 4
before building. In a multi-target configuration, JSON contains one entry in
`targets` and JUnit contains one suite. Use `verify` without `--target` in CI
to check every target.

`spec-guard` checks each configured target and classifies changed files using
the paths in both current and base configurations. Review its `targets` JSON
array for per-target drift, audit results, and policy diagnostics.

## 3. GitHub Actions Workflows (`docs/SPEC.md` §8, §9)

### 3.1 PR & Push Deterministic CI ([`.github/workflows/ci.yml`](../.github/workflows/ci.yml))
- **`lint-msrv` (`ubuntu-latest`)**: Runs `cargo fmt --all -- --check`, standalone `rustfmt --edition 2021 --check` on `examples/counter/`, `cargo clippy --workspace --locked --all-targets -- -D warnings`, `cargo +1.90.0 check --locked` (isolated `CARGO_TARGET_DIR=target-msrv`), doctests, and hardcoded path hygiene checks.
- **`test` (`[ubuntu-latest, macos-latest]`)**:
  1. Verifies `sync --check` and `gen-tests --check` on `examples/counter/` and regenerates all 5 managed artifacts cleanly in a temporary directory before emitting `a09-sha256-<os>.txt`.
  2. Runs `cargo test --workspace --locked --lib --tests` (includes unit tests, PoC tests, CLI E2E suites, and the full `A01`–`A10` acceptance suite [`crates/lean-bridge/tests/acceptance_a01_a10.rs`](../crates/lean-bridge/tests/acceptance_a01_a10.rs), which also verifies `A09` mtime preservation on both Linux and macOS).
  3. Runs `lean-bridge verify --format json --config examples/counter/lean-bridge.toml` (fixed `seed = 42`) and uploads the JSON report plus `examples/counter/target/lean-bridge/` artifacts.
  4. On Linux, runs the mutation scoring unit tests with `python3 -B -m unittest discover -s scripts`. Checks the managed files in [the AMR example](../examples/amr-task-fsm/README.md) with `sync --check` and `gen-tests --check`. Runs `verify --format json` with the example's standalone lockfile and requires a passing Lean audit, fixed fixtures, and 1,000 valid random cases. The `verify-report-amr` artifact contains the AMR JSON report when `verify` runs.
- **`a09-cross-os-compare` (`ubuntu-latest`)**: Downloads `a09-sha256-ubuntu-latest.txt` and `a09-sha256-macos-latest.txt`, validates all 5 expected paths are present, and runs `diff -u` to fail CI if Linux and macOS generated artifacts differ by a single byte (`A09`).

For CI systems that ingest JUnit XML, use `lean-bridge verify --format junit > verify.xml`.
The command still returns the verification exit code. Upload the report even if verification
fails. The suite records each gate as a test case, marks gates that did not run as skipped,
and includes the exit category and verification diagnostics on failures.

### 3.2 Nightly Randomized Seed CI ([`.github/workflows/nightly.yml`](../.github/workflows/nightly.yml))
- Runs daily at `03:00 UTC` (plus manual `workflow_dispatch` with an optional validated canonical unsigned 64-bit decimal `seed`).
- Generates a fresh 64-bit random `SEED` (`secrets.randbits(64)`) when none is supplied and executes:
  ```sh
  lean-bridge verify --format json --seed "$SEED" --config examples/counter/lean-bridge.toml
  ```
- Records the exact `SEED`, exit code, and result summary in `$GITHUB_STEP_SUMMARY` and retains `nightly-seed.txt`, `nightly-verify-report.json`, and `examples/counter/target/lean-bridge/` (including `case.json` if a failure occurs) for **30 days**.

### 3.3 Reproducing a Nightly or CI Counterexample Locally
1. Download the `nightly-verify-<run_id>` or `verify-report-<os>` artifact bundle from the workflow run.
2. Locate `run-<run_id>/case.json` (the saved counterexample).
3. Reproduce the exact failure locally with the pinned toolchain and current Rust source:
   ```sh
   lean-bridge replay path/to/case.json --format json --config examples/counter/lean-bridge.toml
   ```
   A matching bug reproduces with exit code `3` (`"same_failure_classification": true`) without mutating the saved `case.json`; after fixing Rust, `replay` exits `0` (`"resolved": true`).

### 3.4 Verification Modes (`random`, `auto`, `exhaustive`) & Coverage Telemetry

In `lean-bridge.toml` `[verification]`, `mode` controls how test inputs are generated over the configured `[generation.ranges]` domain:

- `mode = "random"` (default): Runs deterministic `proptest` for `proptest_cases` valid inputs while collecting coverage telemetry (`unique_inputs`, `unique_states`, `states`, `events`, `transitions`, `errors`, `boundaries`, `error_counts`, and `domain_scope`).
- `mode = "auto"`: Computes the exact configured `(state, event)` input space in `u128`. If finite and `<= exhaustive_threshold` (default `100000`, must be `> 0`), switches automatically to duplicate-free streaming exhaustive enumeration (`CaseStage::Exhaustive`, ignoring `max_rejects`); otherwise falls back cleanly to `"random"` and records `domain_scope.fallback_reason`.
- `mode = "exhaustive"`: Requires a finite input space `<= exhaustive_threshold`; fails before Lean compilation with `Exit 4` (`EXHAUSTIVE_THRESHOLD_EXCEEDED`) if unbounded or larger than `exhaustive_threshold`, and fails with `Exit 7` if 0 states inside `[generation.ranges]` satisfy Lean `inv`.

Transition coverage counts a unique input only when both its state and its
event fall within the configured domain, including event payload fields.
Fixed cases outside those ranges still run and count toward the total
executed cases. Regenerate existing Rust harnesses with `lean-bridge gen-tests`
when updating to a release that adds the event schema.

> **Interpreting `exhaustive_within_configured_domain`**: Even `transitions = 100.00%` (`exhaustive_within_configured_domain = true`) certifies conformance **strictly inside** the configured `[generation.ranges]` domain (`domain_scope.scope_disclaimer`). Unbounded integer fields (`u8`..`u64` without ranges) remain unverified outside the tested domain. Always inspect `unbounded_fields` and `configured_ranges` alongside percentage metrics.

### 3.4 Unreviewed PR Isolation & Threat Model (`docs/SPEC.md` §2)
Both Rust (`cargo test` build scripts, procedural macros, target code, `.cargo/config.toml` runners) and Lean (`lake build`, macro elaboration, and `Audit.lean` using `Lean.enableInitializersExecution`) **execute arbitrary repository code** during verification. Therefore:
- Always configure unreviewed PR workflows with `on: pull_request` (never `pull_request_target`).
- Set minimal workflow permissions (`permissions: contents: read`), pass `persist-credentials: false` on `actions/checkout`, and never expose deployment keys, signing tokens, or repository secrets to verification jobs.
- Pin third-party Actions and installer scripts (`elan-init.sh` with SHA-256 verification).
- Pair PR verification with [`lean-bridge spec-guard`](#4-ai-coding-agent-governance--specification-protection) so initializer attributes/blocks (`initialize`, `@[init]`), build-runner TCB tampering, and unapproved specification changes fail before audit/test execution.

### Lean counterexample reproduction

To inspect a saved counterexample in Lean, run these commands from the target
project root after building the generated Lean modules.

```bash
lean-bridge lean-repro path/to/case.json > spec/Counterexample.lean
cd spec
lake env lean Counterexample.lean
```

The output shows the current model's result, invariant and postcondition
checks, and the saved expected and actual results. For a recorded Rust panic,
`actualPost` is null because the transition returned no value.

For a trace counterexample, the snippet evaluates the saved failing step and includes its
zero-based index and error policy. For a multi-target project, run Lean in the saved target’s
Lake package.

### Event trace verification

Set the following in `lean-bridge.toml` and regenerate the Rust tests with
`lean-bridge gen-tests`.

```toml
[verification.trace]
max_events = 8
on_error = "keep_state"
```

Trace verification supports random mode and a maximum length from 2 to 64
events. Fixtures still run as single transitions. Each random trace starts from
a generated state that passes Lean's invariant. The runner compares each step
and only advances to a successful Rust state after Lean returns the same state.
If both implementations return the same error, `keep_state` continues at the
previous state and `stop` ends that trace.

The random case count measures accepted traces. Event and result counts measure
the steps that actually ran alongside the fixtures. Shrink attempts are excluded
from these counts. The single-step coverage percentages are omitted for trace runs
because their denominators describe the configured state/event pairs.

Trace counterexamples store the starting state, original and shrunk event
sequences, error policy, and the zero-based failing step and its intermediate
state. Run `lean-bridge replay <case.json>` with the trace-enabled generated harness.
Replay follows the policy saved in the counterexample.

---

## 4. AI Coding Agent Governance & Specification Protection

When AI coding agents modify Rust implementations in a continuous verification loop, the **mathematical specification, fixtures, build TCB, and verification configuration are the trust anchor**. If an agent can simultaneously weaken Lean `inv`/`post` predicates, inject `sorry`/disallowed axioms, delete fixtures, or alter CI/Cargo runners, conformance failures can be silenced instead of fixed ([`docs/SPEC.md`](SPEC.md) §1, §5; [`docs/COMMENTS.md`](COMMENTS.md)).

### Change-Authority Matrix (`spec-guard`)

| Path / Artifact | Role in Trust Boundary | Authority & Gate Policy |
|---|---|---|
| `src/**/*.rs`, non-managed docs/tests | Rust implementation under test | **AI-editable** (verified by `verify` / `replay`; `spec-guard` skips Lean audit unless contract IR changes) |
| `spec/Generated/*.lean`, `tests/lean_bridge_generated.rs` | Mechanically derived contracts & harness | **Generated-only** (`sync --check` & `gen-tests --check` fail `Exit 1` on drift; unexpected files under `spec/Generated/` fail `Exit 8`; changes trigger mandatory Lean audit) |
| `spec/Proofs/*.lean` | Proofs of `InitGoal` & `StepGoal` | **AI-editable with mandatory audit** (statically blocks `initialize`/`@[init]` with `Exit 8` prior to execution, then runs `lake build audit oracle` + `lake env audit` -> `Exit 2` on failure) |
| `spec/Models/*.lean` | Executable reference `initial`, `inv`, `step`, `post` | **Protected (`Exit 8`) — Human review & approval required** |
| `lean-bridge/cases.jsonl` | Independent ground-truth regression fixtures | **Protected (`Exit 8`) — Human review & approval required** |
| `lean-bridge.toml`, `spec/lean-toolchain`, `spec/lakefile.toml`, `spec/lake-manifest.json` | Target binding, `[generation.ranges]`, timeouts, pinned Lean/Lake roots | **Protected (`Exit 8`) — Human review & approval required** |
| `Cargo.toml`, `Cargo.lock`, `build.rs`, `.cargo/**`, `rust-toolchain*` | Rust build & test-runner Trusted Computing Base (TCB) | **Protected (`Exit 8`) — Human review & approval required** |
| `.github/workflows/**`, `.github/CODEOWNERS` | CI gates, seed policy, isolation & ownership rules | **Protected (`Exit 8`) — Human review & approval required** |

### CLI Gate: `lean-bridge spec-guard`

Run `lean-bridge spec-guard` locally or in CI against your target base ref (computing `git merge-base <base-ref> HEAD`, comparing tracked + untracked changes including `.gitignore`-bypass checks inside `<lean_dir>`):

```sh
lean-bridge spec-guard \
  --base-ref origin/main \
  --format json \
  --config examples/counter/lean-bridge.toml
```

- **`--base-ref <REF>`**: Required Git ref or commit SHA (`fetch-depth: 0` recommended in CI).
- **`--allow-approved-spec-changes`**: Permits modified protected specification/TCB/governance files ONLY after human CODEOWNER approval, while still enforcing `stage_drift` (`Exit 1`), blocking `initialize`/`@[init]` (`Exit 8`), surfacing weakening signals, and forcing Lean `stage_audit` (`Exit 2`).
- **Weakening Signals** (reported in JSON `weakening_signals` and human output):
  - `TAUTOLOGICAL_INV` / `TAUTOLOGICAL_POST`: Multi-line `def inv` / `def post` reduced to `true` / `Bool.true` / wildcard-`true` arms.
  - `UNSOUND_LEAN_INITIALIZER`: `initialize`, `builtin_initialize`, `@[init]`, or `@[builtin_init]` in Lean models/proofs (blocked unconditionally with `Exit 8` prior to `stage_audit`).
  - `UNSOUND_LEAN_CONSTRUCT`: `sorry`, `admit`, `axiom`, `partial`, `unsafe`, `opaque`, `noncomputable`, `@[implemented_by]`, `@[extern]`, `@[csimp]`.
  - `FIXTURE_REMOVED_OR_EDITED`: Deletion or line removal/edit in `cases.jsonl`.
  - `CONFIG_VERIFICATION_WEAKENED`: Lowered `proptest_cases` / `max_rejects` / `exhaustive_threshold`, weakened `verification.mode` (`exhaustive -> auto | random` or `auto -> random`), removed/narrowed/newly-constrained `[generation.ranges]`, or redirected target/lean paths in `lean-bridge.toml`.
  - `BUILD_TCB_MODIFIED` / `GOVERNANCE_FILE_MODIFIED` / `SYMLINK_ESCAPE`.
- **Exit Codes**:
  - `0`: Only permitted changes; all required gates passed.
  - `1`: Generated artifact drift (`sync --check` / `gen-tests --check` failed).
  - `2`: Lean build or proof/axiom audit failed when `Proofs/`, `Generated/`, or approved protected files changed.
  - `4`: Invalid CLI arguments, non-git workspace, missing base ref/merge-base, symlink escape, or invalid config.
  - `6`: Git/Lean tooling execution or I/O error.
  - `8`: Unauthorized change to a protected file or `initialize`/`@[init]` construct (`SpecGuardViolation`).

### Starter `CODEOWNERS` & Reusable GitHub Actions Workflow

Copy [`docs/templates/CODEOWNERS`](templates/CODEOWNERS) to `.github/CODEOWNERS` in your repository and customize the team handles. To enforce `spec-guard` automatically on pull requests, call [`.github/workflows/spec-guard.yml`](../.github/workflows/spec-guard.yml):

```yaml
name: Spec Guard
on:
  pull_request:
    branches: [main]

permissions:
  contents: read

jobs:
  guard:
    uses: takurot/Lean-Rust-Bridge/.github/workflows/spec-guard.yml@main
    with:
      config_path: lean-bridge.toml
      allow_approved_spec_changes: false
```

- **Never enable `allow_approved_spec_changes: true` unconditionally.** If your workflow exposes an override trigger (e.g., an approval label or manual dispatch), enforce **Require review from Code Owners** and **Dismiss stale pull request approvals when new commits are pushed** on `main` so a human CODEOWNER must approve the exact final commit touching protected files.

### Recommended GitHub Branch Protection / Ruleset Settings on `main`
- Require pull requests before merging and enable **Require review from Code Owners** (`Dismiss stale pull request approvals when new commits are pushed`).
- Require status checks to pass before merging:
  - `Format, Clippy, MSRV (1.90.0), Docs & Hygiene`
  - `Workspace, A01-A10 & Counter (ubuntu-latest)`
  - `Workspace, A01-A10 & Counter (macos-latest)`
  - `A09 Cross-OS Determinism Compare (Linux vs macOS)`
  - Your configured `Spec Guard` PR check
- During code review of any PR touching `spec/Models/`, `cases.jsonl`, or `lean-bridge.toml`, explicitly check `weakening_signals` in the `spec-guard` report and verify `post` remains non-tautological (`docs/SPEC.md` §5 rule 5).
