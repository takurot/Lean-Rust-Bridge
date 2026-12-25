---
name: lean-bridge-authoring
description: Draft Lean 4 reference models and proofs for a Lean-Rust-Bridge target. Use when proposing or reviewing initial, inv, step, post, init_ok, or step_ok.
---

# Draft a Lean reference model and proof

Work in a review branch or disposable worktree. Treat model, proof, and fixture changes as proposals until the project owner reviews them.

1. Read the target's `lean-bridge.toml`, Rust types and transition, existing model and proofs, and expected cases. Inventory valid states and the expected result for each event, including rejected transitions and numeric boundaries. Ask the owner about ambiguous behavior before encoding it.
2. Draft `initial`, `inv`, `step`, and `post` in the target's `spec/Models/` module. Use the generated types and `Step` signature. Define `post` from the intended behavior and independently reviewed expectations. Check successful outputs and the exact errors for rejected transitions.
3. Import `Generated.Goals` in the target's `spec/Proofs/` module. Prove `init_ok : InitGoal` and `step_ok : StepGoal`. Use the [proof patterns](references/proof-patterns.md) to choose finite case analysis or bounded arithmetic.
4. Run `lean-bridge sync --check` and `lean-bridge gen-tests --check`. If an intentional contract change requires new generated files, regenerate them with the CLI and review the diff. Keep hand-written changes out of generated files.
5. Run `lean-bridge verify --format json`. Check the proof and axiom audit, then check the Rust conformance verdict. For a counterexample, inspect the reported input, expected outcome, and actual outcome. Pass `replay_file` to `lean-bridge replay FILE --format json` after correcting the proposed implementation. Keep incomplete proofs visible as failures.
6. Before delivery, record the intended behavior, the changed transition cases, and the verification output for the reviewer. Run the project's spec-guard workflow. Obtain human CODEOWNER approval for protected changes on the final revision before using the approved-change path.

Keep the existing invariant, postcondition, independent fixtures, generated goals, and audit requirements in force while debugging. If a requirement needs to change, explain the behavior change and request review. The Lean proof covers the reference model. Rust conformance covers the inputs that ran.

See [the verification contract](https://github.com/takurot/Lean-Rust-Bridge/blob/main/docs/SPEC.md) and [specification protection](https://github.com/takurot/Lean-Rust-Bridge/blob/main/docs/OPERATIONS.md#4-ai-coding-agent-governance--specification-protection).
