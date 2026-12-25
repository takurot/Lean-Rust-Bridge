# Verify through MCP

## Sub-features

- Initialize a local session and list the verification tools.
- Receive a structured verification report from the real server.

## How to get to it (user POV)

Register `lean-bridge-mcp --project DIR` as a stdio server and call `verify` with the desired target.

## Driving it with stdio

Run from the repository root against the scratch project.

```sh
cat > "$LRB_EVIDENCE/mcp-requests.jsonl" <<'JSON'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"verify-lean-bridge","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"verify","arguments":{"target":"Counter"}}}
JSON

CARGO_TARGET_DIR="$LRB_PROJECT/target" "$LRB_MCP" --project "$LRB_PROJECT" \
	< "$LRB_EVIDENCE/mcp-requests.jsonl" \
	> "$LRB_EVIDENCE/mcp-responses.jsonl" 2> "$LRB_EVIDENCE/mcp.stderr"
jq -es 'map(.id) == [1,2,3] and
	.[0].result.protocolVersion == "2025-11-25" and
	(.[1].result.tools | map(.name) | sort) == ["replay","sync_check","verify"] and
	.[2].result.isError == false and
	(.[2].result.structuredContent | .exit_code == 0 and
	 .report.target == "Counter" and .report.passed and .report.audit.passed)' \
	"$LRB_EVIDENCE/mcp-responses.jsonl"
```

## Gotchas

In a live client, wait for the initialization response before sending `notifications/initialized`. A verification report can contain a counterexample even when the MCP result has `isError: true`.
