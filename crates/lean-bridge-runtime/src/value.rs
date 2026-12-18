//! Canonical value model and conformance comparison for Rust <-> Lean v1 IPC.

use crate::protocol::{WirePayloadEnum, WireResult, WireUnitEnum};
use serde::ser::{SerializeMap, Serializer};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;

/// Typed canonical runtime value shared across Rust implementations and Lean oracle responses.
///
/// Intentionally does not derive untyped `Deserialize` so caller schemas cannot accept
/// ambiguous integer widths without an explicit typed codec.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CanonicalValue {
    Bool(bool),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    Text(String),
    Sequence(Vec<CanonicalValue>),
    Struct(BTreeMap<String, CanonicalValue>),
    Enum {
        tag: String,
        value: Option<Box<CanonicalValue>>,
    },
}

impl CanonicalValue {
    /// Converts this value into a canonical `serde_json::Value` with string-encoded integers.
    pub fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::U8(n) => serde_json::Value::String(n.to_string()),
            Self::U16(n) => serde_json::Value::String(n.to_string()),
            Self::U32(n) => serde_json::Value::String(n.to_string()),
            Self::U64(n) => serde_json::Value::String(n.to_string()),
            Self::I8(n) => serde_json::Value::String(n.to_string()),
            Self::I16(n) => serde_json::Value::String(n.to_string()),
            Self::I32(n) => serde_json::Value::String(n.to_string()),
            Self::I64(n) => serde_json::Value::String(n.to_string()),
            Self::Text(s) => serde_json::Value::String(s.clone()),
            Self::Sequence(items) => {
                serde_json::Value::Array(items.iter().map(Self::to_json_value).collect())
            }
            Self::Struct(fields) => {
                let mut map = serde_json::Map::with_capacity(fields.len());
                for (k, v) in fields {
                    map.insert(k.clone(), v.to_json_value());
                }
                serde_json::Value::Object(map)
            }
            Self::Enum { tag, value } => {
                let mut map = serde_json::Map::with_capacity(if value.is_some() { 2 } else { 1 });
                map.insert("tag".to_owned(), serde_json::Value::String(tag.clone()));
                if let Some(payload) = value {
                    map.insert("value".to_owned(), payload.to_json_value());
                }
                serde_json::Value::Object(map)
            }
        }
    }
}

impl Serialize for CanonicalValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::U8(n) => serializer.serialize_str(&n.to_string()),
            Self::U16(n) => serializer.serialize_str(&n.to_string()),
            Self::U32(n) => serializer.serialize_str(&n.to_string()),
            Self::U64(n) => serializer.serialize_str(&n.to_string()),
            Self::I8(n) => serializer.serialize_str(&n.to_string()),
            Self::I16(n) => serializer.serialize_str(&n.to_string()),
            Self::I32(n) => serializer.serialize_str(&n.to_string()),
            Self::I64(n) => serializer.serialize_str(&n.to_string()),
            Self::Text(s) => serializer.serialize_str(s),
            Self::Sequence(items) => items.serialize(serializer),
            Self::Struct(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (k, v) in fields {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
            Self::Enum { tag, value } => {
                let len = if value.is_some() { 2 } else { 1 };
                let mut map = serializer.serialize_map(Some(len))?;
                map.serialize_entry("tag", tag)?;
                if let Some(payload) = value {
                    map.serialize_entry("value", payload)?;
                }
                map.end()
            }
        }
    }
}

/// Canonical `Result<T, E>` / `Except E T` value encoding `{"ok": ...}` or `{"err": ...}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalResult {
    Ok(CanonicalValue),
    Err(CanonicalValue),
}

impl CanonicalResult {
    /// Converts this result into its wire `serde_json::Value` representation.
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut map = serde_json::Map::with_capacity(1);
        match self {
            Self::Ok(v) => {
                map.insert("ok".to_owned(), v.to_json_value());
            }
            Self::Err(e) => {
                map.insert("err".to_owned(), e.to_json_value());
            }
        }
        serde_json::Value::Object(map)
    }

    fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }
}

impl Serialize for CanonicalResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            Self::Ok(v) => map.serialize_entry("ok", v)?,
            Self::Err(e) => map.serialize_entry("err", e)?,
        }
        map.end()
    }
}

/// Converts a Rust or wire value into [`CanonicalValue`].
pub trait ToCanonicalValue {
    fn to_canonical_value(&self) -> CanonicalValue;
}

impl<T: ToCanonicalValue + ?Sized> ToCanonicalValue for &T {
    fn to_canonical_value(&self) -> CanonicalValue {
        (*self).to_canonical_value()
    }
}

impl ToCanonicalValue for CanonicalValue {
    fn to_canonical_value(&self) -> CanonicalValue {
        self.clone()
    }
}

impl ToCanonicalValue for bool {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::Bool(*self)
    }
}

impl ToCanonicalValue for u8 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::U8(*self)
    }
}

impl ToCanonicalValue for u16 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::U16(*self)
    }
}

impl ToCanonicalValue for u32 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::U32(*self)
    }
}

impl ToCanonicalValue for u64 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::U64(*self)
    }
}

impl ToCanonicalValue for i8 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::I8(*self)
    }
}

impl ToCanonicalValue for i16 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::I16(*self)
    }
}

impl ToCanonicalValue for i32 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::I32(*self)
    }
}

impl ToCanonicalValue for i64 {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::I64(*self)
    }
}

impl ToCanonicalValue for WireUnitEnum {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::Enum {
            tag: self.tag.clone(),
            value: None,
        }
    }
}

impl<V: ToCanonicalValue> ToCanonicalValue for WirePayloadEnum<V> {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::Enum {
            tag: self.tag.clone(),
            value: Some(Box::new(self.value.to_canonical_value())),
        }
    }
}

/// Converts a Rust or wire transition result into [`CanonicalResult`].
pub trait ToCanonicalResult {
    fn to_canonical_result(&self) -> CanonicalResult;
}

impl<T: ToCanonicalResult + ?Sized> ToCanonicalResult for &T {
    fn to_canonical_result(&self) -> CanonicalResult {
        (*self).to_canonical_result()
    }
}

impl ToCanonicalResult for CanonicalResult {
    fn to_canonical_result(&self) -> CanonicalResult {
        self.clone()
    }
}

impl<T: ToCanonicalValue, E: ToCanonicalValue> ToCanonicalResult for WireResult<T, E> {
    fn to_canonical_result(&self) -> CanonicalResult {
        match self {
            WireResult::Ok(v) => CanonicalResult::Ok(v.to_canonical_value()),
            WireResult::Err(e) => CanonicalResult::Err(e.to_canonical_value()),
        }
    }
}

/// Machine-readable conformance failure classification (`ExitCode::ConformanceFailure` = 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConformanceFailureCode {
    ResultTagMismatch,
    ResultValueMismatch,
    InvariantViolation,
    PostconditionViolation,
}

impl ConformanceFailureCode {
    /// Stable uppercase identifier used in diagnostics and machine-readable reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResultTagMismatch => "RESULT_TAG_MISMATCH",
            Self::ResultValueMismatch => "RESULT_VALUE_MISMATCH",
            Self::InvariantViolation => "INVARIANT_VIOLATION",
            Self::PostconditionViolation => "POSTCONDITION_VIOLATION",
        }
    }
}

impl fmt::Display for ConformanceFailureCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured mismatch details captured on conformance failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConformanceMismatch {
    pub code: ConformanceFailureCode,
    pub expected: CanonicalResult,
    pub actual: CanonicalResult,
    pub actual_valid: bool,
    pub post: bool,
}

/// Result of comparing an oracle transition outcome with the Rust implementation outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConformanceComparison {
    Match,
    Mismatch(ConformanceMismatch),
}

impl ConformanceComparison {
    /// Returns `true` when the Rust result matches the oracle result, invariant, and postcondition.
    pub fn is_match(&self) -> bool {
        matches!(self, Self::Match)
    }

    /// Returns the classification code when comparison failed.
    pub fn failure_code(&self) -> Option<ConformanceFailureCode> {
        match self {
            Self::Match => None,
            Self::Mismatch(m) => Some(m.code),
        }
    }
}

/// Compares two [`CanonicalResult`] values (`Ok` vs `Err` tag, then inner value) without
/// oracle `inv` or `post` flags.
///
/// On mismatch, `actual_valid` and `post` in [`ConformanceMismatch`] are populated with `true`
/// placeholders because only the transition results were compared. Use [`compare_outcome`] when
/// `actual_valid` and `post` signals from a `check` response are available.
pub fn compare_results(
    expected: &CanonicalResult,
    actual: &CanonicalResult,
) -> ConformanceComparison {
    compare_outcome(expected, actual, true, true)
}

/// Compares `expected` and `actual` along with oracle `actual_valid` and `post` flags using
/// strict precedence: `RESULT_TAG_MISMATCH` -> `RESULT_VALUE_MISMATCH` -> `INVARIANT_VIOLATION` ->
/// `POSTCONDITION_VIOLATION`.
pub fn compare_outcome(
    expected: &CanonicalResult,
    actual: &CanonicalResult,
    actual_valid: bool,
    post: bool,
) -> ConformanceComparison {
    let code = if expected.is_ok() != actual.is_ok() {
        Some(ConformanceFailureCode::ResultTagMismatch)
    } else if expected != actual {
        Some(ConformanceFailureCode::ResultValueMismatch)
    } else if !actual_valid {
        Some(ConformanceFailureCode::InvariantViolation)
    } else if !post {
        Some(ConformanceFailureCode::PostconditionViolation)
    } else {
        None
    };

    match code {
        None => ConformanceComparison::Match,
        Some(code) => ConformanceComparison::Mismatch(ConformanceMismatch {
            code,
            expected: expected.clone(),
            actual: actual.clone(),
            actual_valid,
            post,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(count: u64) -> CanonicalValue {
        let mut fields = BTreeMap::new();
        fields.insert("z_flag".to_owned(), CanonicalValue::Bool(true));
        fields.insert("count".to_owned(), CanonicalValue::U64(count));
        CanonicalValue::Struct(fields)
    }

    #[test]
    fn canonical_value_and_result_serialize_deterministically() {
        let state = sample_state(9_007_199_254_740_993);
        let serialized = serde_json::to_string(&state).unwrap();
        assert_eq!(serialized, r#"{"count":"9007199254740993","z_flag":true}"#);
        assert_eq!(serde_json::to_value(&state).unwrap(), state.to_json_value());

        let unit_ev = WireUnitEnum {
            tag: "Inc".to_owned(),
        }
        .to_canonical_value();
        assert_eq!(serde_json::to_string(&unit_ev).unwrap(), r#"{"tag":"Inc"}"#);

        let payload_ev = WirePayloadEnum {
            tag: "Add".to_owned(),
            value: 42u16,
        }
        .to_canonical_value();
        assert_eq!(
            serde_json::to_string(&payload_ev).unwrap(),
            r#"{"tag":"Add","value":"42"}"#
        );
        assert_eq!(
            serde_json::to_value(&payload_ev).unwrap(),
            payload_ev.to_json_value()
        );

        let wire_res: WireResult<u8, WireUnitEnum> = WireResult::Err(WireUnitEnum {
            tag: "Full".to_owned(),
        });
        let can_res = wire_res.to_canonical_result();
        assert_eq!(
            serde_json::to_string(&can_res).unwrap(),
            r#"{"err":{"tag":"Full"}}"#
        );
        assert_eq!(
            can_res.to_json_value(),
            serde_json::to_value(&can_res).unwrap()
        );
    }

    #[test]
    fn compare_outcome_enforces_exact_precedence() {
        let ok1 = CanonicalResult::Ok(CanonicalValue::U8(1));
        let ok2 = CanonicalResult::Ok(CanonicalValue::U8(2));
        let err_full = CanonicalResult::Err(CanonicalValue::Enum {
            tag: "Full".to_owned(),
            value: None,
        });

        assert_eq!(
            compare_outcome(&ok1, &ok1, true, true),
            ConformanceComparison::Match
        );

        // Precedence 1: tag mismatch beats value diff, !actual_valid, and !post
        assert_eq!(
            compare_outcome(&ok1, &err_full, false, false).failure_code(),
            Some(ConformanceFailureCode::ResultTagMismatch)
        );
        assert_eq!(
            ConformanceFailureCode::ResultTagMismatch.to_string(),
            "RESULT_TAG_MISMATCH"
        );

        // Precedence 2: value mismatch beats !actual_valid and !post
        assert_eq!(
            compare_outcome(&ok1, &ok2, false, false).failure_code(),
            Some(ConformanceFailureCode::ResultValueMismatch)
        );
        assert_eq!(
            ConformanceFailureCode::ResultValueMismatch.as_str(),
            "RESULT_VALUE_MISMATCH"
        );

        // Precedence 3: invariant violation beats !post when values match
        assert_eq!(
            compare_outcome(&ok1, &ok1, false, false).failure_code(),
            Some(ConformanceFailureCode::InvariantViolation)
        );
        assert_eq!(
            ConformanceFailureCode::InvariantViolation.as_str(),
            "INVARIANT_VIOLATION"
        );

        // Precedence 4: postcondition violation when values match and invariant holds
        assert_eq!(
            compare_outcome(&ok1, &ok1, true, false).failure_code(),
            Some(ConformanceFailureCode::PostconditionViolation)
        );
        assert_eq!(
            ConformanceFailureCode::PostconditionViolation.as_str(),
            "POSTCONDITION_VIOLATION"
        );

        // compare_results uses placeholders true/true
        match compare_results(&ok1, &ok2) {
            ConformanceComparison::Mismatch(m) => {
                assert_eq!(m.code, ConformanceFailureCode::ResultValueMismatch);
                assert!(m.actual_valid);
                assert!(m.post);
            }
            ConformanceComparison::Match => panic!("expected mismatch"),
        }
    }
}
