# Check managed files

## Sub-features

- Detect drift in generated Lean definitions.
- Check the generated Rust test harness.

## How to get to it (user POV)

Run `lean-bridge sync --check` and `lean-bridge gen-tests --check` in a configured project.

## Driving it with the CLI

```sh
(
	set -eu
	cd "$LRB_PROJECT"
	status=0
	{
		"$LRB_CLI" sync --check &&
			"$LRB_CLI" gen-tests --check
	} > "$LRB_EVIDENCE/sync-clean.log" 2>&1 || status=$?
	printf '%s\n' "$status" > "$LRB_EVIDENCE/sync-clean.exit"
	test "$status" -eq 0

	printf '\n-- verification drift control\n' >> spec/Generated/Counter.lean
	cp spec/Generated/Counter.lean "$LRB_EVIDENCE/counter-drift.lean"
	status=0
	"$LRB_CLI" sync --check > "$LRB_EVIDENCE/sync-drift.log" 2>&1 || status=$?
	printf '%s\n' "$status" > "$LRB_EVIDENCE/sync-drift.exit"
	test "$status" -eq 1
	cmp spec/Generated/Counter.lean "$LRB_EVIDENCE/counter-drift.lean"
)
```

## Gotchas

Use a fresh scratch copy for subsequent features. This journey leaves the generated file with intentional drift.
