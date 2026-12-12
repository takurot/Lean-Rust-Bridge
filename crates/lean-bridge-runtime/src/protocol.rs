//! JSON Lines v1 wire protocol types for Rust <-> Lean oracle communication.

use serde::{Deserialize, Serialize};

/// Current JSON Lines protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum permitted JSON Line length in bytes (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Startup handshake request sent by the Rust runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandshakeRequest {
    pub v: u32,
    pub id: u64,
    pub op: String,
    pub target: String,
    pub ir_digest: String,
}

impl HandshakeRequest {
    /// Creates a v1 handshake request with `id = 0`.
    pub fn new(target: impl Into<String>, ir_digest: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id: 0,
            op: "handshake".to_owned(),
            target: target.into(),
            ir_digest: ir_digest.into(),
        }
    }
}

/// Startup handshake response returned by the Lean oracle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandshakeResponse {
    pub v: u32,
    pub id: u64,
    pub ok: bool,
    pub target: String,
    pub ir_digest: String,
}

/// State-validity check request (`validate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateRequest<S> {
    pub v: u32,
    pub id: u64,
    pub op: String,
    pub state: S,
}

/// State-validity response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateResponse {
    pub v: u32,
    pub id: u64,
    pub valid: bool,
}

/// Transition evaluation and comparison request (`check`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequest<S, E, R> {
    pub v: u32,
    pub id: u64,
    pub op: String,
    pub state: S,
    pub event: E,
    pub actual: R,
}

/// Transition evaluation and comparison response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckResponse<R> {
    pub v: u32,
    pub id: u64,
    pub valid: bool,
    pub expected: R,
    #[serde(rename = "expectedValid")]
    pub expected_valid: bool,
    #[serde(rename = "expectedPost")]
    pub expected_post: bool,
    #[serde(rename = "actualValid")]
    pub actual_valid: bool,
    pub post: bool,
}

/// Wire representation of a unit-only enum (`{"tag": "<Variant>"}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireUnitEnum {
    pub tag: String,
}

/// Wire representation of `Result<T, E>` / `Except E T` requiring exactly one of `ok` or `err`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WireResult<T, E> {
    #[serde(rename = "ok")]
    Ok(T),
    #[serde(rename = "err")]
    Err(E),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strict_json::{parse_strict, StrictJsonError};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CounterWireState {
        count: String,
    }

    #[test]
    fn wire_result_accepts_exclusive_ok_or_err_and_rejects_both_or_neither() {
        let ok_json = r#"{"ok":{"count":"1"}}"#;
        let parsed: WireResult<CounterWireState, WireUnitEnum> = parse_strict(ok_json).unwrap();
        assert_eq!(
            parsed,
            WireResult::Ok(CounterWireState { count: "1".into() })
        );

        let err_json = r#"{"err":{"tag":"Full"}}"#;
        let parsed: WireResult<CounterWireState, WireUnitEnum> = parse_strict(err_json).unwrap();
        assert_eq!(parsed, WireResult::Err(WireUnitEnum { tag: "Full".into() }));

        let both = r#"{"ok":{"count":"1"},"err":{"tag":"Full"}}"#;
        assert!(matches!(
            parse_strict::<WireResult<CounterWireState, WireUnitEnum>>(both),
            Err(StrictJsonError::Schema(_))
        ));

        let neither = r#"{}"#;
        assert!(matches!(
            parse_strict::<WireResult<CounterWireState, WireUnitEnum>>(neither),
            Err(StrictJsonError::Schema(_))
        ));
    }

    #[test]
    fn check_response_rejects_unknown_and_duplicate_fields() {
        let valid = r#"{"v":1,"id":2,"valid":true,"expected":{"err":{"tag":"Full"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":false}"#;
        let resp: CheckResponse<WireResult<CounterWireState, WireUnitEnum>> =
            parse_strict(valid).unwrap();
        assert!(resp.valid);
        assert!(!resp.post);

        let extra = r#"{"v":1,"id":2,"valid":true,"expected":{"err":{"tag":"Full"}},"expectedValid":true,"expectedPost":true,"actualValid":true,"post":false,"extra":1}"#;
        assert!(matches!(
            parse_strict::<CheckResponse<WireResult<CounterWireState, WireUnitEnum>>>(extra),
            Err(StrictJsonError::Schema(_))
        ));
    }
}
