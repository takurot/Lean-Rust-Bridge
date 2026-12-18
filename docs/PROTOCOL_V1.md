# Lean-Rust-Bridge JSON Lines v1 Protocol Specification

> Status: Normative for `PROTOCOL_VERSION = 1` (`crates/lean-bridge-runtime`).
> Companion docs: [docs/SPEC.md](SPEC.md), [docs/PHASE0_REPORT.md](PHASE0_REPORT.md).

This document defines the stdio JSON Lines v1 wire protocol between the Rust
verification runner (`lean-bridge-runtime::oracle::OracleClient`) and a
persistent compiled Lean 4 oracle binary.

---

## 1. Transport and Framing

- **Channel**: OS subprocess stdio (`stdin`: Rust → Lean requests; `stdout`: Lean → Rust responses; `stderr`: human/diagnostic logs drained concurrently and capped at 64 KiB).
- **Encoding**: UTF-8 without BOM. Non-UTF-8 lines fail with `ExitCode::RuntimeOrIpcError` (Exit 6).
- **Framing**: Strictly one JSON object per line, terminated by `\n` (trailing `\r` before `\n` is stripped on read).
- **Line size limit**: `MAX_LINE_BYTES = 1_048_576` (1 MiB, excluding the line terminator). Requests or responses exceeding `config.max_line_bytes` fail immediately (`OracleError::LineTooLong`, Exit 6).

---

## 2. Strict JSON Parsing Rules

Every line received from the oracle MUST satisfy all checks in
`lean_bridge_runtime::strict_json`:

1. **Syntactically valid JSON** with no trailing tokens after the root value.
2. **Maximum nesting depth**: `MAX_JSON_DEPTH = 128` across nested objects/arrays.
3. **No duplicate object keys** at any nesting depth (checked prior to `serde` struct decoding).
4. **No unknown fields**: all protocol frames and `Wire*` decoders reject unknown object keys.

Signed model fields and payloads use JSON strings matching `0` or `-?[1-9][0-9]*`.
The decoder checks the declared integer width before constructing the value.
For example, an `i64` accepts `"-9223372036854775808"` and rejects `"-0"`, `"+1"`, and `"9223372036854775808"`.

`Option<T>` uses `{"tag":"None"}` or `{"tag":"Some","value":...}`.
The `Some` value uses the codec for `T`, including when `T` is itself an option.
An option field must be present, and JSON null is not an option encoding.

---

## 3. Envelope, Versioning, and Request IDs

- Every request and response carries:
  - `"v": 1` (`u32`, `PROTOCOL_VERSION`). Any other value fails with `VersionMismatch` (Exit 6).
  - `"id": <u64>`:
    - `"handshake"` always uses `id = 0`.
    - Subsequent requests (`validate`, `check`) use strictly monotonic `u64` IDs starting at `1` (overflow fails rather than wrapping).
    - Every response MUST echo the exact `id` of its in-flight request; otherwise the client fails with `IdMismatch` (Exit 6).
- Requests are processed strictly sequentially (one in-flight request at a time).

---

## 4. Operations

### 4.1 `handshake`

Sent immediately after spawning the oracle binary.

Request:
```json
{"v":1,"id":0,"op":"handshake","target":"Counter","ir_digest":"<digest>"}
```

Response:
```json
{"v":1,"id":0,"ok":true,"target":"Counter","ir_digest":"<digest>"}
```

Validation:
- `ok` MUST be `true`.
- `target` MUST equal `config.target`.
- `ir_digest` MUST equal `config.ir_digest` (the runtime treats `ir_digest` as an opaque non-empty identifier string so both Phase 0 strings like `"phase0-counter-v1"` and Phase 1 64-char SHA-256 hex digests validate identically).

### 4.2 `validate`

Evaluates the Lean invariant predicate `inv` on `state`.

Request:
```json
{"v":1,"id":1,"op":"validate","state":{"count":"0"}}
```

Response:
```json
{"v":1,"id":1,"valid":true}
```

### 4.3 `check`

Evaluates `inv state`, `step state event`, `validResult expected`, `post state event expected`, `validResult actual`, and `post state event actual`.

Request:
```json
{"v":1,"id":2,"op":"check","state":{"count":"0"},"event":{"tag":"Inc"},"actual":{"ok":{"count":"1"}}}
```

Response:
```json
{"v":1,"id":2,"valid":true,"expected":{"ok":{"count":"1"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":true}
```

#### Self-Consistency Checks (Exit 6)

Before performing Rust conformance comparison, the client verifies oracle self-consistency:
1. If `valid == false` → `OracleError::InvalidStateOnCheck` (Exit 6; caller passed an invalid pre-state).
2. If `!expectedValid || !expectedPost` → `OracleError::ExpectedModelInconsistency` (Exit 6; Lean reference `step` violated its own invariant or postcondition).

#### Conformance Comparison Precedence (Exit 3)

Once self-consistency passes, `actual` vs `expected` is compared in strict precedence order (first failure wins):

1. `RESULT_TAG_MISMATCH` (`ok` vs `err` disagrees)
2. `RESULT_VALUE_MISMATCH` (`expected != actual` with identical outer tag)
3. `INVARIANT_VIOLATION` (`actualValid == false`)
4. `POSTCONDITION_VIOLATION` (`post == false`)

If all four pass, the transition conforms (`ConformanceComparison::Match`).

---

## 5. Wire Value Codecs

| Type | Wire JSON | Constraints |
|---|---|---|
| `bool` | `true` / `false` | JSON boolean only |
| `u8`, `u16`, `u32`, `u64` | `"0"`, `"1"`, `"18446744073709551615"` | Canonical base-10 ASCII string matching `0` or `[1-9][0-9]*`; no leading zeros (`"01"`), no sign (`"+1"`, `"-1"`), no whitespace/underscores, no JSON numbers (prevents IEEE-754 `2^53` precision loss) |
| Bounded `Vec<T>` | JSON array | Each element uses its own codec. Reject more than the configured number of elements. |
| Bounded `String` | JSON string | Count UTF-8 bytes after decoding escapes. Reject invalid UTF-8 and sizes above the configured maximum. |
| Struct | `{"fieldA":...,"fieldB":...}` | Exact fields only, no duplicates, deterministic key order (`BTreeMap`) in `CanonicalValue` |
| Unit enum | `{"tag":"Variant"}` | `value` key MUST be omitted (`"value": null` MUST be rejected) |
| Payload enum | `{"tag":"Variant","value":<Payload>}` | Payload under `"value"`, exact keys `["tag","value"]` |
| `Result<T, E>` / `Except E T` | `{"ok":<T>}` or `{"err":<E>}` | Strictly one of `"ok"` or `"err"` |

For a unary tuple variant `Code(u8)`, `value` is the scalar or model payload itself.
A multi-field tuple variant `Tune(u8, bool)` uses
`{"tag":"Tune","value":{"_0":"1","_1":true}}`. Numbered keys follow declaration order.
A named variant `Limit { level: u8, retry: bool }` uses
`{"tag":"Limit","value":{"level":"1","retry":true}}`.
Both record forms require all declared payload fields and reject extra fields and arrays.
The Lean constructor takes the payload values as positional arguments in declaration order.
These rules also apply when the enum is the transition's event type.

> Compatibility note: Unit-only Phase 0 enums (`WireUnitEnum`) continue to encode as `{"tag":"Variant"}`; generic/mixed enums use `WireEnum` / `WirePayloadEnum<V>`.

---

## 6. Timeouts, Fault Isolation, and Shutdown

- **Default per-request timeout**: `DEFAULT_ORACLE_TIMEOUT_MS = 5_000` (5 seconds), matching `VerificationConfig::default().oracle_timeout_ms`.
- **Default session/test budget**: `DEFAULT_TEST_TIMEOUT_MS = 120_000` (120 seconds), matching `VerificationConfig::default().test_timeout_ms`.
- **Per-operation wait budget**: `op_timeout = min(config.timeout, test_timeout.saturating_sub(elapsed))`.
  - If `remaining == 0` or `remaining < config.timeout || total_elapsed >= test_timeout` on timeout, returns `OracleError::TestTimeout`.
  - Otherwise returns `OracleError::Timeout`.
- **Poison & Reap**: Any fatal IPC, write, timeout, EOF, or protocol/self-consistency error kills and reaps the child process, joins the reader/stderr threads, captures bounded `stderr` after reaping, and marks the client `poisoned` so subsequent calls fail cleanly instead of reading a desynchronized stream.
- **Graceful shutdown**: `OracleClient::shutdown()` closes `stdin`, polls `try_wait()` up to `min(config.timeout, 2s)`, and kills/reaps returning `ErrorKind::TimedOut` if the child fails to exit cleanly within the grace period.

---

## 7. Artifact Record Schemas (`completion.json`, `case.json`, `verify.json`)

### 7.1 `CaseStage` (`case.json`)

Counterexample records (`CounterexampleRecord.stage`) identify which verification phase triggered the failure:
- `"fixtures"`: Regression fixtures loaded from `target.cases_file`.
- `"proptest"`: Randomized property-based testing (`mode = "random"` or `mode = "auto"` fallback).
- `"exhaustive"`: Streaming full-domain scan within `[generation.ranges]` (`mode = "exhaustive"` or `mode = "auto"` at/below `exhaustive_threshold`).
- `"trace"`: Randomized event sequences. Each original or shrunk input stores the
  starting state in `state` and an envelope in `event`. The envelope has exactly
  `events` (a nonempty array of wire events), `on_error` (`"keep_state"` or `"stop"`),
  `failed_step` (a zero-based index into `events`), and `step_state` (the wire state
  immediately before the failing step).

For trace runs, `random_valid_cases_executed` counts accepted sequences and
`random_rejected_cases` counts invalid starting states. Event and result counts
include the single-step fixtures and all executed trace steps outside shrinking.
The harness omits `coverage` because its denominators describe single-step inputs.

### 7.2 `CompletionRecord` (`completion.json`) & `verify.json` `conformance`

In addition to `fixture_cases_executed`, `random_valid_cases_executed`, and `random_rejected_cases`, `CompletionRecord` and `verify.json` (`conformance`) carry additive `#[serde(default)]` fields for exhaustive execution and coverage telemetry:

- `exhaustive_valid_cases_executed` (`usize`): Valid `(state, event)` inputs verified in streaming exhaustive mode (`0` in `random` mode).
- `exhaustive_rejected_cases` (`usize`): Pairs skipped during streaming exhaustive enumeration because `inv(state)` returned `false` (`0` in `random` mode).
- `coverage` (`Option<CoverageReport>`): Computed on harness completion when `CoverageSpec` is present (`null` on early failure before the execution phase).
  - `total_valid_cases_executed` (`usize`): Total valid `(state, event)` executions across fixture, random, and exhaustive phases (including duplicate random draws).
  - `unique_states` (`usize`), `unique_inputs` (`usize`): Distinct pre-states and `(state, event)` pairs encountered among valid cases.
  - `states`, `events`, `transitions`, `errors`, `boundaries` (`CoverageDimension`):
    - `covered` (`usize`), `total` (`Option<String>`, `u128` decimal string; `null` when structurally unbounded or unknown pre-execution), `pct_bps` (`Option<u32>`, floor basis points `0..=10_000`), `pct_display` (`Option<String>`, e.g. `"100.00%"`).
    - Boundary points evaluate per-field boundary values within `[generation.ranges]` (`min`, `min+1`, `max-1`, `max`, canonical integer powers such as `{0, 1, 255, 256, 65535, 65536}` and JS safe-integer boundaries for `u64`, plus `true`/`false` for booleans; `total` is `null` if no finite boundary targets are configured).
  - `error_counts` (`BTreeMap<String, usize>`): Per-variant hit counts for `Result::Err` outputs observed from the Rust implementation under test.
  - `domain_scope` (`DomainScope`):
    - `requested_mode` (`"random" | "auto" | "exhaustive"`), `effective_mode` (`"random" | "exhaustive"`), `exhaustive_threshold` (`u64` canonical decimal string), `fallback_reason` (`Option<String>`).
    - `configured_state_space`, `configured_event_space`, `configured_input_space`, `valid_state_space_in_domain`, `valid_input_space_in_domain` (`Option<String>`, exact `u128` decimal strings when finite & non-overflowing).
    - `configured_ranges` (`BTreeMap<String, [String; 2]>`), `unbounded_fields` (`Vec<String>`).
    - `exhaustive_within_configured_domain` (`bool`): `true` **only** when `effective_mode == "exhaustive"` AND verification completed cleanly (`Exit 0`).
    - `scope_disclaimer` (`String`): Explicit reminder that percentages and `exhaustive_within_configured_domain` apply **only** to `[generation.ranges]` and that values outside configured bounds or `inv`-rejected states remain unverified.
