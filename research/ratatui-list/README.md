# Ratatui list navigation evaluation

This experiment measures what Lean-Rust-Bridge adds to a fixed subset of Ratatui's
existing tests. It invokes the production widget and state machine on synthetic
lists. Ratatui is a Rust terminal UI library. Its list selection is deterministic
and can be rendered into a buffer without a terminal, which keeps the adapter small.

## Scope and sources

- The historical revision is the direct parent of the fix. The upstream issue
  and PR document how default navigation could leave an out-of-range index
  before the next render. [Historical revision](https://github.com/ratatui/ratatui/commit/ecfd84e22aef9862a2d43940daa40dbd49b4085e), [fixed revision](https://github.com/ratatui/ratatui/commit/0b1cb6364dc76f8e827b2c417a43a3411c38dcd2), [issue #2421](https://github.com/ratatui/ratatui/issues/2421), [PR #2943](https://github.com/ratatui/ratatui/pull/2943).
- The script fetches Ratatui's public MIT-licensed checkout and retains its
  license. The adapter uses synthetic strings and needs no external dataset.
  [Upstream license](https://github.com/ratatui/ratatui/blob/0b1cb6364dc76f8e827b2c417a43a3411c38dcd2/LICENSE).
- The probe covers default clamp navigation immediately after rendering an
  unchanged list with zero to three items. Initial selection is empty or in
  bounds. Selection uses one-based encoding with zero for no selection.
  The adapter exposes the library result, including out-of-range indices.
  It uses an in-memory buffer, so terminal I/O is outside the evaluation.
  Wrap mode, changes to the list between renders, and longer event traces are
  also outside scope.

## Paired comparison

The baseline is Ratatui's existing `list::state::tests` module. The byte-identical
test module is checked before each run by SHA-256. The comparison excludes
rendering tests, including the upstream regression test changed by the fix.
The historical rendering test explicitly encoded the then-current out-of-range
behavior. The fixed version asserts the repaired behavior. The measured
baseline is a stable subset of upstream tests and the comparison cannot establish
benefit over the complete upstream suite or its newer rendering regression.

Every row runs this same native suite and the same Bridge model, proof, cases,
seed 42, and exhaustive domain. The clean fixed revision is the positive
control. The historical row runs the actual upstream parent. Two artificial
edits each start from the fixed revision and change just one upstream behavior.

| Revision or edit | Purpose | Native suite | Native plus Bridge |
| --- | --- | --- | --- |
| Fixed revision | Clean control | 65 passed | Passed, 10 exhaustive inputs |
| Historical parent | Actual historical behavior | 65 passed | Detected, empty list with Next |
| Skip item | Artificial state update change | 22 failed | Detected, Next from first of three items |
| Inflated count | Artificial boundary change | 65 passed | Detected, empty list with Next |

A native test failure or verified Bridge counterexample counts as detection.
Compilation failures, pipeline errors, and incomplete input execution are
inconclusive. A change that passes both is a miss. For the one historical
revision, native tests alone missed the failure and Bridge detected it. For the
two artificial changes, native tests detected one and the combined run detected
both. The combined run had zero misses and zero inconclusive results across
these three rows. All three Bridge detections were verified fixture value
mismatches. The initial clean run verified 10 valid transitions exhaustively.
[Measured outcomes](results.json).

## Reproduce

Build the Bridge CLI in the repository. Run the experiment without another
Cargo or Lake build on the same host. It uses one Cargo build job and one
native test thread. Set `LEAN_BRIDGE_TEST_TMPDIR` to the directory you use for temporary builds.
Give this run a new output directory and keep it for the raw reports.

```sh
cargo build --locked -p lean-bridge
python3 -B research/ratatui-list/reproduce.py \
  --bridge target/debug/lean-bridge \
  --output "${LEAN_BRIDGE_TEST_TMPDIR:?}/ratatui-evaluation-run"
```

The script needs Git, Python 3, the Rust toolchain, network access to fetch
Ratatui and Cargo dependencies, and the Lean toolchain pinned in the probe.
It uses the checked-in probe lockfile and upstream locked tests. It saves the
upstream diffs, console logs, verify JSON, tool versions, and results in
`summary.json`.
The recorded wall times describe a serial invocation on one host. The first
paired row starts with an empty build target. Warm timing compares the unchanged
native suite to the additional wall time of Bridge after one uncounted warmup.

The maintenance step expands the contract to `First` by applying
[`first.patch`](first.patch), regenerating and verifying. It exercises both a
nonempty list and an empty list, for 20 exhaustive transition inputs in total.
The generic finite-domain proof handles the new event using its existing case
split.

## Cost and limits

The initial adapter, model, proof, and fixtures took about 65 seconds to
author in one timed edit. Authoring time for the Lean files alone was
unmeasured. The first locked Bridge verification took 110.0 seconds with an
empty probe cache after the first native build. The `First` change took about
17 seconds to edit, plus 64.5 seconds for verification after regeneration.
Its audit and all 20 valid transition inputs passed.

On the same Apple Silicon macOS host with 8 GiB of RAM, Rust 1.99.0, and Lean
4.34.1, three warm native runs took 0.88 to 1.46 seconds. The additional Bridge
command took 8.91 to 11.00 seconds, with a median of 9.56 seconds. Each run
reused the build outputs and included Lean proof audit and exhaustive Rust
conformance. This is the extra elapsed time for the CI command on this host.
Hosted runner overhead, isolated human authoring or review time, and broader
Ratatui behavior were unmeasured. [Run data](results.json).

A bounded, deterministic decision with an independently expressible contract
fits this method. Native regression tests remain a direct way to keep a known
counterexample covered. The experiment measures additional detection for the
stated test subset and domain.
