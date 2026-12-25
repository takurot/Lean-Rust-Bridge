# Lean-Rust-Bridge

> **Let AI write the Rust. Let Lean define what correct means.**
>
> *A continuous conformance testing framework for AI-generated Rust, powered by formally verified Lean 4 reference models.*

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Status: Phase 2](https://img.shields.io/badge/Status-Phase%202-brightgreen.svg)](docs/SPEC.md)
[![Lean 4: v4.34.1](https://img.shields.io/badge/Lean%204-v4.34.1-purple.svg)](examples/counter/spec/lean-toolchain)

**Lean-Rust-Bridge** connects formally verified [Lean 4](https://lean-lang.org/) reference models with production [Rust](https://www.rust-lang.org/) implementations. Rather than relying solely on weak runtime invariants or brittle transpilation, it generates synchronized Lean/Rust type contracts, audits Lean proofs and transitive axiom dependencies, executes the compiled Lean reference model as a live oracle, and validates the Rust implementation against it using both deterministic regression fixtures and property-based testing (`proptest`).

In particular, Lean-Rust-Bridge is designed to serve as a **continuous formal verification guardrail for AI coding agents** modifying Rust code—ensuring that machine-generated implementation changes conform to human-approved, mathematically proven specifications.

> **Phase 2 scope expansion**
>
> - **Phase 0 (`v0.0.1`) — Completed**: End-to-end bounded counter PoC (`examples/counter-poc`), compiled Lean `4.34.1` persistent JSON Lines oracle, strict duplicate-key-rejecting codecs (`lean-bridge-runtime`), and transitive axiom/execution-override auditing (`Audit.lean`) verified empirically in [`docs/PHASE0_REPORT.md`](docs/PHASE0_REPORT.md).
> - **Phase 1 (`v0.1.0`) — Completed**: Implemented all 5 CLI subcommands (`init`, `sync [--check]`, `gen-tests [--check]`, `verify [--format human|json] [--seed U64]`, `replay FILE`), the standalone bounded counter reference project ([`examples/counter/`](examples/counter/README.md)), the full automated release acceptance suite (`A01`–`A10` in [`crates/lean-bridge/tests/acceptance_a01_a10.rs`](crates/lean-bridge/tests/acceptance_a01_a10.rs)), Linux/macOS CI + `A09` cross-OS comparison + nightly seed verification workflows, and operations documentation ([`docs/OPERATIONS.md`](docs/OPERATIONS.md)).

---

## Why Lean-Rust-Bridge?

The v0.2 design addresses three critical pitfalls in bridging formal specifications with systems code:

### 1. Reference Model Comparison over Invariant-Only Checks
Checking only state invariants (or only `Ok` outputs) allows trivially broken implementations to pass. For example, on a bounded counter (`0..3`), an implementation that always returns `Err(Full)` or always returns `Ok(s)` unchanged satisfies `count <= 3` on every `Ok` output.

Lean-Rust-Bridge requires an **executable Lean reference model (`step`)** alongside independent **postconditions (`post`)** and compares Rust's full result—success/failure tag, all struct fields, and error variants—against Lean:

| Injected Fault (`0..3` Bounded Counter) | Invariant-Only Check | Reference Model + Postcondition |
|---|---|---|
| Always returns `Err(Full)` | Missed (if checking `Ok` only) | Detected (`7 / 8` inputs fail) |
| Returns input state unchanged on `Ok` | Missed | Detected (`6 / 8` inputs fail) |
| Swaps `Error::Empty` and `Error::Full` | Missed | Detected (`1 / 8` inputs fail) |
| Wraps modulo 4 at upper boundary (`3 + Inc -> 0`) | Missed | Detected (`2 / 8` inputs fail) |
| Exceeds upper bound (`3 + Inc -> 4`) | Detected | Detected |

### 2. Persistent Lean Oracle before Transpilation
Having a `Decidable` instance in Lean does not guarantee that arbitrary Lean expressions can be faithfully transpiled to Rust, and Lean attributes such as `@[implemented_by]` can silently decouple proven definitions from compiled runtime behavior.

Instead of starting with a fragile transpiler, the MVP runs a **compiled, persistent Lean oracle process** communicating over stdio using UTF-8 JSON Lines (with unsigned 64-bit integers encoded as decimal strings to avoid precision loss). A restricted, typed expression transpiler is deferred to Phase 3.

### 3. Proof & Axiom Auditing beyond `lake build`
A clean `lake build` does not guarantee a complete proof: helper lemmas can use `sorry`, or an agent/developer can weaken or delete a theorem. Lean-Rust-Bridge enforces:
- **Required Goal Type-Checking**: Generated `Audit.lean` explicitly checks `example : InitGoal := init_ok` and `example : StepGoal := step_ok` against the generated goal definitions.
- **Transitive Axiom Auditing**: Inspects the transitive axiom closure of all required theorems and executable definitions against a pinned Lean toolchain. Only `propext`, `Classical.choice`, and `Quot.sound` are permitted; `sorryAx`, custom axioms, or missing audit outputs fail CI.
- **Total Execution Definitions**: User executable definitions must be total `def`s; `partial`, `unsafe`, `extern`, and `implemented_by` overrides are forbidden in user code.

---

## Working Counter PoC & Measured Phase 0 Benchmarks

The runnable bounded counter (`0..3`) proof-of-concept lives in [`examples/counter-poc/`](examples/counter-poc) and is verified against **Lean `4.34.1`** (`Lake 5.0.0`) and **Rust `1.99.0`** (`rustc 1.90.0` checked via `cargo +1.90.0 check --workspace --locked`):

```sh
# Run unit tests + real Lean oracle E2E, strict JSON, and 13-case proof/axiom audit tests
cargo test --workspace --locked --lib --tests

# Run Phase 0 latency benchmarks on the compiled Lean oracle (Apple M1 reference)
cargo test --workspace --locked --test benchmarks -- --ignored --nocapture
```

*(Optional: set `LEAN_BRIDGE_TEST_TMPDIR=/path/to/tmpdir` to control where test sandboxes are created; defaults to `$TMPDIR` / `std::env::temp_dir()`.)*

Measured on Apple M1 (8 cores, see [`docs/PHASE0_REPORT.md`](docs/PHASE0_REPORT.md)):

| Measurement | Measured Result | Notes |
|---|---:|---|
| Persistent oracle startup + handshake (warm median) | `23.36 ms` | First cold Mach-O exec incurs macOS verification overhead (`1565.67 ms`) |
| `lake` clean / warm rebuild | `33.6 s` / `480 ms` | Clean build links the 270 MB interpreter-enabled `audit` binary; incremental rebuilds are sub-second |
| 1,000 `validate` + `check` evaluations | `60.38 ms` total (`~60 µs` / eval) | Live stdio UTF-8 JSON Lines IPC (`1 MiB` line cap, `5s` per-op timeout) |
| Fault discovery + `proptest` shrinking (`step_wrap_mod4`) | `0.41 ms` total (4 attempts) | Fault detection and minimal counterexample shrinking in sub-millisecond time |

---

## Architecture & Verification Boundaries

```mermaid
flowchart TD
    A["Rust Implementation"] --> B["syn AST Extraction"]
    B --> C["Normalized Common IR"]
    C --> D["Generated Lean Types and Step"]
    C --> E["Generated Rust Integration Tests"]

    D --> F["Lean Reference Model"]
    F --> G["Invariants and Postconditions"]
    G --> H["Lean Proofs"]
    H --> I["Proof and Axiom Audit"]

    F --> J["Lean Oracle Process"]
    E --> K["proptest and Fixtures"]
    A --> K

    K --> L["Result and Postcondition Comparison"]
    J --> L

    I --> M["CI Gate"]
    L --> M

    M --> N["JSON Report"]
    M --> O["Counterexample Storage and Replay"]
```

Lean-Rust-Bridge explicitly separates verification into three orthogonal layers:

| Verification Layer | What Is Checked | What Passing Proves | Remaining Limits |
|---|---|---|---|
| **Structural Sync** | Selected Rust types/functions match generated Lean definitions and Rust tests | Signatures, field order, and variants match the normalized IR | Does not verify semantic equivalence of function bodies |
| **Formal Verification (Lean Proofs)** | `InitGoal`, `StepGoal`, and transitive axiom closure on the Lean model | Reference model satisfies invariants and postconditions for **all** valid inputs | Assumes specs and preconditions accurately capture product requirements |
| **Conformance Testing (Rust vs. Lean Oracle)** | Regression fixtures (`cases.jsonl`) + `proptest` comparing Rust against the Lean oracle | Rust outputs and postconditions matched Lean on **all executed** inputs | Does not formally prove the Rust code or cover unexecuted inputs/other build configs |

**Trust Boundary**: Lean-Rust-Bridge does **not** formally prove the Rust implementation itself. The trusted computing base consists of the Lean kernel, allowed standard axioms, compilers, runtimes, the IR/code generator, the JSON Lines codec, the test runner, and the execution environment.

---

## Walkthrough Example: Bounded Counter (`0..3`)

### 1. Annotated Rust Target

Target types and the transition function are marked with standard doc-comment directives (avoiding custom proc-macro attributes in the MVP) and must be `pub` with `Clone` and `Debug`:

```rust
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State { pub count: u8 }

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event { Inc, Dec }

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error { Full, Empty }

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}
```

### 2. Lean Reference Model Contract

From the extracted IR, Lean-Rust-Bridge generates the types and `Step` alias, while the developer provides `initial`, `inv`, `step`, `post`, and proves `init_ok` and `step_ok`:

```lean
abbrev Step := State → Event → Except Error State
-- User-provided definitions in Spec:
-- initial : State
-- inv     : State → Bool
-- step    : Step
-- post    : State → Event → Except Error State → Bool

-- Generated Goals:
def validResult (r : Except Error State) : Bool :=
  match r with
  | .ok t    => inv t
  | .error _ => true

def InitGoal : Prop := inv initial = true

def StepGoal : Prop :=
  ∀ (s : State) (e : Event), inv s = true →
    validResult (step s e) = true ∧ post s e (step s e) = true
```

### 3. Type mapping

| Rust | Lean 4 | Wire and model constraints |
|---|---|---|
| `bool` | `Bool` | JSON boolean |
| `u8`, `u16`, `u32`, `u64` | `UInt8`, `UInt16`, `UInt32`, `UInt64` | Unsigned base-10 string in JSON Lines; out-of-range values rejected |
| `i8`, `i16`, `i32`, `i64` | `Int8`, `Int16`, `Int32`, `Int64` | Canonical signed decimal strings with width checks |
| `Option<T>` | `Option T` | Explicit `None` or `Some` tag |
| `Vec<T>` | `List T` | Length-bounded JSON array |
| `String` | `String` | UTF-8 string bounded in bytes |
| Named `struct` | `structure` | All fields `pub`, non-empty |
| `enum` | `inductive` | Unit, tuple, or named payloads, including in event enums |
| `Result<T, E>` | `Except E T` | Top-level transition return type only (note reversed type parameter order) |

### 4. Generated & User-Managed Layout

| Path | Managed By | Contents |
|---|---|---|
| `spec/Generated/Counter.lean` | `sync` | Generated Lean types, `Step`, and JSON codecs |
| `spec/Models/Counter.lean` | User | `initial`, `inv`, `step`, and `post` definitions |
| `spec/Generated/Goals.lean` | `sync` | Imports `Models`; defines `validResult`, `InitGoal`, `StepGoal` |
| `spec/Proofs/Counter.lean` | User | Imports `Goals`; proves `init_ok` and `step_ok` |
| `spec/Generated/Audit.lean` | `sync` | Imports `Proofs`; type-checks goals and audits transitive axioms |
| `spec/Generated/Oracle.lean` | `sync` | Imports `Goals`; stdio JSON Lines oracle server |
| `tests/lean_bridge_generated.rs` | `gen-tests` | `proptest` strategies, oracle client, comparisons, counterexample capture |
| `lean-bridge/cases.jsonl` | User | Independent regression inputs and expected results |
| `target/lean-bridge/` | Runtime output | Per-run JSON reports, saved counterexamples, and audit artifacts |

---

## CLI, Configuration, and CI Integration

### CLI Commands

| Command | Status | Behavior |
|---|---|---|
| `lean-bridge init --lean-version VERSION` | Implemented (`P1-1`) | Initializes Lake configuration, pins exact `4.34.1` toolchain, and emits starter `lean-bridge.toml` (protects existing files) |
| `lean-bridge sync [--check]` | Implemented (`P1-2`, `P1-3`) | Extracts Rust AST (`syn`), computes Normalized IR + `SHA-256`, generates Lean `4.34.1` modules and starter `Models`/`Proofs` (`--check` fails `Exit 1` on drift without writing) |
| `lean-bridge gen-tests [--check]` | Implemented (`P1-5b`) | Generates deterministic `tests/lean_bridge_generated.rs` from IR and Lean API contracts (`--check` fails `Exit 1` on drift) |
| `lean-bridge verify [--format human\|json\|junit] [--seed U64]` | Implemented (`P1-6a`, `P2-7`) | Runs `--check` gates, builds Lean audit & oracle via Lake, executes proof/axiom audit, builds & runs Rust tests (`random`, `auto`, or `exhaustive`), checks case counts, and outputs coverage + domain-scope telemetry |
| `lean-bridge verify diff BASELINE CURRENT` | Implemented | Compares saved verification reports by target and identifies changed conditions and comparable regressions |
| `lean-bridge-mcp --project DIR` | Implemented | Exposes sync checks, verification reports, and counterexample replay to a local MCP client |
| `lean-bridge mutate --plan PLAN --format json` | Implemented | Runs isolated Rust source changes against the same Lean reference and records detections and survivors |
| `lean-bridge replay FILE [--format human\|json]` | Implemented (`P1-6b`) | Re-runs sync/audit gates and executes a single saved counterexample against the current build without mutating the source `case.json` |
| `lean-bridge lean-repro FILE` | Implemented (`P2-5b`) | Prints a Lean snippet for inspecting a saved counterexample. Use `replay` to rerun it against the current Rust build. |
| `lean-bridge spec-guard --base-ref REF [--allow-approved-spec-changes] [--format human\|json]` | Implemented (`P2-6`) | Detects unauthorized changes to `Models/`, `cases.jsonl`, config, Cargo/build TCB, and CI workflows (`Exit 8`), enforces generated-file drift (`Exit 1`), blocks Lean `initialize`/`@[init]`, surfaces weakening signals, and requires audit (`Exit 2`) on `Proofs/` or generated changes |

See [coding agent integration](docs/AI_INTEGRATION.md) for the Lean authoring Skill and MCP setup.

Save JUnit XML from standard output with `lean-bridge verify --format junit > verify.xml`.
See [Lean counterexample reproduction](docs/OPERATIONS.md#lean-counterexample-reproduction)
for how to run the snippet from `lean-repro`.

### Sample Configuration (`lean-bridge.toml`)

```toml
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
mode = "random"              # "random" (default), "auto", or "exhaustive"
exhaustive_threshold = 100000
proptest_cases = 1000
max_rejects = 10000
seed = 42
oracle_timeout_ms = 5000
test_timeout_ms = 120000
```

### Exit Codes

| Exit Code | Classification |
|---:|---|
| `0` | Success (in `verify`, all gates passed) |
| `1` | Generated artifact drift (missing, extra, or hand-edited generated files) |
| `2` | Lean build failure, missing/ill-typed `InitGoal`/`StepGoal`, or disallowed axiom/`sorryAx` |
| `3` | Conformance counterexample, postcondition violation, captured Rust panic, or fixture mismatch |
| `4` | Invalid configuration, unsupported Rust syntax/directive, or invalid regression fixtures |
| `5` | Rust integration test compilation failure |
| `6` | Missing toolchain, oracle IPC/timeout/EOF error, or missing audit/completion record |
| `7` | Excess `proptest` rejections, zero executed tests, or insufficient valid test cases |
| `8` | `spec-guard` policy violation (unapproved edit to protected spec/TCB/governance file or disallowed Lean initializer) |

### AI Coding Agent Workflow

When paired with AI coding agents, keep `spec/Models/`, `spec/Proofs/`, and `lean-bridge/cases.jsonl` protected from edits by the implementation agent so the agent cannot weaken the verification oracle to make a broken Rust patch pass:

```mermaid
flowchart TD
    A["Human Approves Specification"] --> B["Lean Model and Proofs"]
    B --> C["AI Agent Edits Rust Code"]
    C --> D["lean-bridge verify"]
    D --> E{"All Gates Pass?"}
    E -->|Yes| F["Human Review and Merge"]
    E -->|No| G["Counterexample and Diagnostic JSON"]
    G --> H["AI Agent Fixes Rust Implementation"]
    H --> D
```

---

## Ideal Use Cases

Lean-Rust-Bridge initially targets **deterministic, single-output state machines**, including:
- Autonomous mobile robot (AMR) task state machines and zone mutual-exclusion logic
- Task schedulers and dependency-ordering engines
- Financial balance, order-state, and margin-consistency rules
- Distributed protocol and event-ordering state transitions

*(Future phases plan to add a relational specification mode for problems with multiple valid outputs, such as dispatch optimization.)*

---

## Roadmap

- **v0.0.1 (Phase 0 — Technical Validation) ✅**: End-to-end bounded counter PoC (live persistent JSON Lines oracle, goal type-checking, transitive axiom & `@[implemented_by]`/`@[csimp]` audit, Cargo test invocation, and latency breakdown in [`docs/PHASE0_REPORT.md`](docs/PHASE0_REPORT.md)).
- **v0.1.0 (Phase 1 — MVP) ✅**: `init`, `syn` AST extraction + Normalized IR, deterministic `sync [--check]`, `gen-tests [--check]`, hardened IPC & Lean codecs, `proptest` conformance runner, `verify`, `replay`, standalone reference [`examples/counter/`](examples/counter/README.md), acceptance suite `A01`–`A10`, Linux/macOS CI + cross-OS `A09` verification + nightly seed workflow, and [`docs/OPERATIONS.md`](docs/OPERATIONS.md).
- **v0.2.0 (Phase 2 — Scope Expansion)**: `spec-guard` approved-spec protection (`P2-6` ✅ with [`docs/templates/CODEOWNERS`](docs/templates/CODEOWNERS) & [`.github/workflows/spec-guard.yml`](.github/workflows/spec-guard.yml)), coverage telemetry & auto-exhaustive mode (`P2-7` ✅), [AMR task FSM demo](examples/amr-task-fsm/README.md), multiple targets, `Option`, signed integers, bounded collections, constructive state generators, event sequences with trace shrinking, JUnit XML, Lean counterexample snippets, and [mutation testing](docs/MUTATION_TESTING.md).
- **v0.3.0 (Phase 3 — Performance Optimization)**: Oracle request batching and an optional typed, restricted Lean-to-Rust expression transpiler validated via differential testing.
- **v0.4.0 (Verification Effectiveness)**: [Compare saved verification reports](docs/SPEC.md#compare-verification-reports), run [mutation plans](docs/MUTATION_TESTING.md) against supported Rust targets, and [evaluate conformance on Ratatui](research/ratatui-list/README.md).

---

## Documentation

- [`docs/OPERATIONS.md`](docs/OPERATIONS.md) — Installation, CI/CD Workflows (Linux/macOS, `A09`, Nightly), and AI Agent Spec Governance
- [`docs/PROTOCOL_V1.md`](docs/PROTOCOL_V1.md) — JSON Lines v1 Oracle IPC Protocol & Record Schemas
- [`examples/counter/README.md`](examples/counter/README.md) — Standalone Bounded Counter (`0..=3`) Reference Project
- [`docs/PHASE0_REPORT.md`](docs/PHASE0_REPORT.md) — Phase 0 Technical Validation Report & Benchmarks
- [`docs/SPEC.md`](docs/SPEC.md) — Functional Specification v0.2 (Japanese)
- [`docs/COMMENTS.md`](docs/COMMENTS.md) — Architecture Design Review & Notes (Japanese)

---

## License

This project is licensed under the [MIT License](LICENSE).
