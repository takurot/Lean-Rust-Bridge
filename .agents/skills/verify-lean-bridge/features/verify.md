# Check a target

## Sub-features

- Check Lean goal proofs and the transitive axiom audit.
- Run Rust conformance and report its verdict.

## How to get to it (user POV)

Run `lean-bridge verify --format json --target Counter` in the Counter project.

## Driving it with the CLI

```sh
(
	set -eu
	status=0
	(
		cd "$LRB_PROJECT" || exit
		export CARGO_TARGET_DIR="$LRB_PROJECT/target"
		"$LRB_CLI" verify --format json --target Counter
	) > "$LRB_EVIDENCE/verify.json" 2> "$LRB_EVIDENCE/verify.stderr" || status=$?
	printf '%s\n' "$status" > "$LRB_EVIDENCE/verify.exit"
	test "$status" -eq 0
	jq -e '.target == "Counter" and .passed and .audit.passed and
	       (.conformance.fixture_cases_executed > 0)' "$LRB_EVIDENCE/verify.json"
)
```

## Gotchas

A passing audit confirms the model proofs and permitted axioms. The conformance result covers the Rust inputs that ran.
