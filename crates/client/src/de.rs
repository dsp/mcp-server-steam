//! Tolerant deserializers for upstream wire formats.
//!
//! None of the Steam Web API shapes this crate reads could be verified
//! against the live service, and the store endpoints are undocumented and
//! inconsistent (`required_age` is `0` for one game and `"16"` for another,
//! 64-bit protobuf fields arrive as strings). One surprising field must not
//! make a whole library or a whole batch of store pages unreadable, so every
//! optional part of a response is read through these helpers: they turn
//! anything unexpected into "absent" instead of an error.

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Any JSON scalar, kept only long enough to coerce it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Scalar {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Other(IgnoredAny),
}

impl Scalar {
    fn into_i64(self) -> Option<i64> {
        match self {
            Scalar::Unsigned(n) => i64::try_from(n).ok(),
            Scalar::Signed(n) => Some(n),
            // Steam has been seen to send whole numbers as floats; a
            // fractional value is not a count or a timestamp, so drop it.
            Scalar::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => Some(f as i64),
            Scalar::Text(s) => s.trim().parse().ok(),
            Scalar::Float(_) | Scalar::Bool(_) | Scalar::Other(_) => None,
        }
    }

    fn into_u64(self) -> Option<u64> {
        match self {
            Scalar::Unsigned(n) => Some(n),
            Scalar::Text(s) => s.trim().parse().ok(),
            other => other.into_i64().and_then(|n| u64::try_from(n).ok()),
        }
    }
}

/// A non-negative integer given as a number or a numeric string.
pub(crate) fn opt_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(Scalar::deserialize(d)?.into_u64())
}

/// Like [`opt_u64`], additionally dropping values that do not fit 32 bits.
pub(crate) fn opt_u32<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    Ok(opt_u64(d)?.and_then(|n| u32::try_from(n).ok()))
}

/// A signed integer given as a number or a numeric string.
pub(crate) fn opt_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(Scalar::deserialize(d)?.into_i64())
}

/// [`opt_u64`] for fields where "absent" and "zero" mean the same thing.
pub(crate) fn u64_or_zero<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(opt_u64(d)?.unwrap_or(0))
}

/// A flag given as a bool, as `0`/`1`, or as one of those in a string.
pub(crate) fn opt_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(match Scalar::deserialize(d)? {
        Scalar::Bool(b) => Some(b),
        Scalar::Text(s) => match s.trim() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        other => other.into_i64().map(|n| n != 0),
    })
}

/// [`opt_bool`] for fields where "absent" means "no".
pub(crate) fn bool_or_false<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(opt_bool(d)?.unwrap_or(false))
}

/// A string, or nothing when the field holds any other type.
pub(crate) fn opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Scalar::deserialize(d)? {
        Scalar::Text(s) => Some(s),
        _ => None,
    })
}

/// A nested object that is dropped, rather than failing its parent, when it
/// has an unexpected shape (PHP-backed endpoints send `[]` for an empty object).
pub(crate) fn lenient<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(T::deserialize(Value::deserialize(d)?).ok())
}

/// A list whose malformed elements are skipped, or `None` when the field is
/// not a list at all. Steam signals "you may not see this" by leaving a list
/// out, so callers that care must be able to tell that from an empty one.
pub(crate) fn opt_vec<'de, D, T>(d: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(match Value::deserialize(d)? {
        Value::Array(items) => Some(
            items
                .into_iter()
                .filter_map(|item| T::deserialize(item).ok())
                .collect(),
        ),
        _ => None,
    })
}

/// [`opt_vec`] for lists where "absent" and "empty" mean the same thing.
pub(crate) fn lenient_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(opt_vec(d)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Inner {
        id: u32,
    }

    #[derive(Debug, Deserialize)]
    struct Probe {
        #[serde(default, deserialize_with = "super::opt_u64")]
        count: Option<u64>,
        #[serde(default, deserialize_with = "super::opt_u32")]
        small: Option<u32>,
        #[serde(default, deserialize_with = "super::opt_i64")]
        signed: Option<i64>,
        #[serde(default, deserialize_with = "super::bool_or_false")]
        flag: bool,
        #[serde(default, deserialize_with = "super::opt_string")]
        text: Option<String>,
        #[serde(default, deserialize_with = "super::lenient")]
        inner: Option<Inner>,
        #[serde(default, deserialize_with = "super::lenient_vec")]
        items: Vec<Inner>,
        #[serde(default, deserialize_with = "super::opt_vec")]
        maybe_items: Option<Vec<Inner>>,
    }

    fn probe(value: serde_json::Value) -> Probe {
        serde_json::from_value(value).expect("lenient fields never fail the document")
    }

    #[test]
    fn numbers_are_accepted_as_numbers_or_strings() {
        assert_eq!(probe(json!({"count": 5999})).count, Some(5999));
        assert_eq!(probe(json!({"count": "5999"})).count, Some(5999));
        assert_eq!(probe(json!({"count": " 17 "})).count, Some(17));
        assert_eq!(probe(json!({"count": 12.0})).count, Some(12));
        assert_eq!(probe(json!({"signed": "-3"})).signed, Some(-3));
        assert_eq!(
            probe(json!({"count": "18446744073709551615"})).count,
            Some(u64::MAX)
        );
    }

    #[test]
    fn unusable_numbers_read_as_absent() {
        for odd in [
            json!(null),
            json!(-1),
            json!(1.5),
            json!("abc"),
            json!([1]),
            json!({"a": 1}),
            json!(true),
        ] {
            assert_eq!(probe(json!({ "count": odd })).count, None);
        }
        assert_eq!(probe(json!({})).count, None);
        assert_eq!(probe(json!({"small": 4_294_967_296_u64})).small, None);
        assert_eq!(probe(json!({"small": "620"})).small, Some(620));
    }

    #[test]
    fn flags_are_accepted_in_every_spelling() {
        for yes in [json!(true), json!(1), json!("1"), json!("true")] {
            assert!(probe(json!({ "flag": yes })).flag);
        }
        for no in [
            json!(false),
            json!(0),
            json!("0"),
            json!(null),
            json!("maybe"),
        ] {
            assert!(!probe(json!({ "flag": no })).flag);
        }
    }

    #[test]
    fn strings_of_the_wrong_type_read_as_absent() {
        assert_eq!(probe(json!({"text": "x"})).text.as_deref(), Some("x"));
        assert_eq!(probe(json!({"text": 5})).text, None);
        assert_eq!(probe(json!({"text": null})).text, None);
    }

    #[test]
    fn malformed_nested_values_are_dropped_not_fatal() {
        assert_eq!(
            probe(json!({"inner": {"id": 1}})).inner,
            Some(Inner { id: 1 })
        );
        assert_eq!(probe(json!({"inner": []})).inner, None);
        assert_eq!(probe(json!({"inner": {"id": "x"}})).inner, None);
        assert_eq!(
            probe(json!({"items": [{"id": 1}, "junk", {"id": 2}, null]})).items,
            vec![Inner { id: 1 }, Inner { id: 2 }]
        );
        assert!(probe(json!({"items": {"0": {"id": 1}}})).items.is_empty());
    }

    #[test]
    fn a_missing_list_differs_from_an_empty_one() {
        assert_eq!(probe(json!({})).maybe_items, None);
        assert_eq!(probe(json!({"maybe_items": null})).maybe_items, None);
        assert_eq!(probe(json!({"maybe_items": []})).maybe_items, Some(vec![]));
        assert_eq!(
            probe(json!({"maybe_items": [{"id": 7}, 3]})).maybe_items,
            Some(vec![Inner { id: 7 }])
        );
    }
}
