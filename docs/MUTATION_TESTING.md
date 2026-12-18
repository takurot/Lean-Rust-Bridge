# Mutation testing the counter

The mutation harness measures whether the counter's conformance suite detects four
deliberate changes to its Rust transition. It tests each mutation against the
same audited Lean reference and runs `lean-bridge verify` with seed 42.

From the repository root, build the CLI and run the harness with Python 3 and
the pinned Lean toolchain installed.

```sh
cargo build --locked -p lean-bridge
python3 scripts/mutation_score.py --lean-bridge target/debug/lean-bridge
```

The harness copies the counter into a temporary directory and verifies the
unmodified baseline before applying the mutants. Each mutant starts with the
original Rust source and changes one unique match. The mutations return an
early `Full` error, leave the state unchanged on decrement, return the wrong
error on decrement at zero, and make the upper bound inclusive.

The JSON report on stdout gives the mutation score as `detected` over
`applied`. The reference suite detects all four mutants. Each detection
reports the `fixtures` or `proptest` stage and the conformance failure code.
A successful verification of a mutant marks it as `survived` and emits a
warning on stderr. A failed baseline, unapplied mutation, invalid report,
build failure, or other verification error aborts with a nonzero exit code
and produces no score.

## Show a surviving mutant

```sh
python3 scripts/mutation_score.py --lean-bridge target/debug/lean-bridge --weak-demo
```

The synthetic profile uses a permissive `post`, keeps the two count-zero
fixtures, and samples states with counts in `0..=1`. The inclusive upper-bound
mutant survives because neither the fixtures nor the 1,000 generated inputs
exercise increment at count three. The stale-state mutant is still detected
by proptest. The harness prints the executed case counts for survivors and
warns about the coverage gap. The checked-in model, proofs, and fixtures are
untouched.

The oracle compares actual results against Lean `step` on every tested input.
Weakening `post` alone therefore leaves that comparison in place. To detect the
surviving mutant in the synthetic profile, add the count-three increment
fixture from the reference suite or include count three in the generation
range.

Run the harness's classification and mutation-application unit tests with
`python3 -B -m unittest discover -s scripts`.
