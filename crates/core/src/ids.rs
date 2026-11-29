//! Strongly typed Steam identifiers.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A Steam application id (`appid`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct AppId(pub u32);

impl fmt::Display for AppId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<u32> for AppId {
    fn from(value: u32) -> Self {
        AppId(value)
    }
}

/// A 64-bit Steam id (`steamid64`) of an individual account.
///
/// Serialized as a string, because the value does not fit in a JSON number
/// that JavaScript clients can represent exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SteamId(u64);

/// Lowest steamid64 of an individual account in the public universe.
const INDIVIDUAL_BASE: u64 = 0x0110_0001_0000_0000;
/// Individual accounts carry a 32-bit account id above the base.
const INDIVIDUAL_MAX: u64 = INDIVIDUAL_BASE + u32::MAX as u64;

impl SteamId {
    /// Builds a `SteamId`, rejecting values that are not individual public
    /// accounts. Rejecting early keeps malformed ids out of URLs and storage keys.
    pub fn new(value: u64) -> Option<Self> {
        (INDIVIDUAL_BASE..=INDIVIDUAL_MAX)
            .contains(&value)
            .then_some(SteamId(value))
    }

    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SteamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Error returned when a string is not a valid individual steamid64.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a valid 17-digit steamid64")]
pub struct ParseSteamIdError;

impl FromStr for SteamId {
    type Err = ParseSteamIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 17 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ParseSteamIdError);
        }
        s.parse::<u64>()
            .ok()
            .and_then(SteamId::new)
            .ok_or(ParseSteamIdError)
    }
}

impl Serialize for SteamId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SteamId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for SteamId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SteamId".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": "^7656119[0-9]{10}$",
            "description": "17-digit steamid64"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_individual_ids_only() {
        assert!("76561197960287930".parse::<SteamId>().is_ok());
        assert!("7656119796028793".parse::<SteamId>().is_err());
        assert!("76561197960287930 ".parse::<SteamId>().is_err());
        assert!("+6561197960287930".parse::<SteamId>().is_err());
        // A group id (different account type bits) is not an individual.
        assert!("103582791429521408".parse::<SteamId>().is_err());
    }

    #[test]
    fn serializes_as_string() {
        let id: SteamId = "76561197960287930".parse().expect("valid");
        assert_eq!(
            serde_json::to_string(&id).expect("json"),
            "\"76561197960287930\""
        );
        let back: SteamId = serde_json::from_str("\"76561197960287930\"").expect("json");
        assert_eq!(back, id);
    }
}
