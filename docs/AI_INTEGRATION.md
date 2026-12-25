# Use Lean-Rust-Bridge with a coding agent

Use the [authoring Skill](../.agents/skills/lean-bridge-authoring/SKILL.md) to draft a Lean model and its proofs for review. Copy the whole `lean-bridge-authoring/` directory to your client's Skill directory so the proof templates stay with it. The Skill uses the existing Lean and Rust tools and can run without MCP.

Use the [verification Skill](../.agents/skills/verify-lean-bridge/SKILL.md) in this repository to exercise the actual CLI and MCP binaries in an isolated example project.

## Connect a local MCP client

Build both binaries from the repository root.

```sh
cargo build --locked -p lean-bridge
```

Register a stdio server in your MCP client. Use the full binary path and point `--project` at the directory containing the target project's `lean-bridge.toml`.

```json
{
  "command": "/path/to/Lean-Rust-Bridge/target/debug/lean-bridge-mcp",
  "args": ["--project", "/path/to/verified-project"]
}
```

The server runs Cargo, Lake, and project code with your account's permissions. Launch it for a trusted project and give it the same toolchain environment as the CLI. Calls run serially and use synchronous MCP tool requests. Allow enough client time for the project's builds and tests. Close the pipe to the server's stdin to stop the server after the outstanding response.

## MCP contract

The server implements the MCP tools capability over newline-delimited JSON-RPC on stdio. It accepts protocol versions `2025-11-25` and `2025-06-18`, and offers `2025-11-25` for other requests. Send `initialize` followed by `notifications/initialized` before discovering tools with `tools/list`. [MCP lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle) · [MCP tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools) · [stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)

| Tool | Arguments | CLI operation |
| --- | --- | --- |
| `sync_check` | None | `lean-bridge sync --check` |
| `verify` | Optional string `target` | `lean-bridge verify --format json` with optional `--target` |
| `replay` | String `case_file` | `lean-bridge replay FILE --format json` |

Set `case_file` to the report's `replay_file`. Relative paths resolve from the project directory. Absolute paths must also resolve to a regular file inside the project. Replay loads the entire case file before validating its schema. The server uses the launch project's default configuration for every call.

Each tool result returns these fields in `structuredContent` and includes the same object as a JSON text content block.

| Field | Meaning |
| --- | --- |
| `exit_code` | CLI exit code, or `null` if the tool rejected the arguments before running the CLI |
| `report` | The CLI verification or replay report as a JSON object, or `null` when no JSON report exists |
| `stdout` | CLI text output when there is no parsed report |
| `stderr` | CLI diagnostics written to standard error |
| `error` | Adapter error message or `null` |

Check `isError` and the CLI verdict. A nonzero CLI exit sets `isError` and preserves the report, including conformance failures. For a multi-target verification run, inspect `report.targets` for each target's verdict and counterexample.

## Use a counterexample to check a fix

1. Call `sync_check` to check generated Lean definitions for drift.
2. Call `verify` and inspect the failed stage. When the report has a counterexample, compare `input`, `expected`, and `actual`. For an aggregate report, read these fields from the affected target's report.
3. For `FIXTURE_MODEL_MISMATCH`, compare the target report’s `counterexample.fixture_expected` with its top-level `expected` and send the discrepancy to the specification owner. Apply the following steps to Rust implementation defects.
4. Correct the Rust implementation under the reviewed contract, then call `replay` with `{"case_file":"<replay_file from the report>"}`. Verify that the replay report says `resolved: true`.
5. Run `verify` again to check all gates. Keep the reports for review.

Verification and replay create build and run artifacts. The existing `verify` proof and axiom audit stays mandatory. Keep human CODEOWNER approval and the [spec-guard workflow](OPERATIONS.md#4-ai-coding-agent-governance--specification-protection) for protected specification, fixture, build, and governance changes.
