# Lean-Rust-Bridge feature map

Use the [launch and evidence procedure](../SKILL.md) before running a journey.

| Feature | User action | Evidence |
| --- | --- | --- |
| [Managed file checks](sync.md) | Check whether generated files match the Rust contract | Exit codes and preserved drifted file |
| [Verification](verify.md) | Run proofs, audit, and Rust conformance | JSON verdict and audit result |
| [Counterexample replay](replay.md) | Reproduce a reported mismatch | Saved counterexample and linked replay report |
| [MCP integration](mcp.md) | Verify a target through a coding agent | MCP request and response transcript |
