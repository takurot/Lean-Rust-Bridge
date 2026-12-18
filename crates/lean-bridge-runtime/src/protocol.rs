//! JSON Lines v1 wire protocol types for Rust <-> Lean oracle communication.

use crate::strict_json::StrictJsonError;
use serde::de::{self, DeserializeOwned, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Current JSON Lines protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum permitted JSON Line length in bytes (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Default per-request oracle timeout in milliseconds (matches `VerificationConfig`).
pub const DEFAULT_ORACLE_TIMEOUT_MS: u64 = 5_000;

/// Default total test session timeout in milliseconds (matches `VerificationConfig`).
pub const DEFAULT_TEST_TIMEOUT_MS: u64 = 120_000;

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

/// Wire representation of a single-payload enum variant (`{"tag": "<Variant>", "value": <V>}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WirePayloadEnum<V> {
    pub tag: String,
    pub value: V,
}

/// Wire representation of any enum variant (`{"tag": "<Variant>"}` or `{"tag": "<Variant>", "value": <Value>}`).
///
/// Uses a custom deserializer so an explicit `"value": null` in JSON is preserved as
/// `Some(serde_json::Value::Null)` and rejected by [`WireEnum::expect_unit`], while duplicate
/// or unknown keys remain forbidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireEnum {
    pub tag: String,
    pub value: Option<serde_json::Value>,
}

impl WireEnum {
    /// Constructs a unit enum wire value without a `"value"` key.
    pub fn unit(tag: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            value: None,
        }
    }

    /// Constructs a payload enum wire value carrying `"value"`.
    pub fn payload(tag: impl Into<String>, value: serde_json::Value) -> Self {
        Self {
            tag: tag.into(),
            value: Some(value),
        }
    }

    /// Asserts that this enum has no `"value"` field (including `"value": null`) and returns `tag`.
    pub fn expect_unit(&self) -> Result<&str, StrictJsonError> {
        if self.value.is_some() {
            return Err(StrictJsonError::Schema(format!(
                "unit enum variant '{}' unexpectedly included a 'value' field",
                self.tag
            )));
        }
        Ok(&self.tag)
    }

    /// Asserts that this enum carries `"value"` and decodes it as `T`.
    pub fn expect_payload<T: DeserializeOwned>(&self) -> Result<(&str, T), StrictJsonError> {
        let Some(val) = &self.value else {
            return Err(StrictJsonError::Schema(format!(
                "payload enum variant '{}' missing required 'value' field",
                self.tag
            )));
        };
        let decoded = serde_json::from_value::<T>(val.clone())
            .map_err(|e| StrictJsonError::Schema(e.to_string()))?;
        Ok((&self.tag, decoded))
    }
}

impl Serialize for WireEnum {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = if self.value.is_some() { 2 } else { 1 };
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("tag", &self.tag)?;
        if let Some(value) = &self.value {
            map.serialize_entry("value", value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for WireEnum {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WireEnumVisitor;

        impl<'de> Visitor<'de> for WireEnumVisitor {
            type Value = WireEnum;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a wire enum object with 'tag' and optional 'value'")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut tag: Option<String> = None;
                let mut value: Option<serde_json::Value> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "tag" => {
                            if tag.is_some() {
                                return Err(de::Error::duplicate_field("tag"));
                            }
                            tag = Some(map.next_value()?);
                        }
                        "value" => {
                            if value.is_some() {
                                return Err(de::Error::duplicate_field("value"));
                            }
                            value = Some(map.next_value()?);
                        }
                        other => return Err(de::Error::unknown_field(other, &["tag", "value"])),
                    }
                }

                let tag = tag.ok_or_else(|| de::Error::missing_field("tag"))?;
                Ok(WireEnum { tag, value })
            }
        }

        deserializer.deserialize_map(WireEnumVisitor)
    }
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

    #[test]
    fn dynamic_payload_serializes_and_deserializer_rejects_repeated_members() {
        let wire: WireEnum = parse_strict(r#"{"tag":"Limit","value":null}"#).unwrap();
        assert_eq!(
            serde_json::to_value(&wire).unwrap(),
            serde_json::json!({"tag": "Limit", "value": null}),
        );

        for (input, field) in [
            (r#"{"tag":"A","tag":"B"}"#, "tag"),
            (r#"{"tag":"A","value":null,"value":42}"#, "value"),
        ] {
            let error = serde_json::from_str::<WireEnum>(input).unwrap_err();
            assert!(error
                .to_string()
                .contains(&format!("duplicate field `{field}`")));
        }
    }

    #[test]
    fn wire_enum_and_payload_enum_enforce_unit_null_and_strict_fields() {
        let unit = WireEnum::unit("Inc");
        let json = serde_json::to_string(&unit).unwrap();
        assert_eq!(json, r#"{"tag":"Inc"}"#);
        let decoded: WireEnum = parse_strict(&json).unwrap();
        assert_eq!(decoded.expect_unit().unwrap(), "Inc");
        assert!(matches!(
            decoded.expect_payload::<u8>(),
            Err(StrictJsonError::Schema(_))
        ));

        // Explicit `"value": null` MUST be preserved so expect_unit rejects it
        let unit_with_null: WireEnum = parse_strict(r#"{"tag":"Inc","value":null}"#).unwrap();
        assert_eq!(unit_with_null.value, Some(serde_json::Value::Null));
        assert!(matches!(
            unit_with_null.expect_unit(),
            Err(StrictJsonError::Schema(_))
        ));

        // Payload enum roundtrip and u64_str compatibility
        let ev = WirePayloadEnum {
            tag: "SetLimit".to_owned(),
            value: "9007199254740993".to_owned(),
        };
        let ev_json = serde_json::to_string(&ev).unwrap();
        let ev_dyn: WireEnum = parse_strict(&ev_json).unwrap();
        let (tag, raw) = ev_dyn.expect_payload::<String>().unwrap();
        assert_eq!(tag, "SetLimit");
        assert_eq!(
            crate::strict_json::parse_u64_str(&raw).unwrap(),
            9_007_199_254_740_993
        );

        // Reject missing tag, unknown field, duplicate field
        assert!(parse_strict::<WireEnum>(r#"{"value":1}"#).is_err());
        assert!(parse_strict::<WireEnum>(r#"{"tag":"A","extra":1}"#).is_err());
        assert!(parse_strict::<WireEnum>(r#"{"tag":"A","tag":"B"}"#).is_err());
        assert!(parse_strict::<WireEnum>(r#"{"tag":"A","value":1,"value":2}"#).is_err());
    }
}
