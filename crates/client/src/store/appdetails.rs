//! `store.steampowered.com/api/appdetails`: the unofficial per-app fallback.
//!
//! It knows things `GetItems` does not (genre names, Metacritic score) and
//! lacks the things that matter most (tags, review split, Deck status), and
//! it is limited to roughly 200 requests per five minutes per IP. It is
//! therefore only asked when `GetItems` cannot answer.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;
use steam_mcp_core::AppId;
use steam_mcp_core::model::{AppKind, Availability, Platforms, Price, Release, StoreApp};

use crate::de;
use crate::text;

/// The parts of a store page worth asking for. An unfiltered request was
/// seen to return a stale price while the filtered one was current, so the
/// filter is always sent.
pub(super) const FILTERS: &str = "basic,price_overview,release_date,genres,categories,metacritic,platforms,developers,publishers";

/// The store's genre id for Early Access; the flag exists nowhere else in
/// this response.
const EARLY_ACCESS_GENRE: u64 = 70;

#[derive(Deserialize)]
pub(super) struct Entry {
    #[serde(default, deserialize_with = "de::bool_or_false")]
    success: bool,
    #[serde(default, deserialize_with = "de::lenient")]
    data: Option<Data>,
}

#[derive(Deserialize)]
pub(super) struct Data {
    #[serde(default, rename = "type", deserialize_with = "de::opt_string")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    is_free: bool,
    #[serde(default, deserialize_with = "de::opt_string")]
    short_description: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    header_image: Option<String>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    developers: Vec<String>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    publishers: Vec<String>,
    #[serde(default, deserialize_with = "de::lenient")]
    price_overview: Option<PriceOverview>,
    #[serde(default, deserialize_with = "de::lenient")]
    platforms: Option<WirePlatforms>,
    #[serde(default, deserialize_with = "de::lenient")]
    metacritic: Option<Metacritic>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    categories: Vec<Described>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    genres: Vec<Described>,
    #[serde(default, deserialize_with = "de::lenient")]
    release_date: Option<ReleaseDate>,
    #[serde(default, deserialize_with = "de::lenient")]
    fullgame: Option<FullGame>,
}

#[derive(Deserialize)]
pub(super) struct PriceOverview {
    #[serde(default, deserialize_with = "de::opt_string")]
    currency: Option<String>,
    #[serde(default, deserialize_with = "de::opt_u64")]
    initial: Option<u64>,
    #[serde(default, rename = "final", deserialize_with = "de::opt_u64")]
    final_price: Option<u64>,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    discount_percent: u64,
}

#[derive(Deserialize)]
struct WirePlatforms {
    #[serde(default, deserialize_with = "de::bool_or_false")]
    windows: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    mac: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    linux: bool,
}

#[derive(Deserialize)]
struct Metacritic {
    #[serde(default, deserialize_with = "de::opt_u64")]
    score: Option<u64>,
}

/// `categories` use numeric ids and `genres` string ids; both are coerced.
#[derive(Deserialize)]
struct Described {
    #[serde(default, deserialize_with = "de::opt_u64")]
    id: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    description: Option<String>,
}

#[derive(Deserialize)]
struct ReleaseDate {
    #[serde(default, deserialize_with = "de::bool_or_false")]
    coming_soon: bool,
    #[serde(default, deserialize_with = "de::opt_string")]
    date: Option<String>,
}

#[derive(Deserialize)]
struct FullGame {
    #[serde(default, deserialize_with = "de::opt_u32")]
    appid: Option<u32>,
}

/// Reads a response body, which is an object keyed by app id. Anything else
/// (such as `null`, which Steam answers for requests it dislikes or throttles)
/// returns `None` so callers treat it as an upstream failure rather than
/// negative-caching a real game as missing.
pub(super) fn parse(body: Value) -> Option<HashMap<String, Entry>> {
    match body {
        Value::Object(entries) => Some(
            entries
                .into_iter()
                .filter_map(|(id, entry)| Some((id, Entry::deserialize(entry).ok()?)))
                .collect(),
        ),
        _ => None,
    }
}

impl Entry {
    /// The store page, or `None` for `{"success": false}`, which is how the
    /// endpoint reports unknown and region-blocked apps alike.
    pub(super) fn into_app(self, app_id: AppId) -> Option<StoreApp> {
        let data = self.data.filter(|_| self.success)?;
        let name =
            Some(text::name(&decode_entities(&data.name?))).filter(|name| !name.is_empty())?;
        let described = |items: Vec<Described>| -> Vec<String> {
            text::labels(
                items.into_iter().filter_map(|item| item.description),
                text::MAX_LIST_ITEMS,
            )
        };
        let early_access = data
            .genres
            .iter()
            .any(|genre| genre.id == Some(EARLY_ACCESS_GENRE));

        Some(StoreApp {
            app_id,
            name,
            kind: match data.kind.as_deref() {
                Some("game") => AppKind::Game,
                Some("dlc") => AppKind::Dlc,
                Some("demo") => AppKind::Demo,
                Some("software" | "application") => AppKind::Software,
                Some("music") => AppKind::Soundtrack,
                _ => AppKind::Other,
            },
            short_description: text::clean_opt(
                data.short_description.map(|text| decode_entities(&text)),
                text::MAX_DESCRIPTION_CHARS,
            ),
            is_free: data.is_free,
            price: data
                .price_overview
                .filter(|_| !data.is_free)
                .and_then(PriceOverview::into_price),
            // This endpoint answers `success: false` for an app that is
            // not offered in the country; a page it does return is sold.
            availability: Availability::Available,
            release: Release {
                date: data
                    .release_date
                    .as_ref()
                    .and_then(|release| release.date.as_deref())
                    .and_then(parse_display_date),
                coming_soon: data
                    .release_date
                    .as_ref()
                    .is_some_and(|release| release.coming_soon),
                early_access,
            },
            developers: text::labels(data.developers, text::MAX_LIST_ITEMS),
            publishers: text::labels(data.publishers, text::MAX_LIST_ITEMS),
            genres: described(data.genres),
            features: described(data.categories),
            // Not part of this endpoint at all.
            tags: Vec::new(),
            platforms: data
                .platforms
                .map(|platforms| Platforms {
                    windows: platforms.windows,
                    mac: platforms.mac,
                    linux: platforms.linux,
                })
                .unwrap_or_default(),
            deck: None,
            // `recommendations.total` is a single count with no split, so
            // there is no ratio to report.
            reviews: None,
            recent_reviews: None,
            metacritic: data
                .metacritic
                .and_then(|metacritic| metacritic.score)
                .and_then(|score| u8::try_from(score).ok())
                .filter(|score| *score <= 100),
            header_image: text::https_url(data.header_image),
            parent_app: data.fullgame.and_then(|game| game.appid).map(AppId),
        })
    }

    /// The currency of the price shown, for learning which currency a
    /// country is billed in.
    pub(super) fn currency(self) -> Option<String> {
        text::currency_code(self.data?.price_overview?.currency)
    }
}

impl PriceOverview {
    fn into_price(self) -> Option<Price> {
        let final_cents = self.final_price?;
        Some(Price {
            currency: text::currency_code(self.currency)?,
            initial_cents: self.initial.unwrap_or(final_cents),
            final_cents,
            discount_percent: u8::try_from(self.discount_percent.min(100)).unwrap_or(100),
            // This endpoint does not say when a discount ends.
            discount_ends_at: None,
        })
    }
}

/// Reads the store's display date (`"Dec 9, 2020"`, `"9 Dec, 2020"`) into
/// `YYYY-MM-DD`. Anything vaguer or localized (`"Q1 2027"`, `"Coming soon"`,
/// `"9. Dez. 2020"`) is not a precise date and yields `None`.
fn parse_display_date(text: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let parts: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .collect();
    let [first, second, year] = parts[..] else {
        return None;
    };
    let month_of = |word: &str| {
        let word = word.to_ascii_lowercase();
        MONTHS
            .iter()
            .position(|month| word == *month)
            .and_then(|index| i8::try_from(index + 1).ok())
    };
    let (month, day) = match (month_of(first), month_of(second)) {
        (Some(month), None) => (month, second),
        (None, Some(month)) => (month, first),
        _ => return None,
    };
    if year.len() != 4 {
        return None;
    }
    let date = jiff::civil::Date::new(year.parse().ok()?, month, day.parse().ok()?).ok()?;
    Some(date.to_string())
}

/// Decodes the handful of HTML entities the store leaves in plain-text
/// fields, so quotes and ampersands read correctly.
fn decode_entities(text: &str) -> String {
    // `&amp;` last, so that `&amp;quot;` decodes to the literal `&quot;`.
    [
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(text.to_owned(), |text, (entity, plain)| {
        text.replace(entity, plain)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn display_dates_are_parsed_only_when_precise() {
        assert_eq!(
            parse_display_date("Dec 9, 2020").as_deref(),
            Some("2020-12-09")
        );
        assert_eq!(
            parse_display_date("18 Apr, 2011").as_deref(),
            Some("2011-04-18")
        );
        assert_eq!(
            parse_display_date("Oct 10, 2007").as_deref(),
            Some("2007-10-10")
        );
        for vague in [
            "",
            "Coming soon",
            "Q1 2027",
            "2027",
            "Dec 2026",
            "Feb 30, 2024",
            "9. Dez. 2020",
            "Dec 9, 20",
            "To be announced",
        ] {
            assert_eq!(parse_display_date(vague), None, "{vague:?}");
        }
    }

    #[test]
    fn entities_are_decoded_once() {
        assert_eq!(
            decode_entities("&quot;Tom &amp; Jerry&#39;s&quot; &lt;3"),
            "\"Tom & Jerry's\" <3"
        );
        assert_eq!(decode_entities("&amp;quot;"), "&quot;");
    }

    #[test]
    fn anything_but_an_object_is_rejected() {
        assert!(parse(json!(null)).is_none());
        assert!(parse(json!([])).is_none());
        assert!(parse(json!("nope")).is_none());
        let parsed = parse(json!({"1": {"success": true, "data": []}, "2": 5})).expect("object");
        assert_eq!(parsed.len(), 1);
        let entry = parsed.into_iter().next().expect("entry").1;
        assert!(entry.into_app(AppId(1)).is_none());
    }

    #[test]
    fn early_access_is_read_from_the_genre_list() {
        let entry: Entry = serde_json::from_value(json!({
            "success": true,
            "data": {
                "type": "game",
                "name": "Unfinished",
                "fullgame": {"appid": "620", "name": "Portal 2"},
                "metacritic": {"score": 999},
                "genres": [{"id": "70", "description": "Early Access"}],
                "price_overview": {"currency": "EUR", "initial": "1999", "final": 999, "discount_percent": 50}
            }
        }))
        .expect("entry");
        let app = entry.into_app(AppId(5)).expect("app");
        assert!(app.release.early_access);
        assert_eq!(app.parent_app, Some(AppId(620)));
        assert_eq!(app.metacritic, None, "a score above 100 is not a score");
        let price = app.price.expect("price");
        assert_eq!(price.currency, "EUR");
        assert_eq!(
            (
                price.initial_cents,
                price.final_cents,
                price.discount_percent
            ),
            (1999, 999, 50)
        );
    }
}
