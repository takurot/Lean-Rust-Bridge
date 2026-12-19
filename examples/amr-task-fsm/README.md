# AMR task state machine

This example checks a dispatch task for an autonomous mobile robot against a Lean reference model. A task starts in `Idle`. Each transition preserves its dispatch priority on a scale of 0 to 9.

| State | Event | Next state |
| --- | --- | --- |
| Idle | Assign | Assigned |
| Assigned | Start | Executing |
| Executing | Pause | Paused |
| Paused | Resume | Executing |
| Executing | Complete | Completed |
| Executing or Paused | Fail | Failed |
| Assigned, Executing, or Paused | Cancel | Cancelled |

`Completed`, `Failed`, and `Cancelled` reject every event with `TerminalTask`. `Assigned`, `Executing`, and `Paused` reject another `Assign` with `AlreadyActive`. Every other transition returns `InvalidTransition`.

The [Lean postcondition](spec/Models/AmrTask.lean) checks each outcome independently of the model's `step` function. The [proof](spec/Proofs/AmrTask.lean) covers all phase and event pairs for every priority that satisfies the invariant. The [fixtures](lean-bridge/cases.jsonl) cover successful transitions and the forbidden operations. Property tests vary the phase, event, and priority.

## Verify the example

Install the [pinned Lean toolchain](spec/lean-toolchain) and build the CLI from the repository root.

```sh
cargo build --locked -p lean-bridge
./target/debug/lean-bridge sync --check --config examples/amr-task-fsm/lean-bridge.toml
./target/debug/lean-bridge gen-tests --check --config examples/amr-task-fsm/lean-bridge.toml
./target/debug/lean-bridge verify --format json --config examples/amr-task-fsm/lean-bridge.toml
```

Expect exit 0 after the Lean audit, fixtures, and 1,000 valid property tests. The example has a standalone Cargo lockfile. Run `lean-bridge verify` to supply the oracle required by its generated integration tests.

## Reproduce a double-assignment regression

From the repository root, run the demo with Python 3.

```sh
python3 examples/amr-task-fsm/demo.py ./target/debug/lean-bridge
```

The demo prints the temporary project path and leaves its JSON reports there. It copies the example before changing any source. Set `LEAN_BRIDGE_TEST_TMPDIR` to an existing directory if you want the artifacts on a specific volume.

1. The demo runs `verify` with the configured seed and checks exit 0.
2. It changes Rust so a robot task in `Executing` accepts another `Assign` at priority 2 or higher. The fixed fixtures still pass. Property testing returns exit 3 and saves a smaller failing priority in `target/lean-bridge/run-*/case.json`.
3. It replays that file and checks that the classification remains `RESULT_TAG_MISMATCH`.
4. It restores the Rust transition and replays the same file. Exit 0 and `resolved: true` confirm the repair. The demo checks that the IR, configuration, Lean model, Lean proof, and fixtures retain their original fingerprints.


Pass `--promote` to the demo to preview and append the reviewed
`AlreadyActive` expectation in the temporary copy. The demo checks that
the new fixture catches the bad transition before the random tests run and
passes after correction.
