# Bounded Counter Reference Example (`examples/counter`)

Reference implementation of the `0..=3` bounded counter from [`docs/SPEC.md`](../../docs/SPEC.md) (§3, §4.1, §4.2, §5, §8).

## Domain & Arithmetic Contract (`docs/SPEC.md` §3 / §4.2)

- **State**: `State { count: u8 }`, initial value `0`, invariant `inv(s) := s.count <= 3`.
- **Events**: `Event::Inc`, `Event::Dec`.
- **Errors**: `Error::Full`, `Error::Empty`.
- **Overflow / Underflow Policy**: Pre-checked boundaries return typed domain errors (`Error::Full` when `count >= 3`, `Error::Empty` when `count == 0`). Rust uses explicit `checked_add(1)` / `checked_sub(1)` in [`src/counter.rs`](src/counter.rs); Lean widens to `Nat` via `.toNat` in [`spec/Models/Counter.lean`](spec/Models/Counter.lean) `post`. Panics are never converted to `Err`.
- **Postcondition Rule**: `Spec.post` encodes each row of SPEC §3 as an if-and-only-if condition without calling `Spec.step`.
- **Fixed Regression Cases**: [`lean-bridge/cases.jsonl`](lean-bridge/cases.jsonl) covers all 8 valid `(count ∈ 0..=3, event ∈ {Inc, Dec})` inputs explicitly.

## Verification Commands

From the repository root (after building `lean-bridge` with `cargo build -p lean-bridge --locked`):

```sh
./target/debug/lean-bridge sync --check --config examples/counter/lean-bridge.toml
./target/debug/lean-bridge gen-tests --check --config examples/counter/lean-bridge.toml
./target/debug/lean-bridge verify --format json --config examples/counter/lean-bridge.toml
```

If `lean-bridge verify` produces a counterexample artifact (`target/lean-bridge/run-<id>/case.json`):

```sh
./target/debug/lean-bridge replay examples/counter/target/lean-bridge/run-<id>/case.json --config examples/counter/lean-bridge.toml
```

> **Note on plain `cargo test` (`docs/SPEC.md` §8):** This crate is intentionally excluded from the root Cargo workspace because `tests/lean_bridge_generated.rs` requires the compiled Lean oracle environment managed by `lean-bridge verify`. Running plain `cargo test` inside `examples/counter` without oracle configuration fails the integration harness with explicit guidance; run `cargo test --lib` for unit tests only or `lean-bridge verify` for full conformance verification.
