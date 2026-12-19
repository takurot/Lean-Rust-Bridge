# Phase 0 Technical Validation Report (`#1`, `#2`)

- Date: 2026-12-12
- Environment: Apple M1 (8 cores), macOS 27.2.1 (`BuildVersion 26B131`)

This report documents the empirical results of **Phase 0 (Technical Validation)** for `Lean-Rust-Bridge`, covering GitHub Issues `#1` and `#2`.

---

## 1. Verified Toolchain & Crate Versions

| Component | Verified Version | Status & Notes |
|---|---|---|
| **Rust MSRV (verified)** | `rustc 1.90.0` | Verified via `cargo +1.90.0 check --workspace --locked`. Note: `rustc 1.80.0` (the candidate mentioned in `docs/SPEC.md` §9) was **not** installed locally and remains unverified. |
| **Rust Active Toolchain** | `rustc 1.99.0` (`b940084d7 2026-09-28`) | Full test suite, doctests, `clippy`, and `cargo-llvm-cov 0.8.7` executed on `1.99.0`. |
| **Lean 4** | `leanprover/lean4:v4.34.1` (`5045d0056413266e57c625dcd7c365b10e377c52`) | Pinned via `examples/counter-poc/spec/lean-toolchain`. |
| **Lake** | `5.0.0-src+5045d00` | Verified for `[[lean_lib]]` and `[[lean_exe]]` targets. |
| **`syn`** | `2.0.119` (features: `["full"]`) | Locked in `Cargo.lock`; AST smoke-test verified on both `1.90.0` and `1.99.0`. |
| **`proptest`** | `1.12.0` | Locked in `Cargo.lock`; verified with `FileFailurePersistence::Off`. |
| **`serde`** | `1.0.230` (features: `["derive"]`) | Locked in `Cargo.lock`. |
| **`serde_json`** | `1.0.157` | Locked in `Cargo.lock` (paired with custom duplicate-key validator in `strict_json`). |
| **`thiserror`** | `2.0.21` | Locked in `Cargo.lock`. |

---

## 2. Finalized Workspace & Lake Architecture

### Cargo Workspace (`Cargo.toml`)
- `crates/lean-bridge-runtime`: Shared test/runtime support crate (`dev-dependency` for target crates) providing:
  - `strict_json`: Recursive-descent JSON validator rejecting duplicate object keys at all depths (including `\uXXXX`-escaped keys), enforcing depth `<= 128`, and canonical unsigned base-10 string parsing (`"0"` or `[1-9][0-9]*`) with exact `u8`/`u16`/`u32`/`u64` bounds.
  - `protocol`: JSON Lines v1 wire types (`HandshakeRequest`/`Response`, `ValidateRequest`/`Response`, `CheckRequest`/`Response`, `WireUnitEnum`, `WireResult<T, E>`).
  - `oracle`: `OracleClient` managing a persistent Lean oracle child process with bounded line reads (`1 MiB`), `mpsc::recv_timeout` (`5s` default), async bounded `stderr` drain, clean process reaping on drop/timeout, and `ExitCode::RuntimeOrIpcError` (`6`) mapping.
  - `audit`: `AuditReport` schema v1 parser and `classify_audit_execution` (`Exit 0` / `Exit 2` / `Exit 6`).
- `crates/lean-bridge`: CLI crate (`src/lib.rs` + thin `src/main.rs`), currently housing the Phase 0 CLI skeleton and `syn` AST smoke-check.
- `examples/counter-poc`: Bounded counter (`0..3`) Rust target (`State`, `Event`, `Error` deriving only `Clone, Debug` — no `PartialEq` — plus `step` and the 4 `docs/SPEC.md` §3 fault mutations), integration tests, and `#[ignore]` latency benchmarks.

### Lake 5.0.0 Project (`examples/counter-poc/spec/`)
Aligned with `docs/SPEC.md` §6:
- `[[lean_lib]] name = "Generated"`, `roots = ["Generated.Counter", "Generated.Goals"]`
- `[[lean_lib]] name = "Models"`, `roots = ["Models.Counter"]`
- `[[lean_lib]] name = "Proofs"`, `roots = ["Proofs.Counter"]`
- `[[lean_exe]] name = "audit"`, `root = "Generated.Audit"`, `supportInterpreter = true`
- `[[lean_exe]] name = "oracle"`, `root = "Generated.Oracle"`

---

## 3. JSON Lines v1 & `AuditReport` Schema v1

### JSON Lines v1 Wire Protocol
- `handshake`: verifies `v == 1`, `id == 0`, `ok == true`, `target`, and `ir_digest` (`"phase0-counter-v1"` in Phase 0).
- `validate`: evaluates `Spec.inv s` before invoking Rust.
- `check`: re-evaluates `Spec.inv s` (`valid`), computes `expected := Spec.step s e`, checks `expectedValid := Spec.validResult expected`, `expectedPost := Spec.post s e expected`, `actualValid := Spec.validResult actual`, and `post := Spec.post s e actual`.
- Both Rust (`strict_json`) and Lean (`BridgeOracle.validateNoDuplicateKeys`) reject duplicate keys, unknown/missing keys, invalid enum tags, non-canonical integer strings (`"01"`, `"-1"`, `"1_0"`), out-of-range integers, lines exceeding `1 MiB`, and `validate`/`check` requests sent before a successful `handshake`. Any protocol violation, `valid == false` on `check`, or `expectedValid == false || expectedPost == false` maps to `Exit 6` (never `Exit 3` and never shrunk by `proptest`).

### `AuditReport` Schema v1 & Exit Classifier
`Audit.lean` emits JSON (`schema_version = 1`) with `target`, `lean_version`, `passed`, `allowed_axioms`, `symbols[]`, and `violations[]`:
- `lake build` failure (deleted proof, weakened `True` replacement, unsafe call in safe def) -> **`Exit 2`**
- `audit` exit `0` + valid JSON with `passed == true` -> **`Exit 0`**
- `audit` exit `0` or `2` + valid JSON with `passed == false` -> **`Exit 2`**
- Spawn failure, signal termination, empty/invalid/duplicate-key/wrong-schema JSON, or non-zero exit with `passed == true` -> **`Exit 6`**

---

## 4. Lean 4.34.1 Auditable Boundary

Verified empirically on Lean `4.34.1` via `examples/counter-poc/tests/counter_poc.rs` (`audit_positive_and_negative_matrix`, 13 cases):

1. **Lean 4.34.1 `loadExts` requirement**: `Lean.importModules` defaults `loadExts := false`, which leaves `implementedByAttr`, `externAttr`, and `CSimp.ext` empty. `Generated/Audit.lean` uses `unsafe def main` calling `Lean.initSearchPath`, `Lean.enableInitializersExecution`, and `Lean.importModules #[{ module := `Generated.Goals }, { module := `Proofs.Counter }] {} (loadExts := true)`.
2. **Goal Type-Checking (`example`) & Symbol Provenance**: `Generated/Audit.lean` imports both `Generated.Goals` and `Proofs.Counter`, checks `example : Spec.InitGoal := Spec.init_ok` and `example : Spec.StepGoal := Spec.step_ok` at compile time, and verifies `moduleNameOf` for each of the 9 required symbols (`Generated.Goals`, `Models.Counter`, `Proofs.Counter`) at runtime—preventing forged `Spec.*` redefinitions if `Proofs/Counter.lean` drops `import Generated.Goals`.
3. **Transitive Axiom Auditing (`Lean.collectAxioms`)**: Audited across all 9 required symbols (`Spec.init_ok`, `Spec.step_ok`, `Spec.initial`, `Spec.inv`, `Spec.step`, `Spec.post`, `Spec.validResult`, `Spec.InitGoal`, `Spec.StepGoal`). Allowed set: `{propext, Classical.choice, Quot.sound}`. Indirect `sorryAx` via helper lemmas and custom `axiom`s are rejected (`Exit 2`), while `sorry` inside comments passes (`Exit 0`).
4. **Execution Overrides & Totality**:
   - Project modules are identified via `Lean.findOLean` resolving under the project's `.lake/build/lib/lean` directory (never trusting module root namespace prefixes).
   - Rejected at compile time (`lake build` -> `Exit 2`): direct calls from safe `def`s to `unsafe def`s.
   - Rejected by `Audit.lean` (`Exit 2`): `partial` (`ConstantInfo.isPartial` + `.opaqueInfo`), `opaque` (`.opaqueInfo`), `unsafe` (`ConstantInfo.isUnsafe`), `noncomputable` on executable definitions and their transitive dependencies (`Lean.isNoncomputable`), `@[extern]` (`Lean.isExtern`), `@[implemented_by]` (`Lean.Compiler.getImplementedBy?`), and even **unreferenced** `@[csimp]` theorems in imported project modules (`Lean.Compiler.hasCSimpAttribute`).
5. **Trust Boundary**: Standard library (`Init`, `Std`, `Lean`, `Lake`), Lean kernel, compiler/runtime, JSON codec, test runner, and any user-project `@[init]`/`initialize` hooks executed when `enableInitializersExecution` loads `.olean`s remain inside the trusted computing base (`docs/SPEC.md` §2).

---

## 5. Measured Benchmark Results

Measured on Apple M1 (8 cores, macOS 27.2.1) via `cargo test --workspace --locked --test benchmarks -- --ignored --nocapture`:

| Measurement | Measured Result | Notes |
|---|---:|---|
| 1. Process startup + handshake (10 runs) | min `23.09 ms`, median `23.36 ms`, mean `177.72 ms`, max `1565.67 ms` | First cold Mach-O launch incurs macOS verification overhead (`1565.67 ms`); warm steady-state startup + handshake is ~`23 ms`. |
| 2. Builds | `lake` clean: `33612.57 ms` (~33.6 s)<br>`lake` warm: `479.97 ms`<br>`cargo test --no-run` warm: `2912.49 ms` | Clean `lake build audit oracle` links the 270 MB interpreter-enabled `audit` binary; incremental/warm rebuilds are sub-second. |
| 3. 1,000 `validate` + `check` evaluations (persistent oracle) | `60.38 ms` total (`0.060 ms` / evaluation) | Includes encoding, Lean evaluation, and two JSON Lines request/response pairs per evaluation. |
| 4. Fault discovery + shrinking (`step_wrap_mod4`) | `0.41 ms` total (4 attempts) | Sub-millisecond counterexample discovery and shrinking over persistent oracle. |

**Phase 0 Conclusion**: Persistent Lean oracle evaluation (`0.060 ms/eval`, `60 ms` per 1,000 cases) is fast enough to make the MVP bridge architecture immediately practical without needing a transpiler in Phase 1.

## 6. MVP Oracle Profile and Batching Decision

Issue [#22](https://github.com/takurot/Lean-Rust-Bridge/issues/22) repeated the
Counter benchmark on 2026-12-19 on Apple M1, macOS 27.2.1, Rust 1.99.0,
Lean 4.34.1, and Lake 5.0.0. The Cargo build measurement follows an untimed
build of the same test targets. The clean Lake measurement starts with
`.lake` removed from a disposable copy.

```sh
cargo test --offline --locked -p counter-poc --test benchmarks -- --ignored --nocapture --test-threads=1
```

| Measurement | Observed wall time |
|---|---:|
| Oracle startup and handshake (10 runs) | 24.86 ms minimum, 26.01 ms median, 26.28 ms mean, 29.32 ms maximum |
| Lake build of audit and oracle, clean | 25,863.34 ms |
| Lake build of audit and oracle, warm | 390.31 ms |
| Cargo test build without execution, warm | 63.84 ms |
| 1,000 valid `validate` + `check` evaluations on one oracle | 58.89 ms total, 0.059 ms per evaluation |
| Fault discovery and shrinking | 0.68 ms over five attempts |

The 58.89 ms includes Rust and Lean evaluation, JSON encoding and decoding,
and 2,000 round trips. It bounds the transport cost for these inputs. The
entire evaluation loop accounts for about 11% of the measured warm build,
startup, and evaluation subtotal. The clean Lake build takes about 440 times
as long as the loop.

The project keeps the single-request protocol for this 1,000-case workflow.
Workloads that amortize builds and startup across substantially more
evaluations or use larger payloads need their own measurements before making
a batching decision.
