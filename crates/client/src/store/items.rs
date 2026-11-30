//! `IStoreBrowseService/GetItems`: the primary per-game source.
//!
//! One batched call returns price, discount end, review summary, weighted
//! tags and Steam Deck status. The field names come from Valve's protobuf
//! definitions; the JSON rendering was not observed live, so every field is
//! optional and read leniently.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::json;
use steam_mcp_core::AppId;
use steam_mcp_core::model::{
    AppKind, DeckCompat, Platforms, Price, Release, ReviewSummary, StoreApp,
};

use super::Availability;
use crate::de;
use crate::region::Locale;
use crate::text;

/// How many community tags to ask for per app. Twenty is what the store
/// page itself shows and is plenty for similarity.
const TAG_COUNT: u32 = 20;

/// Where `assets.asset_url_format` is rooted. The format string itself only
/// holds the part after this prefix.
const ASSET_BASE: &str = "https://shared.akamai.steamstatic.com/store_item_assets/";

/// The `input_json` argument for a batch of apps.
pub(super) fn request(ids: &[AppId], locale: &Locale) -> serde_json::Value {
    json!({
        "ids": ids.iter().map(|id| json!({ "appid": id.0 })).collect::<Vec<_>>(),
        "context": {
            "language": locale.language,
            "country_code": locale.country,
        },
        "data_request": {
            "include_basic_info": true,
            "include_tag_count": TAG_COUNT,
            "include_reviews": true,
            "include_release": true,
            "include_platforms": true,
            "include_assets": true,
        },
    })
}

#[derive(Deserialize)]
pub(super) struct Items {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    pub(super) store_items: Vec<StoreItem>,
}

#[derive(Deserialize)]
pub(super) struct StoreItem {
    #[serde(default, deserialize_with = "de::opt_u32")]
    appid: Option<u32>,
    #[serde(default, deserialize_with = "de::opt_u32")]
    id: Option<u32>,
    #[serde(default, deserialize_with = "de::opt_u64")]
    item_type: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_u64")]
    success: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
    #[serde(default, rename = "type", deserialize_with = "de::opt_u64")]
    kind: Option<u64>,
    /// Whether the page is shown in the requested country.
    #[serde(default, deserialize_with = "de::opt_bool")]
    visible: Option<bool>,
    /// The app exists but is not offered in the requested country. The
    /// spelling is Steam's.
    #[serde(
        default,
        alias = "unavailable_for_country_restriction",
        deserialize_with = "de::bool_or_false"
    )]
    unvailable_for_country_restriction: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    is_free: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    is_early_access: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    is_coming_soon: bool,
    #[serde(default, deserialize_with = "de::lenient")]
    related_items: Option<Related>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    tagids: Vec<u32>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    tags: Vec<WeightedTag>,
    #[serde(default, deserialize_with = "de::lenient")]
    categories: Option<Categories>,
    #[serde(default, deserialize_with = "de::lenient")]
    reviews: Option<Reviews>,
    #[serde(default, deserialize_with = "de::lenient")]
    basic_info: Option<BasicInfo>,
    #[serde(default, deserialize_with = "de::lenient")]
    release: Option<WireRelease>,
    #[serde(default, deserialize_with = "de::lenient")]
    platforms: Option<WirePlatforms>,
    #[serde(default, deserialize_with = "de::lenient")]
    best_purchase_option: Option<PurchaseOption>,
    #[serde(default, deserialize_with = "de::lenient")]
    assets: Option<Assets>,
}

#[derive(Deserialize)]
struct Related {
    #[serde(default, deserialize_with = "de::opt_u32")]
    parent_appid: Option<u32>,
}

#[derive(Deserialize)]
struct WeightedTag {
    #[serde(default, deserialize_with = "de::opt_u32")]
    tagid: Option<u32>,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    weight: u64,
}

#[derive(Deserialize)]
struct Categories {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    supported_player_categoryids: Vec<u32>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    feature_categoryids: Vec<u32>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    controller_categoryids: Vec<u32>,
}

#[derive(Deserialize)]
struct Reviews {
    #[serde(default, deserialize_with = "de::lenient")]
    summary_filtered: Option<WireReviewSummary>,
}

#[derive(Deserialize)]
struct WireReviewSummary {
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    review_count: u64,
    #[serde(default, deserialize_with = "de::opt_u64")]
    percent_positive: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    review_score_label: Option<String>,
}

#[derive(Deserialize)]
struct BasicInfo {
    #[serde(default, deserialize_with = "de::opt_string")]
    short_description: Option<String>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    publishers: Vec<Creator>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    developers: Vec<Creator>,
}

#[derive(Deserialize)]
struct Creator {
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct WireRelease {
    #[serde(default, deserialize_with = "de::opt_i64")]
    steam_release_date: Option<i64>,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    is_coming_soon: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    is_early_access: bool,
}

#[derive(Deserialize)]
struct WirePlatforms {
    #[serde(default, deserialize_with = "de::bool_or_false")]
    windows: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    mac: bool,
    #[serde(default, deserialize_with = "de::bool_or_false")]
    steamos_linux: bool,
    #[serde(default, deserialize_with = "de::opt_u64")]
    steam_deck_compat_category: Option<u64>,
}

#[derive(Deserialize)]
struct PurchaseOption {
    /// 64-bit protobuf field, so Steam renders it as a string.
    #[serde(default, deserialize_with = "de::opt_u64")]
    final_price_in_cents: Option<u64>,
    /// Only present while discounted.
    #[serde(default, deserialize_with = "de::opt_u64")]
    original_price_in_cents: Option<u64>,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    discount_pct: u64,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    active_discounts: Vec<Discount>,
}

#[derive(Deserialize)]
struct Discount {
    #[serde(default, deserialize_with = "de::opt_i64")]
    discount_end_date: Option<i64>,
}

#[derive(Deserialize)]
struct Assets {
    #[serde(default, deserialize_with = "de::opt_string")]
    asset_url_format: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    header: Option<String>,
}

impl StoreItem {
    /// The app this entry describes, or `None` for packages and bundles.
    pub(super) fn app_id(&self) -> Option<AppId> {
        // `item_type` 0 is "app"; protobuf leaves default values out, so an
        // absent field also means 0.
        (self.item_type.unwrap_or(0) == 0)
            .then(|| self.appid.or(self.id))
            .flatten()
            .map(AppId)
    }

    /// Whether Steam returned a real store page. `success` is an `EResult`
    /// where 1 is OK; unknown ids come back as a bare entry with another
    /// code and no name. Country-restricted entries may omit `name` while
    /// still identifying the app as unavailable in the requested country.
    pub(super) fn is_usable(&self) -> bool {
        self.success.unwrap_or(1) == 1
            && (self.unvailable_for_country_restriction
                || self
                    .name
                    .as_deref()
                    .is_some_and(|name| !text::name(name).is_empty()))
    }

    /// What the entry says about the app in the requested country, as
    /// raw flags.
    pub(super) fn availability(&self) -> Availability {
        Availability {
            visible: self.visible,
            restricted_in_country: self.unvailable_for_country_restriction,
        }
    }

    pub(super) fn has_price(&self) -> bool {
        !self.is_free
            && !self.unvailable_for_country_restriction
            && self
                .best_purchase_option
                .as_ref()
                .is_some_and(|option| option.final_price_in_cents.is_some_and(|cents| cents > 0))
    }

    /// Maps the entry onto the domain model.
    ///
    /// `tag_names` resolves tag ids; `currency` is the ISO code for the
    /// request's country, which `GetItems` itself never states.
    pub(super) fn into_app(
        self,
        app_id: AppId,
        tag_names: &HashMap<u32, String>,
        currency: Option<&str>,
    ) -> StoreApp {
        let price = match (&self.best_purchase_option, currency) {
            (Some(option), Some(currency)) if !self.is_free => price(option, currency),
            _ => None,
        };
        let tags = self.tag_names(tag_names);
        let availability = self.availability().meaning();
        let (developers, publishers, short_description) = match self.basic_info {
            Some(info) => (
                names(info.developers),
                names(info.publishers),
                text::clean_opt(info.short_description, text::MAX_DESCRIPTION_CHARS),
            ),
            None => (Vec::new(), Vec::new(), None),
        };
        let release = self.release.as_ref();

        let name = self
            .name
            .as_deref()
            .map(text::name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("App {app_id}"));

        StoreApp {
            app_id,
            name,
            kind: match self.kind.unwrap_or(0) {
                0 => AppKind::Game,
                1 => AppKind::Demo,
                4 => AppKind::Dlc,
                6 => AppKind::Software,
                11 => AppKind::Soundtrack,
                _ => AppKind::Other,
            },
            short_description,
            is_free: self.is_free,
            price,
            availability,
            release: Release {
                date: release
                    .and_then(|release| release.steam_release_date)
                    .and_then(utc_date),
                coming_soon: self.is_coming_soon
                    || release.is_some_and(|release| release.is_coming_soon),
                early_access: self.is_early_access
                    || release.is_some_and(|release| release.is_early_access),
            },
            developers,
            publishers,
            // GetItems only carries genre ids, and no dictionary for them
            // exists outside the per-app `appdetails` endpoint. The
            // finer-grained tags cover the same ground.
            genres: Vec::new(),
            features: self.categories.as_ref().map(features).unwrap_or_default(),
            tags,
            platforms: self
                .platforms
                .as_ref()
                .map(|platforms| Platforms {
                    windows: platforms.windows,
                    mac: platforms.mac,
                    linux: platforms.steamos_linux,
                })
                .unwrap_or_default(),
            deck: self.platforms.as_ref().map(|platforms| {
                match platforms.steam_deck_compat_category.unwrap_or(0) {
                    1 => DeckCompat::Unsupported,
                    2 => DeckCompat::Playable,
                    3 => DeckCompat::Verified,
                    _ => DeckCompat::Unknown,
                }
            }),
            reviews: self
                .reviews
                .and_then(|reviews| reviews.summary_filtered)
                .and_then(review_summary),
            // The only sources for recent sentiment are per-app calls;
            // nothing in a batched response carries it.
            recent_reviews: None,
            // Would need `include_extra_details`, whose shape is unknown.
            metacritic: None,
            header_image: self.assets.as_ref().and_then(header_image),
            parent_app: self
                .related_items
                .and_then(|related| related.parent_appid)
                .filter(|parent| *parent != 0)
                .map(AppId),
        }
    }

    /// Tag names, most relevant first. Ids missing from the dictionary are
    /// skipped: a name is the only thing the rest of the system can use.
    fn tag_names(&self, names: &HashMap<u32, String>) -> Vec<String> {
        let mut weighted: Vec<(u32, u64)> = self
            .tags
            .iter()
            .filter_map(|tag| Some((tag.tagid?, tag.weight)))
            .collect();
        // Stable, so equal weights keep Steam's own order.
        weighted.sort_by_key(|(_, weight)| std::cmp::Reverse(*weight));
        let ordered: Vec<u32> = if weighted.is_empty() {
            self.tagids.clone()
        } else {
            weighted.into_iter().map(|(id, _)| id).collect()
        };
        text::labels(
            ordered.into_iter().filter_map(|id| names.get(&id).cloned()),
            text::MAX_TAGS_PER_APP,
        )
    }
}

fn names(creators: Vec<Creator>) -> Vec<String> {
    text::labels(
        creators.into_iter().filter_map(|creator| creator.name),
        text::MAX_LIST_ITEMS,
    )
}

fn price(option: &PurchaseOption, currency: &str) -> Option<Price> {
    let final_cents = option.final_price_in_cents?;
    Some(Price {
        currency: currency.to_owned(),
        initial_cents: option
            .original_price_in_cents
            .unwrap_or(final_cents)
            .max(final_cents),
        final_cents,
        discount_percent: u8::try_from(option.discount_pct.min(100)).unwrap_or(100),
        discount_ends_at: option
            .active_discounts
            .iter()
            .filter_map(|discount| discount.discount_end_date)
            .filter(|end| *end > 0)
            .min(),
    })
}

/// Steam publishes a review count and a rounded percentage, not the two
/// counts, so the split is reconstructed. It is exact to within half a
/// percent of the total, which is all the ratio is used for.
fn review_summary(summary: WireReviewSummary) -> Option<ReviewSummary> {
    let total = u32::try_from(summary.review_count).unwrap_or(u32::MAX);
    let percent = summary.percent_positive?.min(100);
    if total == 0 {
        return None;
    }
    let positive = u32::try_from((u64::from(total) * percent + 50) / 100).unwrap_or(total);
    Some(ReviewSummary {
        positive,
        negative: total - positive,
        label: text::clean_opt(summary.review_score_label, text::MAX_LABEL_CHARS),
    })
}

/// Calendar date in UTC. Steam shows release dates in Pacific time, so this
/// can be a day later than the store page; a precise instant is not
/// available in the model and a day does not matter to an advisor.
fn utc_date(unix_seconds: i64) -> Option<String> {
    if unix_seconds <= 0 {
        return None;
    }
    let timestamp = jiff::Timestamp::from_second(unix_seconds).ok()?;
    Some(
        timestamp
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date()
            .to_string(),
    )
}

fn header_image(assets: &Assets) -> Option<String> {
    let format = assets.asset_url_format.as_deref()?;
    let header = assets.header.as_deref().filter(|name| !name.is_empty())?;
    let url = format
        .contains("${FILENAME}")
        .then(|| format!("{ASSET_BASE}{}", format.replace("${FILENAME}", header)));
    text::https_url(url)
}

/// English names for the store's feature category ids.
///
/// GetItems returns ids only. The ids are the same ones `appdetails` returns
/// with a description, and have been stable for years; this is the subset an
/// advisor filters on ("co-op", "controller", "VR"). Ids not listed here are
/// dropped rather than guessed.
const FEATURE_NAMES: &[(u32, &str)] = &[
    (1, "Multi-player"),
    (2, "Single-player"),
    (9, "Co-op"),
    (18, "Partial Controller Support"),
    (20, "MMO"),
    (22, "Steam Achievements"),
    (23, "Steam Cloud"),
    (24, "Shared/Split Screen"),
    (27, "Cross-Platform Multiplayer"),
    (28, "Full controller support"),
    (29, "Steam Trading Cards"),
    (30, "Steam Workshop"),
    (35, "In-App Purchases"),
    (36, "Online PvP"),
    (37, "Shared/Split Screen PvP"),
    (38, "Online Co-op"),
    (39, "Shared/Split Screen Co-op"),
    (44, "Remote Play Together"),
    (47, "LAN PvP"),
    (48, "LAN Co-op"),
    (49, "PvP"),
    (53, "VR Supported"),
    (54, "VR Only"),
    (61, "HDR available"),
    (62, "Family Sharing"),
];

fn features(categories: &Categories) -> Vec<String> {
    let mut seen = Vec::new();
    categories
        .supported_player_categoryids
        .iter()
        .chain(&categories.feature_categoryids)
        .chain(&categories.controller_categoryids)
        .filter_map(|id| {
            let (_, name) = FEATURE_NAMES.iter().find(|(known, _)| known == id)?;
            if seen.contains(id) {
                return None;
            }
            seen.push(*id);
            Some((*name).to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(value: serde_json::Value) -> StoreItem {
        serde_json::from_value(value).expect("store items never fail to parse")
    }

    #[test]
    fn review_split_is_reconstructed_from_count_and_percent() {
        let summary = |count: u64, percent: Option<u64>| {
            review_summary(WireReviewSummary {
                review_count: count,
                percent_positive: percent,
                review_score_label: Some("Very Positive".to_owned()),
            })
        };
        let reviews = summary(919_492, Some(86)).expect("reviews");
        assert_eq!(reviews.total(), 919_492);
        assert_eq!(reviews.positive, 790_763);
        assert_eq!(reviews.label.as_deref(), Some("Very Positive"));
        assert_eq!(summary(0, Some(0)), None);
        // A count without a percentage cannot be split, so say nothing.
        assert_eq!(summary(10, None), None);
        let capped = summary(10, Some(250)).expect("reviews");
        assert_eq!((capped.positive, capped.negative), (10, 0));
    }

    #[test]
    fn packages_and_failed_lookups_are_not_apps() {
        assert_eq!(
            item(json!({"item_type": 1, "id": 5})).app_id(),
            None,
            "a package id is not an app id"
        );
        assert_eq!(item(json!({"id": 620})).app_id(), Some(AppId(620)));
        assert!(!item(json!({"appid": 1, "success": 42})).is_usable());
        assert!(!item(json!({"appid": 1, "success": 1})).is_usable());
        assert!(item(json!({"appid": 1, "name": "x"})).is_usable());
    }

    #[test]
    fn odd_shapes_degrade_to_unknown_instead_of_failing() {
        let odd = item(json!({
            "appid": "620",
            "success": "1",
            "name": "Portal 2",
            "type": "0",
            "is_free": 0,
            "tags": {"not": "a list"},
            "tagids": [19, "x", null, 492],
            "categories": [],
            "reviews": "none",
            "basic_info": null,
            "release": {"steam_release_date": "1303171200"},
            "platforms": {"windows": 1, "steam_deck_compat_category": "3"},
            "best_purchase_option": {"final_price_in_cents": 999, "discount_pct": "0"},
            "assets": {"asset_url_format": 5}
        }));
        assert!(odd.is_usable() && odd.has_price());
        let names = HashMap::from([(19, "Action".to_owned()), (492, "Indie".to_owned())]);
        let app = odd.into_app(AppId(620), &names, Some("USD"));
        assert_eq!(app.tags, ["Action", "Indie"]);
        assert_eq!(app.release.date.as_deref(), Some("2011-04-19"));
        assert_eq!(app.deck, Some(DeckCompat::Verified));
        assert!(app.platforms.windows && !app.platforms.linux);
        let price = app.price.expect("price");
        assert_eq!((price.initial_cents, price.final_cents), (999, 999));
        assert!(!price.is_discounted());
        assert!(app.features.is_empty() && app.reviews.is_none() && app.header_image.is_none());
    }

    #[test]
    fn price_is_withheld_without_a_currency() {
        let priced = item(json!({
            "appid": 1, "name": "x",
            "best_purchase_option": {"final_price_in_cents": "999"}
        }));
        assert_eq!(priced.into_app(AppId(1), &HashMap::new(), None).price, None);
    }

    #[test]
    fn features_are_named_once_and_unknown_ids_dropped() {
        let categories = Categories {
            supported_player_categoryids: vec![2, 1],
            feature_categoryids: vec![22, 9999, 2],
            controller_categoryids: vec![28],
        };
        assert_eq!(
            features(&categories),
            [
                "Single-player",
                "Multi-player",
                "Steam Achievements",
                "Full controller support"
            ]
        );
    }
}
