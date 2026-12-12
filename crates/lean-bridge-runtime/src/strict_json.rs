//! Strict JSON validation and canonical unsigned integer parsing.

use serde::de::DeserializeOwned;
use std::collections::HashSet;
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
}

/// Validates JSON strictly (no duplicate keys, depth <= 128, no trailing data) and deserializes `T`.
pub fn parse_strict<T: DeserializeOwned>(input: &str) -> Result<T, StrictJsonError> {
    validate_json_strict(input)?;
    serde_json::from_str::<T>(input).map_err(|e| StrictJsonError::Schema(e.to_string()))
}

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
    let mut parser = StrictValidator {
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(StrictJsonError::Syntax(format!(
            "unexpected trailing character at byte {}",
            parser.pos
        )));
    }
    Ok(())
}

struct StrictValidator<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> StrictValidator<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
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
            self.parse_value(next_depth)?;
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
                    // `input` is valid UTF-8, so step back and read the full UTF-8 char.
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|e| StrictJsonError::Syntax(e.to_string()))?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| StrictJsonError::Syntax("invalid UTF-8".to_owned()))?;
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
}
