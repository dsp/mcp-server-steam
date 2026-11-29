//! Tool inputs and the object-shaped tool outputs that wrap core lists.
//!
//! Field doc comments become the property descriptions a model reads in
//! `tools/list`, so they are written for a model: short, and saying what a
//! value does rather than what its type is.
//!
//! Conventions:
//! - Optional inputs are `Option`, so both an absent property and an explicit
//!   `null` mean "use the default". Defaults are stated in the description.
//! - Unknown properties are rejected. A model that invents `max_price_cents`
//!   gets told so instead of having the filter silently dropped.
//! - Prices are decimal amounts in the store region's currency (`19.99`);
//!   [`minor_units`] converts them to the integer cents the domain uses.

use std::borrow::Cow;
use std::fmt;

use schemars::JsonSchema;
use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use steam_mcp_core::memory::{GameVerdict, Memory, MemoryKind, PlatformRequirement, Sentiment};
use steam_mcp_core::output::{
    BuyAdvice, GameCard, LibrarySort, LibraryStatus, RecommendationSource, TasteProfile,
};
use steam_mcp_core::{AppId, Error};

// ---------------------------------------------------------------------------
// GameRef
// ---------------------------------------------------------------------------

/// How a caller points at a game: by app id, or by a name to look up.
///
/// Accepts a JSON number (`620`), a numeric string (`"620"`), a store URL
/// (`https://store.steampowered.com/app/620/Portal_2/`) or a name
/// (`"Portal 2"`). Models hold names far more often than ids, and making
/// them search first would cost a round trip on every question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameRef {
    App(AppId),
    Name(String),
}

impl GameRef {
    /// Classifies free text. Fails only for text that can never name a game.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("a game reference must not be empty".to_owned());
        }
        if text.bytes().all(|b| b.is_ascii_digit()) {
            return app_id(text.parse::<u64>().ok()).map(GameRef::App);
        }
        if let Some(id) = store_url_app_id(text) {
            return app_id(id.parse::<u64>().ok()).map(GameRef::App);
        }
        if text.starts_with("http://") || text.starts_with("https://") {
            return Err(format!(
                "`{text}` is not a Steam store URL of the form \
                 https://store.steampowered.com/app/<id>"
            ));
        }
        Ok(GameRef::Name(text.to_owned()))
    }
}

fn app_id(value: Option<u64>) -> Result<AppId, String> {
    value
        .and_then(|id| u32::try_from(id).ok())
        .filter(|id| *id > 0)
        .map(AppId)
        .ok_or_else(|| "a Steam app id is a positive whole number".to_owned())
}

/// Extracts `<id>` from `store.steampowered.com/app/<id>/...`, with or
/// without a scheme.
fn store_url_app_id(text: &str) -> Option<&str> {
    const MARKER: &str = "store.steampowered.com/app/";
    let rest = &text[text.find(MARKER)? + MARKER.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

impl<'de> Deserialize<'de> for GameRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GameRefVisitor;

        impl Visitor<'_> for GameRefVisitor {
            type Value = GameRef;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Steam app id, a store URL or a game name")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<GameRef, E> {
                app_id(Some(value)).map(GameRef::App).map_err(E::custom)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<GameRef, E> {
                app_id(u64::try_from(value).ok())
                    .map(GameRef::App)
                    .map_err(E::custom)
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<GameRef, E> {
                // Some clients send every number as a float; 620.0 is still an id.
                let whole = value.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(&value);
                app_id(whole.then_some(value as u64))
                    .map(GameRef::App)
                    .map_err(E::custom)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<GameRef, E> {
                GameRef::parse(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(GameRefVisitor)
    }
}

impl JsonSchema for GameRef {
    fn schema_name() -> Cow<'static, str> {
        "GameRef".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": ["integer", "string"],
            "description": "A game: Steam app id (620), store URL \
                (https://store.steampowered.com/app/620) or name (\"Portal 2\"). \
                Prefer the app id when you have one; names are resolved by store search."
        })
    }
}

// ---------------------------------------------------------------------------
// Prices
// ---------------------------------------------------------------------------

/// Largest price accepted in a tool input. Far above any store price, low
/// enough that the conversion to cents cannot overflow or lose precision.
const MAX_PRICE: f64 = 1_000_000.0;

/// Converts a decimal amount (`19.99`) to minor units (`1999`).
pub fn minor_units(amount: f64, field: &str) -> Result<u64, Error> {
    if !amount.is_finite() || !(0.0..=MAX_PRICE).contains(&amount) {
        return Err(Error::InvalidInput(format!(
            "`{field}` must be a non-negative decimal amount such as 19.99"
        )));
    }
    Ok((amount * 100.0).round() as u64)
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// Input of tools that take no arguments.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoArgs {}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LibraryArgs {
    /// Which games to list. Default `all`.
    pub status: Option<LibraryStatus>,
    /// Sort order, descending except `name`. Default `playtime`.
    pub sort: Option<LibrarySort>,
    /// Keep only games whose name contains this text (case-insensitive).
    pub name_contains: Option<String>,
    /// Keep only games played at least this many hours.
    pub min_hours: Option<f64>,
    /// Keep only games played at most this many hours.
    pub max_hours: Option<f64>,
    /// Page size. Default 50, at most 200.
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<u32>,
    /// Rows to skip; pass `next_offset` of the previous page.
    pub offset: Option<u32>,
}

/// How thorough a taste analysis should be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Depth {
    /// Most played games only; answers within seconds.
    #[default]
    Quick,
    /// Every played game; can take minutes on a large library.
    Full,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TasteArgs {
    /// Default `quick`. Use `full` only when the user asks for a thorough analysis.
    pub depth: Option<Depth>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchArgs {
    /// Game name or part of it.
    pub query: String,
    /// Default 8, at most 25.
    #[schemars(range(min = 1, max = 25))]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GameArgs {
    pub game: GameRef,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuyAdviceArgs {
    /// One to five games to judge, e.g. to compare candidates.
    #[schemars(length(min = 1, max = 5))]
    pub games: Vec<GameRef>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WishlistArgs {
    /// Default 20, at most 100.
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DealsArgs {
    /// Include discounted games from the user's wishlist. Default true.
    pub include_wishlist: Option<bool>,
    /// Include discounted games featured on the store front. Default true.
    pub include_store: Option<bool>,
    /// Keep only discounts of at least this many percent.
    #[schemars(range(min = 0, max = 100))]
    pub min_discount_percent: Option<u8>,
    /// Price ceiling as a decimal amount in the store currency, e.g. 19.99.
    pub max_price: Option<f64>,
    /// Default 10, at most 50.
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecommendArgs {
    /// Where to look. Default: backlog, wishlist and store.
    pub sources: Option<Vec<RecommendationSource>>,
    /// Find games like these (adds the `similar` source).
    pub similar_to: Option<Vec<GameRef>>,
    /// Traits to favour for this request only, e.g. the current mood: "Cozy", "Co-op".
    pub include_traits: Option<Vec<String>>,
    /// Traits to exclude for this request only.
    pub exclude_traits: Option<Vec<String>>,
    /// Price ceiling as a decimal amount in the store currency, e.g. 19.99.
    pub max_price: Option<f64>,
    /// Only games discounted right now (owned games are unaffected). Default false.
    pub on_sale_only: Option<bool>,
    /// Allow games recommended in the last few weeks to appear again. Default false.
    pub allow_repeats: Option<bool>,
    /// Default 8, at most 20.
    #[schemars(range(min = 1, max = 20))]
    pub limit: Option<u32>,
}

/// The machine-applicable meaning of a memory, as a model writes it.
///
/// Mirrors [`steam_mcp_core::memory::Rule`] with the two conveniences every
/// tool input has: prices are decimal amounts and games are [`GameRef`]s.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuleInput {
    /// The user likes or dislikes a kind of game.
    Taste {
        /// A tag, genre, store feature, developer or publisher: "Roguelike", "Co-op", "FromSoftware".
        subject: String,
        sentiment: Sentiment,
    },
    /// Never recommend buying above this price.
    Budget {
        /// Decimal amount, e.g. 20 or 19.99.
        max_price: f64,
        /// ISO 4217 code of the user's store currency, as shown in prices from other tools.
        currency: String,
    },
    /// Only recommend buying at or above this discount.
    MinDiscount {
        #[schemars(range(min = 1, max = 100))]
        percent: u8,
    },
    /// Only recommend games that run on this platform.
    Platform { require: PlatformRequirement },
    /// Only recommend games with at least this share of positive reviews.
    MinReviewScore {
        #[schemars(range(min = 1, max = 100))]
        percent: u8,
    },
    /// The user's verdict on one game.
    GameFeedback { game: GameRef, verdict: GameVerdict },
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveMemoryArgs {
    /// What the user said, in their words, at most 500 characters.
    pub text: String,
    /// Attach whenever the statement maps onto one; only rules are applied automatically.
    pub rule: Option<RuleInput>,
    /// Forget the memory after this many days, for passing moods. Omit for lasting preferences.
    #[schemars(range(min = 1, max = 3650))]
    pub expires_in_days: Option<u32>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListMemoriesArgs {
    /// Keep only memories of this kind.
    pub kind: Option<MemoryKind>,
    /// Keep only memories whose text contains this (case-insensitive).
    pub query: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateMemoryArgs {
    /// Memory id from `list_memories` or `save_memory`.
    pub id: String,
    /// New text, in the user's words.
    pub text: Option<String>,
    /// New rule, replacing the current one.
    pub rule: Option<RuleInput>,
    /// Remove the rule, turning the memory into a note. Default false.
    pub clear_rule: Option<bool>,
    /// New expiry, counted in days from now.
    #[schemars(range(min = 1, max = 3650))]
    pub expires_in_days: Option<u32>,
    /// Remove the expiry so the memory lasts. Default false.
    pub clear_expiry: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteMemoryArgs {
    /// Memory id from `list_memories`.
    pub id: String,
}

/// The phrase `delete_all_memories` requires, so a model cannot wipe a
/// user's memories with a default-looking argument.
pub const DELETE_ALL_CONFIRMATION: &str = "delete all my memories";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteAllMemoriesArgs {
    /// Must be exactly "delete all my memories".
    pub confirm: String,
}

// ---------------------------------------------------------------------------
// Outputs
// ---------------------------------------------------------------------------
//
// Structured tool output must be a JSON object at the top level for the
// widest client support, so lists from the domain get a one-field wrapper.

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchResults {
    /// Best match first.
    pub results: Vec<GameCard>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BuyAdviceList {
    /// One entry per requested game, in request order.
    pub advice: Vec<BuyAdvice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MemoryList {
    /// Newest first.
    pub memories: Vec<Memory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeletedMemories {
    /// Number of memories removed.
    pub deleted: u64,
}

/// A taste profile, and whether it is less than what was asked for.
///
/// `coverage` inside the profile says how much of the library it rests on.
/// `partial` is about the request: a full analysis was asked for and the
/// server answered with something smaller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TasteReport {
    #[serde(flatten)]
    pub profile: TasteProfile,
    /// Present only when a full analysis was requested and this is not one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<PartialAnalysis>,
}

/// Why a full analysis came back as less than that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PartialAnalysis {
    pub reason: PartialReason,
    /// What that means and what to do about it.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartialReason {
    /// The analysis ran out of time; the profile is the quick one.
    TimeBudget,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn game(value: serde_json::Value) -> Result<GameRef, String> {
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    #[test]
    fn game_refs_accept_ids_urls_and_names() {
        let portal = Ok(GameRef::App(AppId(620)));
        assert_eq!(game(json!(620)), portal);
        assert_eq!(game(json!(620.0)), portal);
        assert_eq!(game(json!("620")), portal);
        assert_eq!(game(json!(" 620 ")), portal);
        assert_eq!(
            game(json!("https://store.steampowered.com/app/620/Portal_2/")),
            portal
        );
        assert_eq!(game(json!("store.steampowered.com/app/620")), portal);
        assert_eq!(
            game(json!("https://store.steampowered.com/app/620?snr=1_7")),
            portal
        );
        assert_eq!(
            game(json!("Portal 2")),
            Ok(GameRef::Name("Portal 2".to_owned()))
        );
        // A name that merely starts with digits is still a name.
        assert_eq!(
            game(json!("7 Days to Die")),
            Ok(GameRef::Name("7 Days to Die".to_owned()))
        );
    }

    #[test]
    fn game_refs_reject_what_cannot_be_a_game() {
        for bad in [
            json!(0),
            json!(-5),
            json!(1.5),
            json!(""),
            json!("   "),
            json!("99999999999"),
            json!("https://example.com/app/620"),
            json!("https://store.steampowered.com/app/"),
            json!(true),
            json!(null),
            json!({ "app_id": 620 }),
        ] {
            assert!(game(bad.clone()).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn prices_convert_to_minor_units() {
        assert_eq!(minor_units(19.99, "max_price").ok(), Some(1999));
        assert_eq!(minor_units(20.0, "max_price").ok(), Some(2000));
        assert_eq!(minor_units(0.0, "max_price").ok(), Some(0));
        // 0.29 * 100 is 28.999999999999996 in binary floating point.
        assert_eq!(minor_units(0.29, "max_price").ok(), Some(29));
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e12] {
            let error = minor_units(bad, "max_price").expect_err("rejected");
            assert!(
                matches!(&error, Error::InvalidInput(m) if m.contains("`max_price`")),
                "{error}"
            );
        }
    }

    #[test]
    fn inputs_reject_unknown_fields_and_accept_null() {
        let error = serde_json::from_value::<DealsArgs>(json!({ "max_price_cents": 1999 }))
            .expect_err("unknown field");
        assert!(error.to_string().contains("max_price_cents"), "{error}");

        let args: LibraryArgs =
            serde_json::from_value(json!({ "status": null, "limit": null })).expect("nulls");
        assert!(args.status.is_none() && args.limit.is_none());
    }

    #[test]
    fn rules_parse_from_tagged_objects() {
        let rule: RuleInput =
            serde_json::from_value(json!({ "type": "budget", "max_price": 20, "currency": "EUR" }))
                .expect("budget");
        assert_eq!(
            rule,
            RuleInput::Budget {
                max_price: 20.0,
                currency: "EUR".to_owned()
            }
        );
        let rule: RuleInput = serde_json::from_value(
            json!({ "type": "game_feedback", "game": "Hades", "verdict": "loved" }),
        )
        .expect("feedback");
        assert_eq!(
            rule,
            RuleInput::GameFeedback {
                game: GameRef::Name("Hades".to_owned()),
                verdict: GameVerdict::Loved
            }
        );
        assert!(
            serde_json::from_value::<RuleInput>(json!({ "type": "taste", "subject": "x" }))
                .is_err()
        );
    }
}
