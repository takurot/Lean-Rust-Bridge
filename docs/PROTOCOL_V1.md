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
| Struct | `{"fieldA":...,"fieldB":...}` | Exact fields only, no duplicates, deterministic key order (`BTreeMap`) in `CanonicalValue` |
| Unit enum | `{"tag":"Variant"}` | `value` key MUST be omitted (`"value": null` MUST be rejected) |
| Payload enum | `{"tag":"Variant","value":<Payload>}` | Single payload under `"value"`, exact keys `["tag","value"]` |
| `Result<T, E>` / `Except E T` | `{"ok":<T>}` or `{"err":<E>}` | Strictly one of `"ok"` or `"err"` |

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
