# Measure conformance with intentional Rust changes

Build the CLI and use the checked-in plans from the repository root:

```sh
cargo build --locked -p lean-bridge
target/debug/lean-bridge mutate --format json --workspace-root . \
  --config examples/counter/lean-bridge.toml \
  --plan examples/counter/mutations/verification.toml --seed 42
target/debug/lean-bridge mutate --format json --workspace-root . \
  --config examples/amr-task-fsm/lean-bridge.toml \
  --plan examples/amr-task-fsm/mutations/verification.toml --seed 42
```

A plan uses schema version 1 and lists independent edits to the configured Rust
target source. Each edit has an `id`, an `operator`, an exact `before` anchor and
an `after` replacement. Use a unique anchor inside the transition body. The
operator describes the intended change. Supported values are `boundary`,
`state_update`, `error_kind`, `branch_condition`, and
`transition_destination`. All start from the same source. A missing or
ambiguous anchor is recorded as `not_applicable`. For a multi-target config,
select one target with `--target ID`. The seed defaults to the target's
verification seed.

The command copies the configuration directory by default. Set
`--workspace-root` to a common ancestor when relative Cargo or Lake paths reach
outside that directory. The examples need the repository root because they
depend on the workspace's runtime crate. The temporary directory must be
outside the copy root. The copy omits Git metadata and conventional build and
run output directories. It rejects symlinks and special files. Run only on
trusted Rust and Lean projects. Cargo build scripts and Lake use the invoking
user's permissions, and supported local dependencies must be inside the copy
root.

The command verifies the unmodified copy before changing its Rust source.
The same Lean model, proofs, cases, and seed are used for every mutation. The
original working tree is preserved. Counterexamples in the JSON report
include the input and observed result. To replay a mutant, recreate its one
replacement in a separate copy and run `verify` with the reported seed.

| Status | Meaning |
| --- | --- |
| `detected` | Verify recorded a Rust counterexample. |
| `survived` | Verify passed with the mutant. The report includes its source location and a suggested fixture. |
| `not_applicable` | The source anchor matched zero or multiple times. |
| `uncompilable` | A Rust syntax or compiler diagnostic prevented conformance testing. |
| `execution_error` | A tool, verification gate, or result record prevented a conclusive verdict. |

The score is `detected / (detected + survived)`. The JSON field `score_bps`
uses integer basis points and is null when the denominator is zero. The command
exits 0 when it produced at least one conclusive result and encountered no
execution errors. Survivors are present in the report at exit 0. A failed
baseline, execution error, or empty denominator exits 6. Invalid plans,
unknown target IDs, invalid arguments, and a config outside the copy root exit 4.
An unreadable or uncopyable project exits 6. Inspect individual statuses when
using the score in CI.

## Counter with sparse coverage

The original Counter harness creates a disposable profile with only the two
count-zero fixtures and a generation range of `0..=1`. It can also invoke
the CLI on that profile. The checked-in example and its reference artifacts
stay intact.

```sh
python3 scripts/mutation_score.py --lean-bridge target/debug/lean-bridge --weak-demo --generic
```

The ordinary Counter plan detects all four mutants. In the sparse profile the
inclusive upper-bound change survives because neither the fixtures nor
generated inputs exercise increment at count three. Add the count-three
increment fixture or include count three in the generation range to exercise
that boundary. The Lean oracle compares results on the inputs it executes.

The AMR plan replaces an `AlreadyActive` error with another assignment. The
result includes the counterexample and the stage that detected it.

Run the original Counter harness's Python tests with
`python3 -B -m unittest discover -s scripts`.
