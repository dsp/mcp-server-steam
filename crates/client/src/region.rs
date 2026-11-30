//! Turning a [`Region`] into the request parameters upstreams expect.

use steam_mcp_core::model::Region;
use steam_mcp_core::{Error, Result};

/// A validated region.
///
/// Country and language end up in query strings, URL paths and cache keys,
/// so anything that is not a plain code is rejected before it gets there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Locale {
    /// Upper case, as the Web API's `country_code` and IsThereAnyDeal expect.
    pub(crate) country: String,
    /// Lower case, as the store's `cc` parameter is conventionally written.
    pub(crate) cc: String,
    /// Steam's own language name (`english`, `schinese`, `brazilian`, ...).
    pub(crate) language: String,
}

impl Locale {
    pub(crate) fn new(region: &Region) -> Result<Self> {
        let country = region.country.trim();
        if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(Error::InvalidInput(format!(
                "country must be a two-letter ISO 3166-1 code, got {country:?}"
            )));
        }
        let language = region.language.trim();
        if language.is_empty()
            || language.len() > 32
            || !language.bytes().all(|b| b.is_ascii_alphabetic())
        {
            return Err(Error::InvalidInput(format!(
                "language must be a Steam language name such as \"english\", got {language:?}"
            )));
        }
        Ok(Locale {
            country: country.to_ascii_uppercase(),
            cc: country.to_ascii_lowercase(),
            language: language.to_ascii_lowercase(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(country: &str, language: &str) -> Region {
        Region {
            country: country.to_owned(),
            language: language.to_owned(),
        }
    }

    #[test]
    fn normalises_case() {
        let locale = Locale::new(&region("de", "German")).expect("valid");
        assert_eq!(locale.country, "DE");
        assert_eq!(locale.cc, "de");
        assert_eq!(locale.language, "german");
    }

    #[test]
    fn rejects_anything_that_is_not_a_plain_code() {
        for (country, language) in [
            ("", "english"),
            ("USA", "english"),
            ("U1", "english"),
            ("US", ""),
            ("US", "en-US"),
            ("US", "english&key=x"),
            ("US", "../english"),
            ("U/", "english"),
        ] {
            let err = Locale::new(&region(country, language)).expect_err("invalid");
            assert!(
                matches!(err, Error::InvalidInput(_)),
                "{country} {language}"
            );
        }
    }
}
