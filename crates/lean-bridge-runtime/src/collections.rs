use crate::value::{CanonicalValue, ToCanonicalValue};
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

pub struct WireVec<T, const MAX: usize>(pub Vec<T>);

impl<T: Serialize, const MAX: usize> Serialize for WireVec<T, MAX> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.len() > MAX {
            return Err(S::Error::custom(format!("array exceeds {MAX} elements")));
        }
        self.0.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for WireVec<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoundedSeq<T, const MAX: usize>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for BoundedSeq<T, MAX> {
            type Value = WireVec<T, MAX>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "an array of at most {MAX} elements")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(MAX));
                for _ in 0..MAX {
                    match sequence.next_element()? {
                        Some(value) => values.push(value),
                        None => return Ok(WireVec(values)),
                    }
                }
                if sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(A::Error::custom(format!("array exceeds {MAX} elements")));
                }
                Ok(WireVec(values))
            }
        }

        deserializer.deserialize_seq(BoundedSeq::<T, MAX>(std::marker::PhantomData))
    }
}

impl<T: ToCanonicalValue, const MAX: usize> ToCanonicalValue for WireVec<T, MAX> {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::Sequence(self.0.iter().map(T::to_canonical_value).collect())
    }
}

pub struct WireString<const MAX: usize>(pub String);

impl<const MAX: usize> Serialize for WireString<MAX> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.len() > MAX {
            return Err(S::Error::custom(format!(
                "string exceeds {MAX} UTF-8 bytes"
            )));
        }
        serializer.serialize_str(&self.0)
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for WireString<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let string = String::deserialize(deserializer)?;
        if string.len() > MAX {
            return Err(D::Error::custom(format!(
                "string exceeds {MAX} UTF-8 bytes"
            )));
        }
        Ok(Self(string))
    }
}

impl<const MAX: usize> ToCanonicalValue for WireString<MAX> {
    fn to_canonical_value(&self) -> CanonicalValue {
        CanonicalValue::Text(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strict_json::parse_strict;

    #[test]
    fn strict_collection_codecs_reject_oversize_and_malformed_values() {
        assert_eq!(
            parse_strict::<WireVec<bool, 2>>("[true,false]").unwrap().0,
            [true, false]
        );
        assert!(parse_strict::<WireVec<bool, 0>>("[]").is_ok());
        for bad in ["[true,false,true]", "[0]", "{}", "null"] {
            assert!(parse_strict::<WireVec<bool, 2>>(bad).is_err(), "{bad}");
        }
        assert!(serde_json::to_string(&WireVec::<bool, 0>(vec![true])).is_err());

        assert_eq!(parse_strict::<WireString<2>>("\"é\"").unwrap().0, "é");
        assert_eq!(parse_strict::<WireString<2>>("\"\\u00e9\"").unwrap().0, "é");
        assert!(parse_strict::<WireString<1>>("\"é\"").is_err());
        assert!(parse_strict::<WireString<4>>("\"\\ud800\"").is_err());
        assert!(serde_json::from_slice::<WireString<4>>(b"\"\xff\"").is_err());
        assert!(serde_json::to_string(&WireString::<1>("é".to_owned())).is_err());
    }
}
