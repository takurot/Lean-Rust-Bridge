---
name: verify-lean-bridge
description: Verify Lean-Rust-Bridge through its production CLI and MCP stdio server. Use to reproduce managed-file drift, proof audit failures, or counterexample replay with reviewable evidence.
---

# Verify Lean-Rust-Bridge

## Launch

Start a dedicated shell with `bash -e` in the repository root. Run the following sections in that shell with Rust, Python 3, jq, and the repository's pinned Lean toolchain available. Set `LEAN_BRIDGE_TEST_TMPDIR` to the absolute path of the host's test scratch directory. Use a new scratch project per run and serialize Cargo and Lake builds on low-memory hosts.

```sh
export CARGO_BUILD_JOBS=1
LRB_REPO=$(git rev-parse --show-toplevel) || exit
CARGO_TARGET_DIR="$LRB_REPO/target" cargo build --locked -p lean-bridge || exit
LRB_CLI="$LRB_REPO/target/debug/lean-bridge"
LRB_MCP="$LRB_REPO/target/debug/lean-bridge-mcp"
mkdir -p "${LEAN_BRIDGE_TEST_TMPDIR:?Set the test scratch directory}"
LRB_SCRATCH=$(mktemp -d "$LEAN_BRIDGE_TEST_TMPDIR/lrb-verify.XXXXXXXX")
LRB_EVIDENCE=$(mktemp -d "$LEAN_BRIDGE_TEST_TMPDIR/lrb-evidence.XXXXXXXX")
LRB_PROJECT="$LRB_SCRATCH/counter"

python3 - "$LRB_REPO" "$LRB_PROJECT" <<'PY'
import json
import pathlib
import shutil
import sys

repo, project = map(pathlib.Path, sys.argv[1:])
shutil.copytree(repo / "examples/counter", project,
                ignore=shutil.ignore_patterns("target", ".lake", ".DS_Store"))
manifest = project / "Cargo.toml"
source = manifest.read_text(encoding="utf-8")
relative = '"../../crates/lean-bridge-runtime"'
assert source.count(relative) == 1, "Counter runtime dependency changed"
runtime = json.dumps(str(repo / "crates/lean-bridge-runtime"), ensure_ascii=False)
manifest.write_text(source.replace(relative, runtime), encoding="utf-8")
PY
```

The CLI starts per invocation. The MCP server is ready for tools once it answers `initialize` and receives `notifications/initialized`.

## Doctor

Run the real binary against the copied project. Check `passed` and inspect any warning or unverified check before driving a feature.

```sh
"$LRB_CLI" --version > "$LRB_EVIDENCE/version.txt"
(
	cd "$LRB_PROJECT" || exit
	"$LRB_CLI" doctor --format json
) > "$LRB_EVIDENCE/doctor.json"
jq -e '.passed and .exit_code == 0' "$LRB_EVIDENCE/doctor.json"
```

## Drive

Choose a journey from the [feature map](features/README.md). Run commands against `LRB_PROJECT` and record which feature you exercised. Use the clean Counter project for a passing baseline. For a negative control, make the specified change only in the scratch copy.

## Evidence

Keep commands, exit codes, and outputs in `LRB_EVIDENCE`. A verification proof needs a JSON verdict and the expected stage outcomes. A replay proof needs the source run ID and the replay verdict. Copy any referenced `case.json` to the evidence directory before cleanup.

## Cleanup

Finish the active command. A stdio run fed from a file exits when it reaches end of input. Remove only the scratch directory created in Launch. Confirm the evidence remains readable.

```sh
case "$LRB_SCRATCH" in
	"$LEAN_BRIDGE_TEST_TMPDIR"/lrb-verify.*) rm -rf -- "$LRB_SCRATCH" ;;
	*) printf '%s\n' "Unknown scratch directory" >&2; false ;;
esac
test -s "$LRB_EVIDENCE/doctor.json"
printf '%s\n' "$LRB_EVIDENCE"
```

## Helpers

The Launch block prepares a locked Counter fixture. The feature recipes drive the built binaries directly. For the automated MCP journey, run `cargo test --locked -p lean-bridge --test cli_mcp`.
