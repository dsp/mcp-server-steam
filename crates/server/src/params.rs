//! Tool inputs and the object-shaped tool outputs that wrap core lists.
//!
//! Field doc comments become the property descriptions a model reads in
//! `tools/list`, so they are written for a model: short, and saying what a
//! value does rather than what its type is.
//!
//! Conventions:
//! - Optional inputs are `Option`, so both an absent property and an explicit
//!   `null` mean "use the default". Defaults are stated in the description.
//! - Numbers are taken as clients really send them ([`Whole`], [`Decimal`]):
//!   `5`, `5.0` and `"5"` are the same page size.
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
// Bounds
// ---------------------------------------------------------------------------
//
// Every input is bounded: strings in length, arrays in size, numbers in
// range. A name is a store search and a search draws on the rate limit all
// users share, so an unbounded array is one caller starving the others.
// The same numbers are in the JSON Schema (`maxLength`, `maxItems`,
// `maximum`) and enforced in code, with an error that names the parameter.

/// Longest game name, search query or name filter, in characters.
pub const MAX_NAME_CHARS: usize = 200;
/// Longest trait ("Roguelike", "Co-op") of a single request, in characters.
pub const MAX_TRAIT_CHARS: usize = 60;
/// Longest memory id, in characters. Ids are short and server-made.
pub const MAX_ID_CHARS: usize = 64;
/// Most games one call may name.
pub const MAX_GAMES: usize = 5;
/// Most traits one list may hold.
pub const MAX_TRAITS: usize = 10;
/// Longest a memory may be set to last, in days: ten years.
pub const MAX_EXPIRY_DAYS: u32 = 3650;
/// Largest page offset.
pub const MAX_OFFSET: u32 = 100_000;
/// Largest playtime filter, in hours.
pub const MAX_HOURS: f64 = 1_000_000.0;

fn invalid(message: String) -> Error {
    Error::InvalidInput(message)
}

/// A trimmed string of at most `max` characters.
pub fn bounded_text(value: &str, field: &str, max: usize) -> Result<String, Error> {
    let trimmed = value.trim();
    if trimmed.chars().count() > max {
        return Err(invalid(format!(
            "`{field}` must be at most {max} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// An optional filter: trimmed, bounded, and absent when blank.
pub fn optional_text(
    value: Option<String>,
    field: &str,
    max: usize,
) -> Result<Option<String>, Error> {
    match value {
        Some(text) => Ok(Some(bounded_text(&text, field, max)?).filter(|text| !text.is_empty())),
        None => Ok(None),
    }
}

/// A whole number as clients send one: a JSON integer, a float without a
/// fraction (`5.0`, from clients that send every number as a float) or a
/// string of digits (`"5"`). The range is checked by [`whole`], which knows
/// the parameter's name, so this holds any whole number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Whole(pub i64);

impl<'de> Deserialize<'de> for Whole {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WholeVisitor;

        impl Visitor<'_> for WholeVisitor {
            type Value = Whole;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a whole number")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Whole, E> {
                Ok(Whole(i64::try_from(value).unwrap_or(i64::MAX)))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Whole, E> {
                Ok(Whole(value))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Whole, E> {
                // Every integer up to 2^53 is exact in an f64.
                const EXACT: f64 = 9_007_199_254_740_992.0;
                if value.fract() == 0.0 && (-EXACT..=EXACT).contains(&value) {
                    Ok(Whole(value as i64))
                } else {
                    Err(E::invalid_value(de::Unexpected::Float(value), &self))
                }
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Whole, E> {
                value
                    .trim()
                    .parse::<i64>()
                    .map(Whole)
                    .map_err(|_| E::invalid_value(de::Unexpected::Str(value), &self))
            }
        }

        deserializer.deserialize_any(WholeVisitor)
    }
}

impl JsonSchema for Whole {
    fn schema_name() -> Cow<'static, str> {
        "Whole".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "integer" })
    }
}

/// A decimal number as clients send one: a JSON number or a numeric string
/// (`"19.99"`). The range is checked where the parameter's name is known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decimal(pub f64);

impl<'de> Deserialize<'de> for Decimal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DecimalVisitor;

        impl Visitor<'_> for DecimalVisitor {
            type Value = Decimal;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Decimal, E> {
                Ok(Decimal(value as f64))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Decimal, E> {
                Ok(Decimal(value as f64))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Decimal, E> {
                Ok(Decimal(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Decimal, E> {
                let text = value.trim();
                // `f64::from_str` also reads "inf", "nan" and "1e5"; a
                // number written in a string is digits, a sign and a point.
                let plain = !text.is_empty()
                    && text
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+'));
                plain
                    .then(|| text.parse::<f64>().ok())
                    .flatten()
                    .map(Decimal)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Str(value), &self))
            }
        }

        deserializer.deserialize_any(DecimalVisitor)
    }
}

impl JsonSchema for Decimal {
    fn schema_name() -> Cow<'static, str> {
        "Decimal".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "number" })
    }
}

/// A whole number in `min..=max`, or `default` when absent. Out of range
/// is an error rather than a silent clamp: the schema declares the range,
/// and a model that ignores it should learn so.
pub fn whole(
    value: Option<Whole>,
    field: &str,
    min: u32,
    max: u32,
    default: u32,
) -> Result<u32, Error> {
    let Some(Whole(value)) = value else {
        return Ok(default);
    };
    u32::try_from(value)
        .ok()
        .filter(|value| (min..=max).contains(value))
        .ok_or_else(|| {
            invalid(format!(
                "`{field}` must be a whole number from {min} to {max}"
            ))
        })
}

/// An array of at most `max` items.
pub fn at_most<T>(items: &[T], field: &str, max: usize) -> Result<(), Error> {
    if items.len() > max {
        return Err(invalid(format!(
            "`{field}` takes at most {max} items, got {}; split the request or drop some",
            items.len()
        )));
    }
    Ok(())
}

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
        // Before anything else, whatever the text turns out to be: the
        // schema declares this length for the whole value.
        if text.chars().count() > MAX_NAME_CHARS {
            return Err(format!(
                "a game reference must be at most {MAX_NAME_CHARS} characters"
            ));
        }
        if text.bytes().all(|b| b.is_ascii_digit()) {
            return app_id(text.parse::<u64>().ok()).map(GameRef::App);
        }
        match game_url(text) {
            GameUrl::App(id) => app_id(id.parse::<u64>().ok()).map(GameRef::App),
            GameUrl::Foreign => Err("a game URL must be a Steam store page of the form \
                 https://store.steampowered.com/app/<id>; pass that, the app id or the name"
                .to_owned()),
            GameUrl::NotAUrl => Ok(GameRef::Name(text.to_owned())),
        }
    }
}

/// The hosts whose URLs name a game, each with the path segment that
/// precedes the app id.
const GAME_URL_HOSTS: [(&str, &str); 3] = [
    ("store.steampowered.com", "app"),
    ("steamcommunity.com", "app"),
    ("s.team", "a"),
];

enum GameUrl {
    /// A Steam page of one game; the digits of its app id.
    App(String),
    /// A URL, but not one that names a game.
    Foreign,
    NotAUrl,
}

/// Reads `text` as a URL of a game's Steam page.
///
/// The URL is parsed and its host compared, so the marker of a store URL
/// somewhere in the query or path of another site's URL counts for
/// nothing. A scheme may be missing (`store.steampowered.com/app/620`),
/// as people paste it.
fn game_url(text: &str) -> GameUrl {
    let lowered = text.to_ascii_lowercase();
    let with_scheme = lowered.starts_with("http://") || lowered.starts_with("https://");
    let bare_host = GAME_URL_HOSTS.iter().any(|(host, _)| {
        lowered
            .strip_prefix(host)
            .is_some_and(|rest| rest.starts_with('/'))
    });
    if !with_scheme && !bare_host {
        return GameUrl::NotAUrl;
    }
    let parsed = if with_scheme {
        url::Url::parse(text)
    } else {
        url::Url::parse(&format!("https://{text}"))
    };
    let Ok(parsed) = parsed else {
        return GameUrl::Foreign;
    };
    let Some(marker) = GAME_URL_HOSTS
        .iter()
        .find(|(host, _)| parsed.host_str() == Some(host))
        .map(|(_, marker)| *marker)
    else {
        return GameUrl::Foreign;
    };
    let mut segments = parsed.path_segments().into_iter().flatten();
    match (segments.next(), segments.next()) {
        (Some(first), Some(id))
            if first == marker && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) =>
        {
            GameUrl::App(id.to_owned())
        }
        _ => GameUrl::Foreign,
    }
}

fn app_id(value: Option<u64>) -> Result<AppId, String> {
    value
        .and_then(|id| u32::try_from(id).ok())
        .filter(|id| *id > 0)
        .map(AppId)
        .ok_or_else(|| "a Steam app id is a positive whole number".to_owned())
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

    // Declared as a string, the one type every schema consumer accepts;
    // a JSON number is accepted all the same.
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_NAME_CHARS,
            "description": "A game: Steam app id (\"620\"), store URL \
                (https://store.steampowered.com/app/620) or name (\"Portal 2\"). \
                Prefer the app id when you have one; names are resolved by store search."
        })
    }
}

// ---------------------------------------------------------------------------
// Prices
// ---------------------------------------------------------------------------

/// Largest price accepted in a tool input, in major units. A budget in a
/// high-denomination currency (1,500,000 IDR, 2,000,000 VND) is an
/// ordinary amount, so the bound is far above those. It is also low enough
/// that the conversion is exact: 1e9 * 100 is far below 2^53, where an
/// `f64` stops holding every integer, and below `u64::MAX`.
pub const MAX_PRICE: f64 = 1_000_000_000.0;

/// Converts a decimal amount (`19.99`) to minor units (`1999`).
///
/// Steam reports every currency in hundredths, including those without a
/// minor unit in everyday use, so 3000 JPY is 300000 here as it is there.
pub fn minor_units(amount: f64, field: &str) -> Result<u64, Error> {
    if !amount.is_finite() || !(0.0..=MAX_PRICE).contains(&amount) {
        return Err(Error::InvalidInput(format!(
            "`{field}` must be a decimal amount from 0 to {MAX_PRICE}, in the currency's main \
             unit, such as 19.99"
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
    #[schemars(length(max = 200))]
    pub name_contains: Option<String>,
    /// Keep only games played at least this many hours.
    #[schemars(range(min = 0, max = 1_000_000))]
    pub min_hours: Option<Decimal>,
    /// Keep only games played at most this many hours.
    #[schemars(range(min = 0, max = 1_000_000))]
    pub max_hours: Option<Decimal>,
    /// Page size. Default 50, at most 200.
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<Whole>,
    /// Rows to skip; pass `next_offset` of the previous page.
    #[schemars(range(min = 0, max = 100_000))]
    pub offset: Option<Whole>,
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
    #[schemars(length(min = 1, max = 200))]
    pub query: String,
    /// Default 8, at most 25.
    #[schemars(range(min = 1, max = 25))]
    pub limit: Option<Whole>,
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
    pub limit: Option<Whole>,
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
    pub min_discount_percent: Option<Whole>,
    /// Price ceiling as a decimal amount in the store currency, e.g. 19.99.
    #[schemars(range(min = 0, max = 1_000_000_000))]
    pub max_price: Option<Decimal>,
    /// Default 10, at most 50.
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<Whole>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecommendArgs {
    /// Where to look. Default: backlog, wishlist and store.
    #[schemars(length(max = 4))]
    pub sources: Option<Vec<RecommendationSource>>,
    /// Find games like these, at most five (adds the `similar` source).
    #[schemars(length(max = 5))]
    pub similar_to: Option<Vec<GameRef>>,
    /// Up to ten traits to favour for this request only, e.g. the current mood: "Cozy", "Co-op".
    #[schemars(length(max = 10), inner(length(max = 60)))]
    pub include_traits: Option<Vec<String>>,
    /// Up to ten traits to exclude for this request only.
    #[schemars(length(max = 10), inner(length(max = 60)))]
    pub exclude_traits: Option<Vec<String>>,
    /// Price ceiling as a decimal amount in the store currency, e.g. 19.99.
    #[schemars(range(min = 0, max = 1_000_000_000))]
    pub max_price: Option<Decimal>,
    /// Only games discounted right now (owned games are unaffected). Default false.
    pub on_sale_only: Option<bool>,
    /// Allow games recommended in the last few weeks to appear again. Default false.
    pub allow_repeats: Option<bool>,
    /// Default 8, at most 20.
    #[schemars(range(min = 1, max = 20))]
    pub limit: Option<Whole>,
}

/// The machine-applicable meaning of a memory, as a model writes it: the
/// domain's rule with the two conveniences every tool input has, prices as
/// decimal amounts and games by id or name.
///
/// Advertised as one flat object (see the `JsonSchema` implementation),
/// which every schema consumer accepts and a model fills in more reliably
/// than a union of six shapes, and parsed as exactly that object: whatever
/// the schema allows, this reads. A client that fills the fields a rule
/// type does not use with `null` or `""` (strict-schema clients do) means
/// "absent". [`RuleInput::check`] then decides per type, with errors that
/// name the field and the rule type.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    #[serde(rename = "type")]
    pub kind: Option<RuleType>,
    pub subject: Option<String>,
    pub sentiment: Option<Sentiment>,
    pub max_price: Option<Decimal>,
    pub currency: Option<String>,
    pub percent: Option<Whole>,
    pub require: Option<PlatformRequirement>,
    /// Read by [`RuleInput::check`], so that an empty string on a rule that
    /// takes no game is "absent" instead of a malformed reference.
    pub game: Option<serde_json::Value>,
    pub verdict: Option<GameVerdict>,
}

/// Which rule a [`RuleInput`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleType {
    Taste,
    Budget,
    MinDiscount,
    Platform,
    MinReviewScore,
    GameFeedback,
}

impl RuleType {
    const ALL: [RuleType; 6] = [
        RuleType::Taste,
        RuleType::Budget,
        RuleType::MinDiscount,
        RuleType::Platform,
        RuleType::MinReviewScore,
        RuleType::GameFeedback,
    ];

    fn name(self) -> &'static str {
        match self {
            RuleType::Taste => "taste",
            RuleType::Budget => "budget",
            RuleType::MinDiscount => "min_discount",
            RuleType::Platform => "platform",
            RuleType::MinReviewScore => "min_review_score",
            RuleType::GameFeedback => "game_feedback",
        }
    }

    /// The fields a rule of this type takes: all of them, and no others.
    fn fields(self) -> &'static [&'static str] {
        match self {
            RuleType::Taste => &["subject", "sentiment"],
            RuleType::Budget => &["max_price", "currency"],
            RuleType::MinDiscount | RuleType::MinReviewScore => &["percent"],
            RuleType::Platform => &["require"],
            RuleType::GameFeedback => &["game", "verdict"],
        }
    }
}

/// A [`RuleInput`] that passed [`RuleInput::check`]: one rule, complete and
/// within bounds. The game of a feedback rule is still a reference; the
/// tool resolves it.
#[derive(Debug, Clone, PartialEq)]
pub enum CheckedRule {
    Taste {
        subject: String,
        sentiment: Sentiment,
    },
    Budget {
        max_price_cents: u64,
        currency: String,
    },
    MinDiscount {
        percent: u8,
    },
    Platform {
        require: PlatformRequirement,
    },
    MinReviewScore {
        percent: u8,
    },
    GameFeedback {
        game: GameRef,
        verdict: GameVerdict,
    },
}

impl RuleInput {
    /// Checks the rule as its type demands: every field the type takes is
    /// present and within bounds, and no field of another type carries a
    /// value. Each error names the field as the caller wrote it
    /// (`rule.currency`) and the rule type.
    pub fn check(self) -> Result<CheckedRule, Error> {
        let Some(kind) = self.kind else {
            let names: Vec<&str> = RuleType::ALL.iter().map(|kind| kind.name()).collect();
            return Err(invalid(format!(
                "`rule.type` is required: one of {}",
                names.join(", ")
            )));
        };
        let takes = kind.fields();
        let wanted = takes
            .iter()
            .map(|field| format!("`{field}`"))
            .collect::<Vec<_>>()
            .join(" and ");
        let name = kind.name();

        // An empty string is how some clients spell "absent".
        let blank = |text: &Option<String>| text.as_deref().is_none_or(|t| t.trim().is_empty());
        let game = self.game.filter(|value| match value {
            serde_json::Value::String(text) => !text.trim().is_empty(),
            _ => true,
        });
        let present = [
            ("subject", !blank(&self.subject)),
            ("sentiment", self.sentiment.is_some()),
            ("max_price", self.max_price.is_some()),
            ("currency", !blank(&self.currency)),
            ("percent", self.percent.is_some()),
            ("require", self.require.is_some()),
            ("game", game.is_some()),
            ("verdict", self.verdict.is_some()),
        ];
        for (field, given) in present {
            if given && !takes.contains(&field) {
                return Err(invalid(format!(
                    "`rule.{field}` does not belong to a {name} rule, which takes {wanted}; \
                     remove it or change `rule.type`"
                )));
            }
            if !given && takes.contains(&field) {
                return Err(invalid(format!(
                    "`rule.{field}` is required for a {name} rule, which takes {wanted}"
                )));
            }
        }
        let missing = || invalid(format!("a {name} rule takes {wanted}"));
        let percent = |value: Option<Whole>| -> Result<u8, Error> {
            let value = whole(value, "rule.percent", 1, 100, 0)?;
            u8::try_from(value).map_err(|_| missing())
        };

        Ok(match kind {
            RuleType::Taste => CheckedRule::Taste {
                subject: bounded_text(
                    &self.subject.unwrap_or_default(),
                    "rule.subject",
                    steam_mcp_core::memory::MAX_SUBJECT_CHARS,
                )?,
                sentiment: self.sentiment.ok_or_else(missing)?,
            },
            RuleType::Budget => {
                let currency = self
                    .currency
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_uppercase();
                if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_uppercase()) {
                    return Err(invalid(
                        "`rule.currency` must be a three-letter ISO 4217 code such as EUR"
                            .to_owned(),
                    ));
                }
                let Decimal(amount) = self.max_price.ok_or_else(missing)?;
                CheckedRule::Budget {
                    max_price_cents: minor_units(amount, "rule.max_price")?,
                    currency,
                }
            }
            RuleType::MinDiscount => CheckedRule::MinDiscount {
                percent: percent(self.percent)?,
            },
            RuleType::MinReviewScore => CheckedRule::MinReviewScore {
                percent: percent(self.percent)?,
            },
            RuleType::Platform => CheckedRule::Platform {
                require: self.require.ok_or_else(missing)?,
            },
            RuleType::GameFeedback => CheckedRule::GameFeedback {
                game: GameRef::deserialize(game.ok_or_else(missing)?).map_err(|problem| {
                    invalid(format!(
                        "`rule.game`: {}",
                        crate::errors::plain_words(&problem.to_string())
                    ))
                })?,
                verdict: self.verdict.ok_or_else(missing)?,
            },
        })
    }
}

impl JsonSchema for RuleInput {
    fn schema_name() -> Cow<'static, str> {
        "RuleInput".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let described = |mut schema: schemars::Schema, description: &str| {
            schema.insert("description".to_owned(), description.into());
            schema
        };
        let sentiment = described(
            generator.subschema_for::<Sentiment>(),
            "For taste: how strongly.",
        );
        let require = described(
            generator.subschema_for::<PlatformRequirement>(),
            "For platform: what a game must run on.",
        );
        let verdict = described(
            generator.subschema_for::<GameVerdict>(),
            "For game_feedback: what the user thinks of the game.",
        );
        let game = described(
            generator.subschema_for::<GameRef>(),
            "For game_feedback: app id, store URL or name.",
        );
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "type": {
                    "type": "string",
                    "enum": [
                        "taste", "budget", "min_discount", "platform", "min_review_score",
                        "game_feedback"
                    ],
                    "description": "Which rule; it decides the other fields. taste: subject and \
                        sentiment. budget: max_price and currency. min_discount: percent. \
                        platform: require. min_review_score: percent. game_feedback: game and \
                        verdict."
                },
                "subject": {
                    "type": "string",
                    "maxLength": steam_mcp_core::memory::MAX_SUBJECT_CHARS,
                    "description": "For taste: a tag, genre, store feature, developer or \
                        publisher, e.g. \"Roguelike\", \"Co-op\", \"FromSoftware\"."
                },
                "sentiment": sentiment,
                "max_price": {
                    "type": "number",
                    "minimum": 0,
                    "maximum": MAX_PRICE,
                    "description": "For budget: never recommend buying above this decimal \
                        amount, e.g. 20 or 19.99 (not cents)."
                },
                "currency": {
                    "type": "string",
                    "minLength": 3,
                    "maxLength": 3,
                    "description": "For budget: ISO 4217 code of the user's store currency, as \
                        shown in prices from other tools."
                },
                "percent": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "For min_discount: only recommend buying at or above this \
                        discount. For min_review_score: only recommend games with at least \
                        this share of positive reviews."
                },
                "require": require,
                "game": game,
                "verdict": verdict
            },
            "required": ["type"],
            "additionalProperties": false
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveMemoryArgs {
    /// What the user said, in their words, at most 500 characters.
    #[schemars(length(min = 1, max = 500))]
    pub text: String,
    /// Attach whenever the statement maps onto one; only rules are applied automatically.
    pub rule: Option<RuleInput>,
    /// Forget the memory after this many days, for passing moods. Omit for lasting preferences.
    #[schemars(range(min = 1, max = 3650))]
    pub expires_in_days: Option<Whole>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListMemoriesArgs {
    /// Keep only memories of this kind.
    pub kind: Option<MemoryKind>,
    /// Keep only memories whose text contains this (case-insensitive).
    #[schemars(length(max = 200))]
    pub query: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateMemoryArgs {
    /// Memory id from `list_memories` or `save_memory`.
    #[schemars(length(min = 1, max = 64))]
    pub id: String,
    /// New text, in the user's words, at most 500 characters.
    #[schemars(length(min = 1, max = 500))]
    pub text: Option<String>,
    /// New rule, replacing the current one.
    pub rule: Option<RuleInput>,
    /// Remove the rule, turning the memory into a note. Default false.
    pub clear_rule: Option<bool>,
    /// New expiry, counted in days from now.
    #[schemars(range(min = 1, max = 3650))]
    pub expires_in_days: Option<Whole>,
    /// Remove the expiry so the memory lasts. Default false.
    pub clear_expiry: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteMemoryArgs {
    /// Memory id from `list_memories`.
    #[schemars(length(min = 1, max = 64))]
    pub id: String,
}

/// The phrase `delete_all_memories` requires, so a model cannot wipe a
/// user's memories with a default-looking argument.
pub const DELETE_ALL_CONFIRMATION: &str = "delete all my memories";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteAllMemoriesArgs {
    /// Must be exactly "delete all my memories".
    #[schemars(length(max = 64))]
    pub confirm: String,
}

// ---------------------------------------------------------------------------
// Outputs
// ---------------------------------------------------------------------------
//
// Structured tool output must be a JSON object at the top level for the
// widest client support, so lists from the domain get a one-field wrapper.

/// How a game given by name was resolved. Text and structured output must
/// say the same, and "that was the top store match, not an exact one" is a
/// fact a decision rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedGame {
    /// The name as the caller gave it.
    pub query: String,
    pub app_id: AppId,
    /// The store's name of the game it was resolved to.
    pub name: String,
    /// False when the top store match was taken without a name match.
    pub exact: bool,
}

/// A tool output plus how the games named in the request were resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WithResolved<T> {
    #[serde(flatten)]
    pub output: T,
    /// One entry per game the request gave by name. Absent when none was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<ResolvedGame>,
}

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
    /// No full analysis was run: the server or this user had as many
    /// running, or recently started, as it allows. The profile is the
    /// quick one.
    Busy,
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
        // Ordinary budgets in high-denomination currencies.
        assert_eq!(
            minor_units(1_500_000.0, "max_price").ok(),
            Some(150_000_000)
        );
        assert_eq!(
            minor_units(MAX_PRICE, "max_price").ok(),
            Some(100_000_000_000)
        );
        // The largest amounts convert exactly.
        assert_eq!(
            minor_units(999_999_999.99, "max_price").ok(),
            Some(99_999_999_999)
        );
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e12, MAX_PRICE + 1.0] {
            let error = minor_units(bad, "max_price").expect_err("rejected");
            assert!(
                matches!(&error, Error::InvalidInput(m)
                    if m.contains("`max_price`") && m.contains("from 0 to 1000000000")),
                "{error}"
            );
        }
    }

    #[test]
    fn strings_arrays_and_numbers_are_bounded() {
        assert_eq!(
            bounded_text("  hades ", "query", 200).ok(),
            Some("hades".to_owned())
        );
        let error = bounded_text(&"x".repeat(201), "query", 200).expect_err("too long");
        assert!(
            matches!(&error, Error::InvalidInput(m) if m == "`query` must be at most 200 characters")
        );
        // Characters, not bytes.
        assert!(bounded_text(&"é".repeat(200), "query", 200).is_ok());
        assert_eq!(
            optional_text(Some("  ".to_owned()), "query", 200).ok(),
            Some(None)
        );
        assert_eq!(whole(None, "limit", 1, 20, 8).ok(), Some(8));
        assert!(whole(Some(Whole(21)), "limit", 1, 20, 8).is_err());
        assert!(at_most(&[1, 2, 3], "games", 3).is_ok());
        let error = at_most(&[0; 400], "similar_to", 5).expect_err("too many");
        assert!(
            matches!(&error, Error::InvalidInput(m) if m.starts_with("`similar_to` takes at most 5 items, got 400"))
        );
        // A name longer than any game's is refused when the argument is parsed.
        assert!(game(json!("x".repeat(201))).is_err());
        assert!(game(json!("x".repeat(200))).is_ok());
    }

    #[test]
    fn the_rule_schema_is_one_flat_object() {
        let schema = serde_json::to_value(schemars::schema_for!(RuleInput)).expect("json");
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["type"]));
        assert_eq!(schema["additionalProperties"], false);
        assert!(schema.get("oneOf").is_none());
        let mut fields: Vec<&str> = schema["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "currency",
                "game",
                "max_price",
                "percent",
                "require",
                "sentiment",
                "subject",
                "type",
                "verdict"
            ]
        );
        // Every `type` the schema offers is one the parser knows.
        let complete = json!({
            "subject": "Roguelike", "sentiment": "love", "max_price": 20, "currency": "EUR",
            "percent": 50, "require": "linux", "game": "620", "verdict": "loved"
        });
        for name in schema["properties"]["type"]["enum"]
            .as_array()
            .expect("enum")
        {
            let wanted: Vec<&str> = match name.as_str().expect("string") {
                "taste" => vec!["subject", "sentiment"],
                "budget" => vec!["max_price", "currency"],
                "min_discount" | "min_review_score" => vec!["percent"],
                "platform" => vec!["require"],
                "game_feedback" => vec!["game", "verdict"],
                other => panic!("unknown rule type {other}"),
            };
            let mut rule = serde_json::Map::new();
            rule.insert("type".to_owned(), name.clone());
            for field in wanted {
                rule.insert(field.to_owned(), complete[field].clone());
            }
            serde_json::from_value::<RuleInput>(rule.into())
                .expect("parses")
                .check()
                .expect("complete");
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

    fn rule(value: serde_json::Value) -> Result<CheckedRule, String> {
        serde_json::from_value::<RuleInput>(value)
            .map_err(|e| e.to_string())?
            .check()
            .map_err(|e| match e {
                Error::InvalidInput(message) => message,
                other => other.to_string(),
            })
    }

    #[test]
    fn rules_are_read_from_the_flat_object_the_schema_declares() {
        assert_eq!(
            rule(json!({ "type": "budget", "max_price": 20, "currency": "eur" })),
            Ok(CheckedRule::Budget {
                max_price_cents: 2000,
                currency: "EUR".to_owned()
            })
        );
        assert_eq!(
            rule(json!({ "type": "game_feedback", "game": "Hades", "verdict": "loved" })),
            Ok(CheckedRule::GameFeedback {
                game: GameRef::Name("Hades".to_owned()),
                verdict: GameVerdict::Loved
            })
        );
        assert_eq!(
            rule(json!({ "type": "game_feedback", "game": 620, "verdict": "loved" })),
            Ok(CheckedRule::GameFeedback {
                game: GameRef::App(AppId(620)),
                verdict: GameVerdict::Loved
            })
        );
        assert_eq!(
            rule(json!({ "type": "min_discount", "percent": "50" })),
            Ok(CheckedRule::MinDiscount { percent: 50 })
        );
    }

    /// A strict-schema client sends every property and fills the unused
    /// ones with `null` (or `""`): the schema allows it, so it must parse.
    #[test]
    fn fields_a_rule_type_does_not_use_may_be_null_or_empty() {
        let budget = Ok(CheckedRule::Budget {
            max_price_cents: 2000,
            currency: "EUR".to_owned(),
        });
        assert_eq!(
            rule(json!({
                "type": "budget", "max_price": 20, "currency": "EUR", "subject": null,
                "sentiment": null, "percent": null, "require": null, "game": null,
                "verdict": null
            })),
            budget
        );
        assert_eq!(
            rule(json!({
                "type": "budget", "max_price": 20, "currency": "EUR", "subject": "", "game": " "
            })),
            budget
        );
        assert_eq!(
            rule(json!({
                "type": "taste", "subject": "Roguelike", "sentiment": "love", "max_price": null,
                "currency": null
            })),
            Ok(CheckedRule::Taste {
                subject: "Roguelike".to_owned(),
                sentiment: Sentiment::Love
            })
        );
    }

    #[test]
    fn rule_errors_name_the_field_and_the_rule_type() {
        for (input, expected) in [
            (
                json!({}),
                "`rule.type` is required: one of taste, budget, min_discount, platform, \
                 min_review_score, game_feedback",
            ),
            (
                json!({ "type": null, "subject": "a" }),
                "`rule.type` is required: one of taste, budget, min_discount, platform, \
                 min_review_score, game_feedback",
            ),
            (
                json!({ "type": "taste", "subject": "x" }),
                "`rule.sentiment` is required for a taste rule, which takes `subject` and \
                 `sentiment`",
            ),
            (
                json!({ "type": "taste", "subject": "  ", "sentiment": "love" }),
                "`rule.subject` is required for a taste rule, which takes `subject` and \
                 `sentiment`",
            ),
            (
                json!({ "type": "budget", "max_price": 20 }),
                "`rule.currency` is required for a budget rule, which takes `max_price` and \
                 `currency`",
            ),
            (
                json!({ "type": "budget", "max_price": 20, "currency": "EUR", "percent": 50 }),
                "`rule.percent` does not belong to a budget rule, which takes `max_price` and \
                 `currency`; remove it or change `rule.type`",
            ),
            (
                json!({ "type": "budget", "max_price": 20, "currency": "EURO" }),
                "`rule.currency` must be a three-letter ISO 4217 code such as EUR",
            ),
            (
                json!({ "type": "min_discount", "percent": 0 }),
                "`rule.percent` must be a whole number from 1 to 100",
            ),
            (
                json!({ "type": "min_review_score", "percent": 256 }),
                "`rule.percent` must be a whole number from 1 to 100",
            ),
            (
                json!({ "type": "game_feedback", "verdict": "loved" }),
                "`rule.game` is required for a game_feedback rule, which takes `game` and \
                 `verdict`",
            ),
            (
                json!({ "type": "game_feedback", "game": true, "verdict": "loved" }),
                "`rule.game`: expected a Steam app id, a store URL or a game name, got a boolean",
            ),
        ] {
            assert_eq!(rule(input.clone()), Err(expected.to_owned()), "{input}");
        }
        // A field no rule has is still refused.
        let error = rule(json!({ "type": "budget", "max_price_cents": 2000, "currency": "EUR" }))
            .expect_err("unknown field");
        assert!(error.contains("max_price_cents"), "{error}");
    }

    #[test]
    fn numbers_are_read_as_clients_send_them() {
        let whole_of = |value: serde_json::Value| {
            serde_json::from_value::<Whole>(value)
                .map(|Whole(n)| n)
                .map_err(|e| e.to_string())
        };
        assert_eq!(whole_of(json!(5)), Ok(5));
        assert_eq!(whole_of(json!(5.0)), Ok(5));
        assert_eq!(whole_of(json!("5")), Ok(5));
        assert_eq!(whole_of(json!(-1)), Ok(-1));
        assert_eq!(whole_of(json!(4_294_967_296_u64)), Ok(4_294_967_296));
        assert_eq!(
            whole_of(json!(5.5)),
            Err("invalid value: floating point `5.5`, expected a whole number".to_owned())
        );
        assert_eq!(
            whole_of(json!("five")),
            Err("invalid value: string \"five\", expected a whole number".to_owned())
        );
        assert_eq!(
            whole_of(json!(true)),
            Err("invalid type: boolean `true`, expected a whole number".to_owned())
        );

        let decimal_of = |value: serde_json::Value| {
            serde_json::from_value::<Decimal>(value)
                .map(|Decimal(n)| n)
                .map_err(|e| e.to_string())
        };
        assert_eq!(decimal_of(json!(19.99)), Ok(19.99));
        assert_eq!(decimal_of(json!(20)), Ok(20.0));
        assert_eq!(decimal_of(json!("19.99")), Ok(19.99));
        for bad in [
            json!("inf"),
            json!("NaN"),
            json!("1e300"),
            json!(""),
            json!([1]),
        ] {
            assert!(decimal_of(bad.clone()).is_err(), "{bad}");
        }
        // The range check names the parameter, whatever the size.
        for bad in [-1, 0, 201, i64::MAX] {
            let error = whole(Some(Whole(bad)), "limit", 1, 200, 50).expect_err("out of range");
            assert!(
                matches!(&error, Error::InvalidInput(m)
                    if m == "`limit` must be a whole number from 1 to 200"),
                "{error}"
            );
        }
    }

    /// The host decides, not a marker somewhere in the text.
    #[test]
    fn only_urls_of_a_steam_host_name_a_game() {
        let hades = Ok(GameRef::App(AppId(1_145_360)));
        for good in [
            "https://store.steampowered.com/app/1145360/Hades/",
            "http://store.steampowered.com/app/1145360",
            "HTTPS://STORE.STEAMPOWERED.COM/app/1145360",
            "store.steampowered.com/app/1145360/Hades/",
            "https://steamcommunity.com/app/1145360/discussions/",
            "https://s.team/a/1145360",
        ] {
            assert_eq!(game(json!(good)), hades, "{good}");
        }
        for bad in [
            "https://evil.example/?store.steampowered.com/app/1145360",
            "https://evil.example/store.steampowered.com/app/1145360",
            "https://store.steampowered.com.evil.example/app/1145360",
            "https://store.steampowered.com@evil.example/app/1145360",
            "https://store.steampowered.com/app/1145360x",
            "https://store.steampowered.com/sub/1145360",
            "https://steamcommunity.com/id/1145360",
            "https://store.steampowered.com/app/",
            "https://example.com/app/620",
        ] {
            let error = game(json!(bad)).expect_err(bad);
            assert!(
                error.contains("a game URL must be a Steam store page"),
                "{bad}: {error}"
            );
        }
        // The marker inside free text is a name like any other, and the
        // length limit holds whatever the text contains.
        assert!(matches!(
            game(json!("x store.steampowered.com/app/1145360")),
            Ok(GameRef::Name(_))
        ));
        let long = format!(
            "https://store.steampowered.com/app/1145360/{}",
            "x".repeat(300)
        );
        assert_eq!(
            game(json!(long)),
            Err("a game reference must be at most 200 characters".to_owned())
        );
        let padded = format!("{} store.steampowered.com/app/1145360", "x".repeat(300));
        assert!(game(json!(padded)).is_err());
    }
}
