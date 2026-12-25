# Replay a counterexample

## Sub-features

- Retrieve a structured failure and its saved input.
- Run the saved input and compare the failure classification.

## How to get to it (user POV)

After verification reports a conformance mismatch, run `lean-bridge replay FILE --format json` with the reported `replay_file`.

## Driving it with the CLI

Use a clean scratch copy. Introduce an incorrect increment only in that copy.

```sh
(
	set -eu
	cd "$LRB_PROJECT"
	export CARGO_TARGET_DIR="$LRB_PROJECT/target"
	python3 - <<'PY'
from pathlib import Path

path = Path("src/counter.rs")
source = path.read_text(encoding="utf-8")
original = "Some(next) => Ok(State { count: next })"
assert source.count(original) == 1, "Counter increment implementation changed"
path.write_text(source.replace(original, "Some(_next) => Ok(State { count: 0 })"),
                encoding="utf-8")
PY
	status=0
	"$LRB_CLI" verify --format json > "$LRB_EVIDENCE/verify-mismatch.json" || status=$?
	printf '%s\n' "$status" > "$LRB_EVIDENCE/verify-mismatch.exit"
	test "$status" -eq 3
	case_file=$(jq -er '.replay_file' "$LRB_EVIDENCE/verify-mismatch.json")
	run_id=$(jq -er '.run_id' "$LRB_EVIDENCE/verify-mismatch.json")
	cp "$case_file" "$LRB_EVIDENCE/case.json"

	status=0
	"$LRB_CLI" replay "$case_file" --format json > "$LRB_EVIDENCE/replay.json" || status=$?
	printf '%s\n' "$status" > "$LRB_EVIDENCE/replay.exit"
	test "$status" -eq 3
	jq -e --arg run_id "$run_id" '.source_run_id == $run_id and
		.resolved == false and .same_failure_classification' "$LRB_EVIDENCE/replay.json"
)
```

## Gotchas

If the Rust implementation changes in the same scratch project between builds, allow 1.1 seconds before writing the file on filesystems with one-second timestamp granularity.
