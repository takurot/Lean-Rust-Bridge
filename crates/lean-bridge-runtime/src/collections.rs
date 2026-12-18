use crate::value::{CanonicalValue, ToCanonicalValue};
use proptest::strategy::{BoxedStrategy, Just, Strategy};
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

/// Generates arrays including boundary lengths, with normal proptest element and length shrinking.
pub fn vec_strategy<T: fmt::Debug + 'static>(
    items: BoxedStrategy<T>,
    max_len: usize,
) -> BoxedStrategy<Vec<T>> {
    let mut lengths = vec![0];
    if max_len > 0 {
        lengths.push(1);
    }
    if max_len > 1 {
        lengths.push(max_len);
    }
    let mut cases = vec![(
        4,
        proptest::collection::vec(items.clone(), 0..=max_len).boxed(),
    )];
    cases.extend(
        lengths
            .into_iter()
            .map(|len| (1, proptest::collection::vec(items.clone(), len).boxed())),
    );
    proptest::strategy::Union::new_weighted(cases).boxed()
}

/// Generates Unicode strings and biases cases toward exact UTF-8 byte boundaries.
pub fn string_strategy(max_bytes: usize) -> BoxedStrategy<String> {
    if max_bytes == 0 {
        return Just(String::new()).boxed();
    }
    let arbitrary = proptest::collection::vec(proptest::char::any(), 0..=max_bytes)
        .prop_map(move |chars| {
            let mut string = String::new();
            for ch in chars {
                if string.len() + ch.len_utf8() > max_bytes {
                    break;
                }
                string.push(ch);
            }
            string
        })
        .boxed();
    let boundaries = proptest::sample::select(vec![0, 1, max_bytes])
        .prop_map(|len| "a".repeat(len))
        .boxed();
    proptest::strategy::Union::new_weighted(vec![(4, arbitrary), (1, boundaries)]).boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strict_json::parse_strict;

    #[test]
    fn generated_collections_cover_boundaries_and_arrays_shrink() {
        use proptest::test_runner::{TestCaseError, TestError, TestRunner};
        let vectors = vec_strategy(proptest::bool::ANY.boxed(), 8);
        let strings = string_strategy(8);
        let mut runner = TestRunner::deterministic();
        let mut vector_lengths = std::collections::BTreeSet::new();
        let mut string_lengths = std::collections::BTreeSet::new();
        for _ in 0..256 {
            use proptest::strategy::ValueTree;
            vector_lengths.insert(vectors.new_tree(&mut runner).unwrap().current().len());
            string_lengths.insert(strings.new_tree(&mut runner).unwrap().current().len());
        }
        for len in [0, 1, 8] {
            assert!(vector_lengths.contains(&len), "vector boundary {len}");
            assert!(string_lengths.contains(&len), "string boundary {len}");
        }

        let shrinkable = vec_strategy(proptest::bool::ANY.boxed(), 8);
        let result = runner.run(&shrinkable, |values| {
            if values.len() >= 2 {
                Err(TestCaseError::fail("at least two elements"))
            } else {
                Ok(())
            }
        });
        let Err(TestError::Fail(_, shrunk)) = result else {
            panic!("expected a reproducible failure");
        };
        assert_eq!(shrunk.len(), 2);
    }

    #[test]
    fn collection_boundaries_generate_and_serialize_legal_wire_values() {
        use proptest::strategy::ValueTree;
        use proptest::test_runner::TestRunner;

        let mut runner = TestRunner::deterministic();
        let empty = vec_strategy(Just(false).boxed(), 0);
        assert!(empty.new_tree(&mut runner).unwrap().current().is_empty());
        let singleton = vec_strategy(Just(true).boxed(), 1);
        let strings = string_strategy(0);
        for _ in 0..16 {
            assert!(singleton.new_tree(&mut runner).unwrap().current().len() <= 1);
            assert_eq!(strings.new_tree(&mut runner).unwrap().current(), "");
        }
        assert_eq!(
            serde_json::to_string(&WireVec::<bool, 1>(vec![true])).unwrap(),
            "[true]",
        );
        assert_eq!(
            serde_json::to_string(&WireString::<2>("é".to_owned())).unwrap(),
            "\"é\"",
        );
    }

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
