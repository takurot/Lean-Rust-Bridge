//! Strict JSON validation and canonical integer parsing.

use crate::protocol::{WireEnum, WirePayloadEnum, WireUnitEnum};
use crate::value::{CanonicalValue, ToCanonicalValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use thiserror::Error;

/// Maximum permitted JSON nesting depth.
pub const MAX_JSON_DEPTH: usize = 128;

/// Errors raised during strict JSON validation or integer decoding.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StrictJsonError {
    /// Input is not syntactically valid JSON or contains trailing tokens.
    #[error("invalid JSON syntax: {0}")]
    Syntax(String),
    /// Duplicate key detected in a JSON object.
    #[error("duplicate JSON object key: {0}")]
    DuplicateKey(String),
    /// Nesting depth exceeded `MAX_JSON_DEPTH`.
    #[error("JSON nesting depth exceeded {MAX_JSON_DEPTH}")]
    MaxDepthExceeded,
    /// Deserialization into target schema failed (e.g., unknown or missing field).
    #[error("JSON schema mismatch: {0}")]
    Schema(String),
    /// Integer string violated canonical unsigned base-10 rules or bit-width bounds.
    #[error("invalid canonical unsigned integer string '{value}' for {ty}: {reason}")]
    InvalidUint {
        value: String,
        ty: &'static str,
        reason: String,
    },
    /// Signed integer string violated canonical base-10 rules or bit-width bounds.
    #[error("invalid canonical signed integer string '{value}' for {ty}")]
    InvalidInt { value: String, ty: &'static str },
}

/// Validates JSON strictly without deserializing into a target Rust type.
pub fn validate_strict(input: &str) -> Result<(), StrictJsonError> {
    validate_json_strict(input)
}

/// Validates JSON and returns the source text of each top-level object field.
pub fn strict_object_fields(
    input: &str,
) -> Result<Option<BTreeMap<String, &str>>, StrictJsonError> {
    let mut parser = StrictValidator {
        input,
        pos: 0,
        object_fields: input.trim_start().starts_with('{').then(BTreeMap::new),
    };
    parser.validate()?;
    Ok(parser.object_fields)
}

/// Validates JSON strictly (no duplicate keys, depth <= 128, no trailing data) and deserializes `T`.
pub fn parse_strict<T: DeserializeOwned>(input: &str) -> Result<T, StrictJsonError> {
    validate_json_strict(input)?;
    serde_json::from_str::<T>(input).map_err(|e| StrictJsonError::Schema(e.to_string()))
}

/// Decodes a named wire record using only the JSON object representation.
pub struct ObjectOnlyDeserializer<D>(pub D);

impl<'de, D: Deserializer<'de>> Deserializer<'de> for ObjectOnlyDeserializer<D> {
    type Error = D::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_map(visitor)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

macro_rules! define_decimal_serde_mod {
    ($mod_name:ident, $ty:ty, $parse_fn:ident, $ty_name:literal) => {
        /// Serde helper (`#[serde(with = "...")]`) enforcing canonical decimal string encoding.
        pub mod $mod_name {
            use super::$parse_fn;
            use serde::{de, Deserializer, Serializer};
            use std::fmt;

            pub fn serialize<S: Serializer>(val: &$ty, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&val.to_string())
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(
                deserializer: D,
            ) -> Result<$ty, D::Error> {
                struct CanonicalDecimalVisitor;

                impl<'de> de::Visitor<'de> for CanonicalDecimalVisitor {
                    type Value = $ty;

                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(f, "a canonical base-10 string representing {}", $ty_name)
                    }

                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        $parse_fn(v).map_err(de::Error::custom)
                    }
                }

                deserializer.deserialize_str(CanonicalDecimalVisitor)
            }
        }
    };
}

define_decimal_serde_mod!(u8_str, u8, parse_u8_str, "u8");
define_decimal_serde_mod!(u16_str, u16, parse_u16_str, "u16");
define_decimal_serde_mod!(u32_str, u32, parse_u32_str, "u32");
define_decimal_serde_mod!(u64_str, u64, parse_u64_str, "u64");

/// Validates canonical unsigned base-10 representation (`"0"` or `[1-9][0-9]*`) and parses `u8`.
pub fn parse_u8_str(s: &str) -> Result<u8, StrictJsonError> {
    parse_canonical_uint(s, "u8")
}

/// Validates canonical unsigned base-10 representation and parses `u16`.
pub fn parse_u16_str(s: &str) -> Result<u16, StrictJsonError> {
    parse_canonical_uint(s, "u16")
}

/// Validates canonical unsigned base-10 representation and parses `u32`.
pub fn parse_u32_str(s: &str) -> Result<u32, StrictJsonError> {
    parse_canonical_uint(s, "u32")
}

/// Validates canonical unsigned base-10 representation and parses `u64`.
pub fn parse_u64_str(s: &str) -> Result<u64, StrictJsonError> {
    parse_canonical_uint(s, "u64")
}

fn parse_canonical_int<T: FromStr>(s: &str, ty: &'static str) -> Result<T, StrictJsonError> {
    let magnitude = s.strip_prefix('-').unwrap_or(s);
    let invalid = || StrictJsonError::InvalidInt {
        value: s.to_owned(),
        ty,
    };
    if magnitude.is_empty()
        || !magnitude.bytes().all(|b| b.is_ascii_digit())
        || (magnitude.starts_with('0') && s != "0")
    {
        return Err(invalid());
    }
    s.parse().map_err(|_| invalid())
}

macro_rules! define_signed_codec {
    ($mod_name:ident, $ty:ty, $parse_fn:ident, $ty_name:literal) => {
        /// Parses a canonical signed base-10 string within the target integer range.
        pub fn $parse_fn(s: &str) -> Result<$ty, StrictJsonError> {
            parse_canonical_int(s, $ty_name)
        }
        define_decimal_serde_mod!($mod_name, $ty, $parse_fn, $ty_name);
    };
}

define_signed_codec!(i8_str, i8, parse_i8_str, "i8");
define_signed_codec!(i16_str, i16, parse_i16_str, "i16");
define_signed_codec!(i32_str, i32, parse_i32_str, "i32");
define_signed_codec!(i64_str, i64, parse_i64_str, "i64");

/// A canonical base-10 string codec for integers inside generic wire containers.
pub struct WireDecimal<T>(pub T);

macro_rules! impl_wire_decimal {
    ($($ty:ty => $module:ident),+ $(,)?) => {$(
        impl Serialize for WireDecimal<$ty> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                $module::serialize(&self.0, serializer)
            }
        }
        impl<'de> Deserialize<'de> for WireDecimal<$ty> {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                $module::deserialize(deserializer).map(Self)
            }
        }
    )+};
}

impl_wire_decimal!(
    u8 => u8_str, u16 => u16_str, u32 => u32_str, u64 => u64_str,
    i8 => i8_str, i16 => i16_str, i32 => i32_str, i64 => i64_str,
);

impl<T: ToCanonicalValue> ToCanonicalValue for WireDecimal<T> {
    fn to_canonical_value(&self) -> CanonicalValue {
        self.0.to_canonical_value()
    }
}

/// Explicit tagged option encoding. This type must be present in a containing object.
pub struct WireOption<T>(pub Option<T>);

impl<T: Serialize> Serialize for WireOption<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            None => WireUnitEnum {
                tag: "None".to_owned(),
            }
            .serialize(serializer),
            Some(value) => WirePayloadEnum {
                tag: "Some".to_owned(),
                value,
            }
            .serialize(serializer),
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for WireOption<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let wire = WireEnum::deserialize(deserializer)?;
        match wire.tag.as_str() {
            "None" => wire
                .expect_unit()
                .map(|_| Self(None))
                .map_err(D::Error::custom),
            "Some" => wire
                .expect_payload()
                .map(|(_, value)| Self(Some(value)))
                .map_err(D::Error::custom),
            tag => Err(D::Error::unknown_variant(tag, &["None", "Some"])),
        }
    }
}

impl<T: ToCanonicalValue> ToCanonicalValue for WireOption<T> {
    fn to_canonical_value(&self) -> CanonicalValue {
        match &self.0 {
            None => CanonicalValue::Enum {
                tag: "None".to_owned(),
                value: None,
            },
            Some(value) => CanonicalValue::Enum {
                tag: "Some".to_owned(),
                value: Some(Box::new(value.to_canonical_value())),
            },
        }
    }
}

fn parse_canonical_uint<T: FromStr>(s: &str, ty: &'static str) -> Result<T, StrictJsonError>
where
    T::Err: std::fmt::Display,
{
    if s.is_empty() {
        return Err(StrictJsonError::InvalidUint {
            value: s.to_owned(),
            ty,
            reason: "empty string".to_owned(),
        });
    }
    if s != "0" {
        let bytes = s.as_bytes();
        if bytes[0] == b'0' || !bytes.iter().all(|b| b.is_ascii_digit()) {
            return Err(StrictJsonError::InvalidUint {
                value: s.to_owned(),
                ty,
                reason: "must be \"0\" or base-10 digits without leading zeros or signs".to_owned(),
            });
        }
    }
    s.parse::<T>().map_err(|e| StrictJsonError::InvalidUint {
        value: s.to_owned(),
        ty,
        reason: e.to_string(),
    })
}

fn validate_json_strict(input: &str) -> Result<(), StrictJsonError> {
    StrictValidator {
        input,
        pos: 0,
        object_fields: None,
    }
    .validate()
}

struct StrictValidator<'a> {
    input: &'a str,
    pos: usize,
    object_fields: Option<BTreeMap<String, &'a str>>,
}

impl<'a> StrictValidator<'a> {
    fn validate(&mut self) -> Result<(), StrictJsonError> {
        self.skip_ws();
        self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.input.len() {
            return Err(StrictJsonError::Syntax(format!(
                "unexpected trailing character at byte {}",
                self.pos
            )));
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Result<u8, StrictJsonError> {
        let b = self
            .peek()
            .ok_or_else(|| StrictJsonError::Syntax("unexpected end of JSON input".to_owned()))?;
        self.pos += 1;
        Ok(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<(), StrictJsonError> {
        if depth > MAX_JSON_DEPTH {
            return Err(StrictJsonError::MaxDepthExceeded);
        }
        let b = self
            .peek()
            .ok_or_else(|| StrictJsonError::Syntax("expected JSON value".to_owned()))?;
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(|_| ()),
            b't' => self.expect_bytes(b"true"),
            b'f' => self.expect_bytes(b"false"),
            b'n' => self.expect_bytes(b"null"),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(StrictJsonError::Syntax(format!(
                "unexpected byte 0x{other:02x} at byte {}",
                self.pos
            ))),
        }
    }

    fn parse_object(&mut self, next_depth: usize) -> Result<(), StrictJsonError> {
        if next_depth > MAX_JSON_DEPTH {
            return Err(StrictJsonError::MaxDepthExceeded);
        }
        self.next_byte()?; // '{'
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        let mut keys = HashSet::new();
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(StrictJsonError::Syntax(format!(
                    "expected object string key at byte {}",
                    self.pos
                )));
            }
            let key = self.parse_string()?;
            if !keys.insert(key.clone()) {
                return Err(StrictJsonError::DuplicateKey(key));
            }
            self.skip_ws();
            if self.next_byte()? != b':' {
                return Err(StrictJsonError::Syntax(format!(
                    "expected ':' after key at byte {}",
                    self.pos
                )));
            }
            self.skip_ws();
            let start = self.pos;
            self.parse_value(next_depth)?;
            if let Some(fields) = self.object_fields.as_mut().filter(|_| next_depth == 1) {
                fields.insert(key, &self.input[start..self.pos]);
            }
            self.skip_ws();
            match self.next_byte()? {
                b',' => continue,
                b'}' => return Ok(()),
                other => {
                    return Err(StrictJsonError::Syntax(format!(
                        "expected ',' or '}}' in object, got 0x{other:02x}"
                    )))
                }
            }
        }
    }

    fn parse_array(&mut self, next_depth: usize) -> Result<(), StrictJsonError> {
        if next_depth > MAX_JSON_DEPTH {
            return Err(StrictJsonError::MaxDepthExceeded);
        }
        self.next_byte()?; // '['
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.skip_ws();
            self.parse_value(next_depth)?;
            self.skip_ws();
            match self.next_byte()? {
                b',' => continue,
                b']' => return Ok(()),
                other => {
                    return Err(StrictJsonError::Syntax(format!(
                        "expected ',' or ']' in array, got 0x{other:02x}"
                    )))
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, StrictJsonError> {
        if self.next_byte()? != b'"' {
            return Err(StrictJsonError::Syntax("expected '\"'".to_owned()));
        }
        let mut out = String::new();
        loop {
            let b = self.next_byte()?;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.next_byte()?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.peek() != Some(b'\\') {
                                    return Err(StrictJsonError::Syntax(
                                        "unpaired high surrogate".to_owned(),
                                    ));
                                }
                                self.pos += 1;
                                if self.next_byte()? != b'u' {
                                    return Err(StrictJsonError::Syntax(
                                        "expected \\u for low surrogate".to_owned(),
                                    ));
                                }
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(StrictJsonError::Syntax(
                                        "invalid low surrogate".to_owned(),
                                    ));
                                }
                                let combined = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                let ch = char::from_u32(combined).ok_or_else(|| {
                                    StrictJsonError::Syntax("invalid unicode scalar".to_owned())
                                })?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(StrictJsonError::Syntax(
                                    "unexpected low surrogate".to_owned(),
                                ));
                            } else {
                                let ch = char::from_u32(code as u32).ok_or_else(|| {
                                    StrictJsonError::Syntax("invalid unicode scalar".to_owned())
                                })?;
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(StrictJsonError::Syntax(format!(
                                "invalid escape sequence \\x{esc:02x}"
                            )))
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(StrictJsonError::Syntax(
                        "unescaped control character in string".to_owned(),
                    ))
                }
                ascii if ascii < 0x80 => out.push(ascii as char),
                _ => {
                    let start = self.pos - 1;
                    let ch = self.input[start..]
                        .chars()
                        .next()
                        .expect("current character");
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, StrictJsonError> {
        let mut val: u16 = 0;
        for _ in 0..4 {
            let b = self.next_byte()?;
            let digit = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => {
                    return Err(StrictJsonError::Syntax(
                        "invalid hex digit in \\u escape".to_owned(),
                    ))
                }
            };
            val = (val << 4) | digit as u16;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<(), StrictJsonError> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next_byte()? {
            b'0' => {}
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(StrictJsonError::Syntax(
                    "invalid number integer part".to_owned(),
                ))
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(StrictJsonError::Syntax(
                    "expected digit after decimal point".to_owned(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(StrictJsonError::Syntax(
                    "expected digit in exponent".to_owned(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), StrictJsonError> {
        for &e in expected {
            if self.next_byte()? != e {
                return Err(StrictJsonError::Syntax(format!(
                    "expected literal {}",
                    String::from_utf8_lossy(expected)
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct BoxedCount {
        count: String,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct Nested {
        inner: BoxedCount,
    }

    #[test]
    fn returns_validated_top_level_fields_with_their_original_text() {
        let input = r#" {"\u0069d": 18446744073709551617, "params":{"id":"nested","text":"🚁"}} "#;
        let fields = strict_object_fields(input).unwrap().unwrap();
        assert_eq!(fields["id"], "18446744073709551617");
        assert_eq!(fields["params"], r#"{"id":"nested","text":"🚁"}"#);
        assert!(strict_object_fields("[{}]").unwrap().is_none());
        assert!(strict_object_fields(r#"{"id":1,"\u0069d":2}"#).is_err());
        assert!(strict_object_fields(r#"{"id":1}def"#).is_err());
    }

    #[test]
    fn rejects_duplicate_keys_top_level_and_nested() {
        let top = r#"{"count":"1","count":"2"}"#;
        assert!(matches!(
            parse_strict::<BoxedCount>(top),
            Err(StrictJsonError::DuplicateKey(k)) if k == "count"
        ));

        let escaped = r#"{"count":"1","\u0063ount":"2"}"#;
        assert!(matches!(
            parse_strict::<BoxedCount>(escaped),
            Err(StrictJsonError::DuplicateKey(k)) if k == "count"
        ));

        let unicode = r#"{"🚁":1,"\uD83D\uDE81":2}"#;
        assert!(matches!(
            parse_strict::<serde_json::Value>(unicode),
            Err(StrictJsonError::DuplicateKey(k)) if k == "🚁"
        ));

        let nested = r#"{"inner":{"count":"1","count":"2"}}"#;
        assert!(matches!(
            parse_strict::<Nested>(nested),
            Err(StrictJsonError::DuplicateKey(k)) if k == "count"
        ));
    }

    #[test]
    fn rejects_depth_over_limit_and_trailing_tokens() {
        let open = "[".repeat(MAX_JSON_DEPTH + 1);
        let close = "]".repeat(MAX_JSON_DEPTH + 1);
        let deep = format!("{open}1{close}");
        assert_eq!(
            parse_strict::<serde_json::Value>(&deep),
            Err(StrictJsonError::MaxDepthExceeded)
        );

        let trailing = r#"{"count":"1"} extra"#;
        assert!(matches!(
            parse_strict::<BoxedCount>(trailing),
            Err(StrictJsonError::Syntax(_))
        ));
    }

    #[test]
    fn strict_parser_classifies_malformed_literals_numbers_and_objects() {
        let nested_object = format!(
            "{}null{}",
            "{\"nested\":".repeat(MAX_JSON_DEPTH + 1),
            "}".repeat(MAX_JSON_DEPTH + 1),
        );
        assert_eq!(
            parse_strict::<serde_json::Value>(&nested_object),
            Err(StrictJsonError::MaxDepthExceeded),
        );

        for (input, diagnostic) in [
            (r#"{unquoted:1}"#, "expected object string key"),
            (r#"{"key";1}"#, "expected ':' after key"),
            ("1.", "expected digit after decimal point"),
            ("1e+", "expected digit in exponent"),
            ("trux", "expected literal true"),
            (r#""\uD800\n""#, "expected \\u for low surrogate"),
            (r#""\uD800\u0000""#, "invalid low surrogate"),
            (r#""\uDC00""#, "unexpected low surrogate"),
        ] {
            let error = parse_strict::<serde_json::Value>(input).unwrap_err();
            assert!(
                matches!(error, StrictJsonError::Syntax(reason) if reason.contains(diagnostic)),
                "unexpected diagnosis for {input:?}",
            );
        }
    }

    #[test]
    fn validates_canonical_uint_strings_and_a06_boundaries() {
        assert_eq!(parse_u8_str("0").unwrap(), 0);
        assert_eq!(parse_u8_str("255").unwrap(), 255);
        assert!(parse_u8_str("256").is_err());

        assert_eq!(parse_u16_str("65535").unwrap(), u16::MAX);
        assert!(parse_u16_str("65536").is_err());

        assert_eq!(parse_u32_str("4294967295").unwrap(), u32::MAX);
        assert!(parse_u32_str("4294967296").is_err());

        // SPEC §9 A06: u64::MAX and 2^53 +/- 1
        assert_eq!(
            parse_u64_str("9007199254740991").unwrap(),
            9_007_199_254_740_991
        );
        assert_eq!(
            parse_u64_str("9007199254740992").unwrap(),
            9_007_199_254_740_992
        );
        assert_eq!(
            parse_u64_str("9007199254740993").unwrap(),
            9_007_199_254_740_993
        );
        assert_eq!(parse_u64_str("18446744073709551615").unwrap(), u64::MAX);

        for bad in [
            "",
            "01",
            "00",
            "-1",
            "+1",
            "1_0",
            " 1",
            "1 ",
            "18446744073709551616",
        ] {
            assert!(parse_u64_str(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn handles_unicode_surrogates_numbers_and_invalid_escapes() {
        let obj: serde_json::Value = parse_strict(
            r#"{"emoji":"\uD83D\uDE00","num":-12.5e+2,"ok":true,"nil":null,"arr":[]}"#,
        )
        .unwrap();
        assert_eq!(obj["emoji"], "😀");
        assert!(parse_strict::<serde_json::Value>(r#"{"x":"\q"}"#).is_err());
        assert!(parse_strict::<serde_json::Value>(r#"{"x":"\uD800"}"#).is_err());
        assert!(parse_strict::<serde_json::Value>("{\"x\":\"a\nb\"}").is_err());
        assert!(parse_strict::<serde_json::Value>(r#"{"x":01}"#).is_err());
    }

    #[test]
    fn serde_uint_str_codecs_enforce_canonical_strings_and_reject_numbers() {
        #[derive(Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct AllUints {
            #[serde(with = "u8_str")]
            a: u8,
            #[serde(with = "u16_str")]
            b: u16,
            #[serde(with = "u32_str")]
            c: u32,
            #[serde(with = "u64_str")]
            d: u64,
        }

        let sample = AllUints {
            a: u8::MAX,
            b: u16::MAX,
            c: u32::MAX,
            d: 9_007_199_254_740_993,
        };
        let encoded = serde_json::to_string(&sample).unwrap();
        assert_eq!(
            encoded,
            r#"{"a":"255","b":"65535","c":"4294967295","d":"9007199254740993"}"#
        );
        assert_eq!(parse_strict::<AllUints>(&encoded).unwrap(), sample);
        assert!(validate_strict(&encoded).is_ok());

        for bad in [
            r#"{"a":255,"b":"65535","c":"4294967295","d":"0"}"#,
            r#"{"a":"01","b":"0","c":"0","d":"0"}"#,
            r#"{"a":"0","b":"+1","c":"0","d":"0"}"#,
            r#"{"a":"0","b":"0","c":"4294967296","d":"0"}"#,
            r#"{"a":"0","b":"0","c":"0","d":"18446744073709551616"}"#,
            r#"{"a":"0","b":"0","c":"0","d":null}"#,
        ] {
            assert!(
                matches!(
                    parse_strict::<AllUints>(bad),
                    Err(StrictJsonError::Schema(_))
                ),
                "expected schema error for {bad}"
            );
        }
    }
}

#[cfg(test)]
mod extended_scalar_tests {
    use super::*;

    #[test]
    fn signed_decimal_requires_a_magnitude_but_allows_canonical_zero() {
        assert_eq!(parse_i64_str("0").unwrap(), 0);
        for malformed in ["", "-", "-0", "00"] {
            assert!(matches!(
                parse_i64_str(malformed),
                Err(StrictJsonError::InvalidInt { .. })
            ));
        }
    }

    #[test]
    fn signed_decimal_and_nested_option_wire_format() {
        type State = WireOption<WireOption<WireDecimal<i64>>>;
        for good in [
            r#"{"tag":"None"}"#,
            r#"{"tag":"Some","value":{"tag":"None"}}"#,
            r#"{"tag":"Some","value":{"tag":"Some","value":"-9223372036854775808"}}"#,
            r#"{"tag":"Some","value":{"tag":"Some","value":"9223372036854775807"}}"#,
        ] {
            let decoded: State = parse_strict(good).unwrap();
            assert_eq!(serde_json::to_string(&decoded).unwrap(), good);
        }
        for bad in [
            r#"{"tag":"None","value":null}"#,
            r#"{"tag":"Some"}"#,
            r#"{"tag":"Some","value":null}"#,
            r#"{"tag":"Some","tag":"None"}"#,
        ] {
            assert!(parse_strict::<State>(bad).is_err(), "{bad}");
        }
        for bad in [
            "-0",
            "+0",
            "00",
            "-01",
            "9223372036854775808",
            "-9223372036854775809",
            "１２",
        ] {
            assert!(parse_i64_str(bad).is_err(), "{bad}");
        }
        assert!(parse_strict::<WireDecimal<i8>>("128").is_err());
        assert!(parse_strict::<WireDecimal<i8>>(r#""128""#).is_err());
    }
}
