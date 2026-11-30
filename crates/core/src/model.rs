//! Plain data describing Steam accounts, libraries and store apps.
//!
//! These are *our* shapes, not Steam's wire formats. The client crate maps
//! Steam's responses onto them, so the rest of the workspace never sees
//! Steam's quirks (minutes vs hours, cents as integers, `0` meaning "never").
//!
//! Conventions:
//! - durations are whole minutes (`*_minutes`), as Steam reports them;
//! - instants are unix seconds (`i64`);
//! - money is integer minor units (`*_cents`) plus an ISO 4217 currency.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ids::{AppId, SteamId};

/// Unix timestamp in seconds.
pub type UnixSeconds = i64;

/// Store region: decides currency, regional pricing and text language.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct Region {
    /// ISO 3166-1 alpha-2 country code, upper case (Steam's `cc`).
    pub country: String,
    /// Steam language name such as `english` or `german` (Steam's `l`).
    pub language: String,
}

impl Default for Region {
    fn default() -> Self {
        Region {
            country: "US".into(),
            language: "english".into(),
        }
    }
}

/// Who may see a Steam profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProfileVisibility {
    Public,
    FriendsOnly,
    Private,
    Unknown,
}

/// Public facts about a Steam account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlayerSummary {
    pub steam_id: SteamId,
    pub persona_name: String,
    pub profile_url: String,
    pub avatar_url: Option<String>,
    pub visibility: ProfileVisibility,
    /// Account creation time; absent for private profiles.
    pub created_at: Option<UnixSeconds>,
    /// ISO country code the user set on their profile, if public.
    pub country: Option<String>,
}

/// One game in a user's library.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OwnedGame {
    pub app_id: AppId,
    pub name: String,
    /// Total playtime across all platforms.
    pub playtime_minutes: u32,
    /// Playtime in the trailing two weeks (0 when not played recently).
    pub playtime_2weeks_minutes: u32,
    /// Last time the game was launched; `None` when never played or unknown.
    pub last_played: Option<UnixSeconds>,
    /// Portion of `playtime_minutes` played on Steam Deck.
    pub playtime_deck_minutes: u32,
}

impl OwnedGame {
    pub fn is_played(&self) -> bool {
        self.playtime_minutes > 0
    }

    pub fn playtime_hours(&self) -> f64 {
        f64::from(self.playtime_minutes) / 60.0
    }
}

/// One entry of a user's wishlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WishlistItem {
    pub app_id: AppId,
    /// User-assigned rank; lower is more wanted. 0 means unranked.
    pub priority: u32,
    pub added_at: Option<UnixSeconds>,
}

/// A user's progress through one game's achievements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AchievementProgress {
    pub app_id: AppId,
    pub unlocked: u32,
    pub total: u32,
    /// Time the most recent achievement was unlocked.
    pub last_unlocked_at: Option<UnixSeconds>,
}

impl AchievementProgress {
    /// Completion in the range 0.0..=1.0, or `None` when the game has no achievements.
    pub fn completion(&self) -> Option<f64> {
        (self.total > 0).then(|| f64::from(self.unlocked) / f64::from(self.total))
    }
}

/// What kind of thing a store app is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppKind {
    Game,
    Dlc,
    Demo,
    Software,
    Soundtrack,
    Other,
}

/// A price as currently listed in one region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Price {
    /// ISO 4217 currency code.
    pub currency: String,
    /// Regular price in minor units.
    pub initial_cents: u64,
    /// Price to pay now in minor units.
    pub final_cents: u64,
    /// 0 when not discounted.
    pub discount_percent: u8,
    /// When the current discount ends, if Steam says.
    pub discount_ends_at: Option<UnixSeconds>,
}

impl Price {
    pub fn is_discounted(&self) -> bool {
        self.discount_percent > 0 && self.final_cents < self.initial_cents
    }
}

/// Aggregate of user reviews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewSummary {
    pub positive: u32,
    pub negative: u32,
    /// Steam's label, such as "Very Positive".
    pub label: Option<String>,
}

impl ReviewSummary {
    pub fn total(&self) -> u32 {
        self.positive.saturating_add(self.negative)
    }

    /// Share of positive reviews in 0.0..=1.0, or `None` without reviews.
    pub fn positive_ratio(&self) -> Option<f64> {
        let total = self.total();
        (total > 0).then(|| f64::from(self.positive) / f64::from(total))
    }
}

/// Operating systems a game runs on natively.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Platforms {
    pub windows: bool,
    pub mac: bool,
    pub linux: bool,
}

/// Valve's Steam Deck compatibility rating.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DeckCompat {
    Unsupported,
    Unknown,
    Playable,
    Verified,
}

/// Release state of a store app.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Release {
    /// Release date as `YYYY-MM-DD` when Steam gives a precise date.
    pub date: Option<String>,
    /// True when the app is not out yet.
    pub coming_soon: bool,
    /// True while the app is in Early Access.
    pub early_access: bool,
}

/// Whether a store page can be bought from in the region it was asked for.
///
/// This is what the store said, not what a missing price suggests: a page
/// without a price is "price unknown" unless the store also said why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// Listed in the region, or the source said nothing to the contrary.
    #[default]
    Available,
    /// The app exists but the store does not sell it in this country.
    NotSoldInCountry,
    /// The page still exists but the store no longer shows it: delisted
    /// or hidden. People who own the game keep it.
    Delisted,
}

impl Availability {
    pub fn is_available(&self) -> bool {
        *self == Availability::Available
    }
}

/// Everything we know about one store app in one region.
///
/// Fields are optional or empty when the upstream did not provide them; the
/// logic treats missing data as "unknown", never as a negative signal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StoreApp {
    pub app_id: AppId,
    pub name: String,
    pub kind: AppKind,
    pub short_description: Option<String>,
    pub is_free: bool,
    /// `None` for free and unreleased apps, for apps that are not sold in
    /// the region (see `availability`), and when the price is not known:
    /// a price too old to quote is removed from a page that is served
    /// while the store cannot be reached.
    pub price: Option<Price>,
    /// Whether the store offers the app in this region.
    #[serde(default)]
    pub availability: Availability,
    pub release: Release,
    pub developers: Vec<String>,
    pub publishers: Vec<String>,
    /// Store genres such as "RPG" (coarse, curated by the publisher).
    pub genres: Vec<String>,
    /// Store features such as "Single-player", "Online Co-op", "Full controller support".
    pub features: Vec<String>,
    /// Community tags, most relevant first (fine-grained, e.g. "Souls-like").
    pub tags: Vec<String>,
    pub platforms: Platforms,
    pub deck: Option<DeckCompat>,
    /// All-time reviews.
    pub reviews: Option<ReviewSummary>,
    /// Reviews from roughly the last 30 days, when known.
    pub recent_reviews: Option<ReviewSummary>,
    pub metacritic: Option<u8>,
    pub header_image: Option<String>,
    /// Base game for DLC.
    pub parent_app: Option<AppId>,
}

impl StoreApp {
    pub fn store_url(&self) -> String {
        format!("https://store.steampowered.com/app/{}", self.app_id)
    }
}

/// A match from a store text search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchHit {
    pub app_id: AppId,
    pub name: String,
    pub price: Option<Price>,
}

/// Which storefront list an app was seen on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StoreList {
    Specials,
    TopSellers,
    NewReleases,
    ComingSoon,
    MostPlayed,
}

/// App ids currently featured on the store front, by list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturedLists {
    pub specials: Vec<AppId>,
    pub top_sellers: Vec<AppId>,
    pub new_releases: Vec<AppId>,
    pub coming_soon: Vec<AppId>,
    pub most_played: Vec<AppId>,
}

impl FeaturedLists {
    /// The lists of games that can be bought or played now, with the list
    /// that says most about a game first: a special is a deal, a top
    /// seller is popular, and so on. `coming_soon` is deliberately absent.
    fn released_lists(&self) -> [(StoreList, &[AppId]); 4] {
        [
            (StoreList::Specials, &self.specials),
            (StoreList::TopSellers, &self.top_sellers),
            (StoreList::NewReleases, &self.new_releases),
            (StoreList::MostPlayed, &self.most_played),
        ]
    }

    /// The list a released app was seen on; the first of specials, top
    /// sellers, new releases and most played that contains it.
    pub fn list_of(&self, app: AppId) -> Option<StoreList> {
        self.released_lists()
            .into_iter()
            .find(|(_, ids)| ids.contains(&app))
            .map(|(list, _)| list)
    }

    /// Ids on the lists of released games, without duplicates, taking one
    /// from each list in turn so that truncating the result keeps a mix
    /// of all lists.
    pub fn released_ids(&self) -> Vec<AppId> {
        let lists = self.released_lists();
        let longest = lists.iter().map(|(_, ids)| ids.len()).max().unwrap_or(0);
        let mut out: Vec<AppId> = Vec::new();
        for index in 0..longest {
            for (_, ids) in &lists {
                if let Some(id) = ids.get(index).filter(|id| !out.contains(id)) {
                    out.push(*id);
                }
            }
        }
        out
    }
}

/// A historic price point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PricePoint {
    pub currency: String,
    pub cents: u64,
    /// Discount in percent at that time.
    pub discount_percent: u8,
    pub at: Option<UnixSeconds>,
    /// Shop name, e.g. "Steam".
    pub shop: String,
}

/// Price history for one app, from an external tracker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PriceHistory {
    /// Lowest price ever recorded on Steam itself.
    pub steam_low: Option<PricePoint>,
    /// Lowest price ever recorded on any tracked authorized shop.
    pub all_time_low: Option<PricePoint>,
    /// Best current price on any tracked authorized shop, when cheaper than Steam.
    pub best_current_elsewhere: Option<PricePoint>,
}

/// A recorded low below this share of the regular price is a giveaway or
/// a pricing error, not a price to wait for: 5%, as discounts beyond 95%
/// are practically never sales.
const PLAUSIBLE_LOW_SHARE: u64 = 20;

impl PriceHistory {
    /// Recorded lows in the currency of `price`: Steam's own first, then
    /// the lowest on any tracked shop.
    pub fn comparable_lows<'a>(&'a self, price: &'a Price) -> impl Iterator<Item = &'a PricePoint> {
        [self.steam_low.as_ref(), self.all_time_low.as_ref()]
            .into_iter()
            .flatten()
            .filter(|low| low.currency.eq_ignore_ascii_case(&price.currency))
    }

    /// The low `price` is judged against, by every tool: the first of
    /// [`PriceHistory::comparable_lows`] that is a real price. A low of
    /// zero, or of a few percent of the regular price, is a giveaway or a
    /// pricing error; nobody should wait for it.
    pub fn reference_low<'a>(&'a self, price: &'a Price) -> Option<&'a PricePoint> {
        self.comparable_lows(price).find(|low| {
            low.cents > 0 && low.cents.saturating_mul(PLAUSIBLE_LOW_SHARE) >= price.initial_cents
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(raw: &[u32]) -> Vec<AppId> {
        raw.iter().copied().map(AppId).collect()
    }

    #[test]
    fn featured_ids_interleave_lists_without_duplicates() {
        let featured = FeaturedLists {
            specials: ids(&[1, 2, 3]),
            top_sellers: ids(&[2, 4]),
            new_releases: ids(&[5]),
            coming_soon: ids(&[9]),
            most_played: ids(&[1, 6]),
        };
        assert_eq!(featured.released_ids(), ids(&[1, 2, 5, 4, 6, 3]));
        assert_eq!(featured.list_of(AppId(2)), Some(StoreList::Specials));
        assert_eq!(featured.list_of(AppId(4)), Some(StoreList::TopSellers));
        assert_eq!(featured.list_of(AppId(6)), Some(StoreList::MostPlayed));
        assert_eq!(
            featured.list_of(AppId(9)),
            None,
            "coming soon is not released"
        );
        assert!(FeaturedLists::default().released_ids().is_empty());
    }
}
