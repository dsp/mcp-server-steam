//! Shapes returned to MCP clients as structured tool output.
//!
//! These are the contract between the advisor logic, the MCP tool layer,
//! and the UI views. They are deliberately compact: a model reads them on
//! every call, so each field must earn its tokens.
//!
//! Hours are fractional hours rounded to one decimal by [`hours`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ids::AppId;
use crate::memory::{Memory, MemoryId};
use crate::model::{
    AppKind, Availability, DeckCompat, OwnedGame, Platforms, PlayerSummary, Price, PriceHistory,
    StoreApp, StoreList, UnixSeconds,
};

/// Converts minutes to hours rounded to one decimal place.
pub fn hours(minutes: u32) -> f64 {
    (f64::from(minutes) / 6.0).round() / 10.0
}

/// How the user relates to a game they own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Ownership {
    pub playtime_hours: f64,
    pub playtime_2weeks_hours: f64,
    pub last_played: Option<UnixSeconds>,
}

impl From<&OwnedGame> for Ownership {
    fn from(game: &OwnedGame) -> Self {
        Ownership {
            playtime_hours: hours(game.playtime_minutes),
            playtime_2weeks_hours: hours(game.playtime_2weeks_minutes),
            last_played: game.last_played,
        }
    }
}

/// Compact description of a store app, used wherever a game is shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GameCard {
    pub app_id: AppId,
    pub name: String,
    pub kind: AppKind,
    pub store_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_description: Option<String>,
    pub is_free: bool,
    /// Absent for free and unreleased games, for games that are not sold
    /// in the user's country (see `availability`), and when the price is
    /// not known because the store could not be reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<Price>,
    /// Whether the store sells the game in the user's country. Omitted
    /// when it does.
    #[serde(default, skip_serializing_if = "Availability::is_available")]
    pub availability: Availability,
    /// Present only when the store could not be reached and this card is
    /// built from an older copy of the page: when that copy was fetched.
    /// A price on such a card is the price at that time, not now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_as_of: Option<UnixSeconds>,
    /// Share of positive reviews, 0..=100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_label: Option<String>,
    /// Up to six most relevant community tags.
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    pub coming_soon: bool,
    pub early_access: bool,
    pub platforms: Platforms,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deck: Option<DeckCompat>,
    /// Present when the user owns the game.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned: Option<Ownership>,
    pub on_wishlist: bool,
}

/// How many tags a [`GameCard`] carries.
pub const CARD_TAGS: usize = 6;

impl GameCard {
    /// Builds a card from store data. Ownership and wishlist state are
    /// filled in by the caller, which knows the user.
    pub fn from_store(app: &StoreApp) -> Self {
        let reviews = app.reviews.as_ref();
        GameCard {
            app_id: app.app_id,
            name: app.name.clone(),
            kind: app.kind,
            store_url: app.store_url(),
            header_image: app.header_image.clone(),
            short_description: app.short_description.clone(),
            is_free: app.is_free,
            price: app.price.clone(),
            availability: app.availability,
            stale_as_of: None,
            review_percent: reviews
                .and_then(|r| r.positive_ratio())
                .map(|ratio| (ratio * 100.0).round() as u8),
            review_count: reviews.map(|r| r.total()),
            review_label: reviews.and_then(|r| r.label.clone()),
            tags: app.tags.iter().take(CARD_TAGS).cloned().collect(),
            release_date: app.release.date.clone(),
            coming_soon: app.release.coming_soon,
            early_access: app.release.early_access,
            platforms: app.platforms,
            deck: app.deck,
            owned: None,
            on_wishlist: false,
        }
    }
}

/// Serde helper: a flag that is only written when it is set, so that an
/// answer without a problem looks the way it always did.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// What went less than well with the store pages behind an answer.
/// Attached only when something did; the caveats say the same in words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoreGaps {
    /// Store pages the answer needed.
    pub looked_up: u32,
    /// Pages that could not be loaded right now. These games may well
    /// exist; they are unknown for this answer, and asking again later
    /// may fill them in.
    pub not_loaded: u32,
    /// Pages that are older copies, used because the store could not be
    /// reached. Their prices may have changed.
    pub stale: u32,
    /// When the oldest of those copies was fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_stale_as_of: Option<UnixSeconds>,
}

impl StoreGaps {
    /// True when every page was loaded and none is an older copy.
    pub fn is_empty(&self) -> bool {
        self.not_loaded == 0 && self.stale == 0
    }

    /// Counts one more page that is an older copy fetched at `as_of`.
    pub fn add_stale(&mut self, as_of: UnixSeconds) {
        self.stale += 1;
        self.oldest_stale_as_of = Some(self.oldest_stale_as_of.map_or(as_of, |at| at.min(as_of)));
    }

    /// The counts, when there is a gap to report.
    pub fn reportable(self) -> Option<StoreGaps> {
        (!self.is_empty()).then_some(self)
    }
}

// ---------------------------------------------------------------------------
// Play history
// ---------------------------------------------------------------------------

/// Headline numbers about a library.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LibraryStats {
    pub total_games: u32,
    pub played_games: u32,
    /// Owned but never launched.
    pub unplayed_games: u32,
    /// Launched but played for less than two hours.
    pub barely_played_games: u32,
    pub total_hours: f64,
    pub hours_last_2_weeks: f64,
    pub games_played_last_2_weeks: u32,
    /// Median playtime among played games.
    pub median_played_hours: f64,
    /// Share of all hours spent in the ten most played games, 0.0..=1.0.
    pub top10_hours_share: f64,
    pub deck_hours: f64,
}

/// One library row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LibraryEntry {
    pub app_id: AppId,
    pub name: String,
    pub playtime_hours: f64,
    pub playtime_2weeks_hours: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_played: Option<UnixSeconds>,
}

impl From<&OwnedGame> for LibraryEntry {
    fn from(game: &OwnedGame) -> Self {
        LibraryEntry {
            app_id: game.app_id,
            name: game.name.clone(),
            playtime_hours: hours(game.playtime_minutes),
            playtime_2weeks_hours: hours(game.playtime_2weeks_minutes),
            last_played: game.last_played,
        }
    }
}

/// Which part of the library to list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LibraryStatus {
    #[default]
    All,
    Played,
    /// Never launched.
    Unplayed,
    /// Played in the trailing two weeks.
    Recent,
    /// Never launched, or played under two hours: the backlog.
    Backlog,
}

/// How to order library rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LibrarySort {
    #[default]
    Playtime,
    RecentPlaytime,
    LastPlayed,
    Name,
}

/// A library listing request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LibraryQuery {
    pub status: LibraryStatus,
    pub sort: LibrarySort,
    /// Case-insensitive substring of the game name.
    pub name_contains: Option<String>,
    pub min_hours: Option<f64>,
    pub max_hours: Option<f64>,
    pub limit: usize,
    pub offset: usize,
}

impl Default for LibraryQuery {
    fn default() -> Self {
        LibraryQuery {
            status: LibraryStatus::All,
            sort: LibrarySort::Playtime,
            name_contains: None,
            min_hours: None,
            max_hours: None,
            limit: 50,
            offset: 0,
        }
    }
}

/// One page of a library listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LibraryPage {
    pub items: Vec<LibraryEntry>,
    /// How many games match the query in total.
    pub total_matching: u32,
    /// Offset to pass for the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Who the user is on Steam plus headline library numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProfileOverview {
    pub player: PlayerSummary,
    /// Absent when the library is private.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<LibraryStats>,
    /// True when Steam hides the library from the server's API key.
    pub library_private: bool,
    /// Most played games, for a quick impression.
    pub top_games: Vec<LibraryEntry>,
    /// Number of saved memories.
    pub memory_count: u32,
}

/// What the user played in the trailing two weeks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecentActivity {
    /// Most played first.
    pub games: Vec<LibraryEntry>,
    pub hours_last_2_weeks: f64,
    /// Games last launched longer ago than two weeks but most recently
    /// before that, newest first: what the user drifted away from.
    pub previously_active: Vec<LibraryEntry>,
}

/// Everything known about one game in relation to the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GameReport {
    pub game: GameCard,
    pub genres: Vec<String>,
    /// Store features such as "Online Co-op".
    pub features: Vec<String>,
    pub developers: Vec<String>,
    pub publishers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metacritic: Option<u8>,
    /// Share of positive reviews among recent reviews, 0..=100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_review_percent: Option<u8>,
    /// The user's achievement progress, when they own the game and it has achievements.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub achievements: Option<crate::model::AchievementProgress>,
    /// The user's saved verdict on this game, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<Memory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_history: Option<PriceHistory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taste: Option<TasteMatch>,
    /// True when the user's library could not be read (no API key, a
    /// private profile, an outage). `game.owned` is then absent whether
    /// or not the user owns the game.
    #[serde(default, skip_serializing_if = "is_false")]
    pub library_unknown: bool,
    /// Present when store pages behind this report could not be loaded
    /// or are older copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_gaps: Option<StoreGaps>,
    pub caveats: Vec<String>,
}

// ---------------------------------------------------------------------------
// Taste
// ---------------------------------------------------------------------------

/// Which vocabulary a trait comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TraitKind {
    Tag,
    Genre,
    Feature,
    Developer,
}

/// How much the user is drawn to (or repelled by) one trait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TraitAffinity {
    pub name: String,
    pub kind: TraitKind,
    /// -1.0 (avoids) ..= 1.0 (strongly drawn to).
    pub score: f64,
    /// Hours played in games with this trait.
    pub hours: f64,
    /// Number of played games with this trait.
    pub games: u32,
    /// Up to three most played games with this trait.
    pub examples: Vec<String>,
    /// Set when a memory, not play history, determined the score.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<MemoryId>,
}

/// A deliberate limit of an analysis: it looked at the most played games
/// only. That is a complete answer at that depth, not a failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Sampled {
    /// Played games the analysis looked at: the most played ones.
    pub analysed: u32,
    /// Played games in the library.
    pub total: u32,
    /// Share of total playtime the analysed games account for, 0.0..=1.0.
    pub playtime_share: f64,
}

/// How much of the library the profile is based on.
///
/// Two different things can make that less than everything, and they are
/// kept apart. `sampled` says the analysis was limited on purpose (the
/// quick depth); asking again changes nothing, a full analysis looks at
/// the rest. `complete: false` says something the analysis should have
/// had is missing (store pages that could not be loaded, a time budget
/// that ran out); asking again later may fill it in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Coverage {
    /// Played games in the library.
    pub played_games: u32,
    /// Played games for which store metadata was available.
    pub games_with_metadata: u32,
    /// Share of total playtime those games account for, 0.0..=1.0.
    pub hours_covered: f64,
    /// False only when part of what this analysis set out to look at
    /// could not be loaded or it was cut short; calling again later
    /// yields a more complete profile. An analysis that is `sampled` by
    /// design is still complete.
    pub complete: bool,
    /// Present when the analysis was limited to the most played games on
    /// purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled: Option<Sampled>,
}

/// What the user likes, derived from play history and memories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TasteProfile {
    pub generated_at: UnixSeconds,
    pub coverage: Coverage,
    /// Traits with the highest affinity, strongest first.
    pub likes: Vec<TraitAffinity>,
    /// Traits the user avoids or dislikes, strongest first.
    pub dislikes: Vec<TraitAffinity>,
    /// The games that define the profile most.
    pub defining_games: Vec<LibraryEntry>,
    pub stats: LibraryStats,
    /// Memories that shaped the profile.
    pub memories_applied: Vec<MemoryId>,
    /// True when store pages of played games could not be loaded, so the
    /// profile rests on less than it should: `coverage.complete` is then
    /// false, `store_gaps` has the counts and the caveats say so. A quick
    /// analysis of a large library is not that (`coverage.sampled`). State
    /// it up front.
    #[serde(default, skip_serializing_if = "is_false")]
    pub degraded: bool,
    /// Present when store pages of played games could not be loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_gaps: Option<StoreGaps>,
    /// Limits of this profile, in plain words. Empty when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caveats: Vec<String>,
}

// ---------------------------------------------------------------------------
// Recommendations
// ---------------------------------------------------------------------------

/// Where recommendation candidates come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecommendationSource {
    /// Games the user owns but has not, or barely, played.
    Backlog,
    /// Games on the user's wishlist.
    Wishlist,
    /// Games currently featured on the store that the user does not own.
    Store,
    /// Games similar to ones the caller named.
    Similar,
}

/// A recommendation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecommendRequest {
    /// Where to look. Empty means backlog, wishlist and store.
    pub sources: Vec<RecommendationSource>,
    /// Find games like these (implies the `similar` source).
    pub similar_to: Vec<AppId>,
    /// Traits to favour for this request only, e.g. a current mood.
    pub include_traits: Vec<String>,
    /// Traits to exclude for this request only.
    pub exclude_traits: Vec<String>,
    /// Price ceiling for this request, in minor units of the region's currency.
    pub max_price_cents: Option<u64>,
    /// Only games that are discounted right now (ignored for owned games).
    pub on_sale_only: bool,
    /// Allow games recommended in the last few weeks to appear again.
    pub allow_repeats: bool,
    pub limit: usize,
}

impl Default for RecommendRequest {
    fn default() -> Self {
        RecommendRequest {
            sources: Vec::new(),
            similar_to: Vec::new(),
            include_traits: Vec::new(),
            exclude_traits: Vec::new(),
            max_price_cents: None,
            on_sale_only: false,
            allow_repeats: false,
            limit: 8,
        }
    }
}

/// A played game that makes a recommendation plausible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SimilarPlayed {
    pub app_id: AppId,
    pub name: String,
    pub playtime_hours: f64,
    /// Traits it shares with the recommended game.
    pub shared_traits: Vec<String>,
}

/// One recommended game with the evidence behind it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Recommendation {
    pub game: GameCard,
    /// 0..=100; comparable within one response only.
    pub score: u8,
    pub source: RecommendationSource,
    /// Short, factual reasons, strongest first.
    pub reasons: Vec<String>,
    /// Things that speak against it.
    pub cautions: Vec<String>,
    pub similar_played: Vec<SimilarPlayed>,
    /// Memories that raised or lowered this game's score.
    pub memory_ids: Vec<MemoryId>,
}

/// How much of the backlog has been examined so far. A large backlog is
/// examined over several calls; what was examined is remembered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BacklogCoverage {
    /// Backlog games whose store page has been looked at, in this call
    /// or an earlier one.
    pub examined: u32,
    /// Backlog games that could be recommended.
    pub total: u32,
}

/// A candidate that was removed, and why. Reported for transparency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Exclusion {
    pub app_id: AppId,
    pub name: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<MemoryId>,
}

/// The answer to a recommendation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecommendationSet {
    pub items: Vec<Recommendation>,
    /// Strong candidates that memories or request filters removed (at most five).
    pub excluded: Vec<Exclusion>,
    /// Free-form memories the engine could not apply itself. The model
    /// should weigh them when presenting the results.
    pub notes: Vec<Memory>,
    pub coverage: Coverage,
    /// How much of the backlog the ranking could draw on. Present when
    /// the request includes the backlog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog: Option<BacklogCoverage>,
    /// True when a source this answer should draw on could not be loaded
    /// (the library, the wishlist, the store lists or store pages), so the
    /// answer is partial. The caveats say which. State it up front.
    #[serde(default, skip_serializing_if = "is_false")]
    pub degraded: bool,
    /// Present when store pages could not be loaded or are older copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_gaps: Option<StoreGaps>,
    /// Limits of this answer, e.g. "wishlist is private".
    pub caveats: Vec<String>,
}

// ---------------------------------------------------------------------------
// Buy advice
// ---------------------------------------------------------------------------

/// The engine's bottom line on buying a game now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Good fit at a good price.
    BuyNow,
    /// Good fit, but the price is likely to be better soon.
    WaitForSale,
    /// Could go either way; the evidence is mixed or thin.
    Consider,
    /// Poor fit, poor reception, or blocked by a stated preference.
    Skip,
    /// No purchase verdict is given: the app is not a game (a soundtrack,
    /// a tool, a demo), or it is not sold in the user's region. The
    /// factors say which.
    NoAdvice,
    AlreadyOwned,
    /// Not released yet; wishlist it.
    NotReleased,
    /// Free to play; nothing to buy.
    Free,
}

/// How much evidence backs a verdict.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// Which aspect a factor is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    Ownership,
    Release,
    Price,
    PriceHistory,
    SaleTiming,
    Reviews,
    RecentReviews,
    TasteMatch,
    Memory,
    Backlog,
    Platform,
}

/// Whether a factor speaks for or against buying now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    For,
    Against,
    Neutral,
}

/// One piece of evidence in a buy decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Factor {
    pub signal: Signal,
    pub direction: Direction,
    /// 1 (minor) ..= 3 (decisive).
    pub weight: u8,
    /// One factual sentence.
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<MemoryId>,
}

/// An estimate of when the next major Steam sale begins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpcomingSale {
    /// E.g. "Steam Winter Sale".
    pub name: String,
    /// Estimated start date, `YYYY-MM-DD`.
    pub estimated_start: String,
    pub days_until: u32,
    /// Always true: dates are extrapolated from past years, not announced.
    pub is_estimate: bool,
}

/// How well a game fits the user's taste.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TasteMatch {
    /// 0..=100.
    pub score: u8,
    pub liked_traits: Vec<String>,
    pub disliked_traits: Vec<String>,
    pub similar_played: Vec<SimilarPlayed>,
    /// Similar games the user owns but has not, or barely, played.
    pub similar_in_backlog: Vec<LibraryEntry>,
}

/// Evidence-backed advice on buying one game.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BuyAdvice {
    pub game: GameCard,
    pub verdict: Verdict,
    pub confidence: Confidence,
    /// Evidence, most important first.
    pub factors: Vec<Factor>,
    /// Absent when no price tracker is configured or the game is unknown to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_history: Option<PriceHistory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_major_sale: Option<UpcomingSale>,
    /// Absent when the library is private or too small to judge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taste: Option<TasteMatch>,
    /// Free-form memories the engine could not apply itself.
    pub notes: Vec<Memory>,
    /// Data that was unavailable and would sharpen the advice.
    pub missing: Vec<String>,
}

/// Why a requested game got no advice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnansweredReason {
    /// The store has no page for this id: the game was removed from the
    /// store, or the id is wrong.
    NoStorePage,
    /// The store could not be reached for this game right now. It may
    /// well exist; asking again later is worth it.
    NotLoaded,
}

/// A requested game the advice could not be given for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Unanswered {
    pub app_id: AppId,
    pub reason: UnansweredReason,
    /// One sentence saying what that means and what to do.
    pub detail: String,
}

/// Buy advice for the games of one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AdviceSet {
    /// Advice for every requested game that has a store page, in the
    /// order the games were given.
    pub advice: Vec<BuyAdvice>,
    /// Requested games without advice, and why. Empty when every game
    /// was answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unanswered: Vec<Unanswered>,
    /// True when the store could not be reached for part of what this
    /// answer needed, so it is partial or rests on older data.
    #[serde(default, skip_serializing_if = "is_false")]
    pub degraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_gaps: Option<StoreGaps>,
    /// Limits of this answer as a whole, in plain words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caveats: Vec<String>,
}

// ---------------------------------------------------------------------------
// Deals and wishlist
// ---------------------------------------------------------------------------

/// A request for current deals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DealRequest {
    /// Include discounted wishlist games.
    pub include_wishlist: bool,
    /// Include discounted games featured on the store front.
    pub include_store: bool,
    pub min_discount_percent: Option<u8>,
    /// Price ceiling in minor units of the region's currency.
    pub max_price_cents: Option<u64>,
    pub limit: usize,
}

impl Default for DealRequest {
    fn default() -> Self {
        DealRequest {
            include_wishlist: true,
            include_store: true,
            min_discount_percent: None,
            max_price_cents: None,
            limit: 10,
        }
    }
}

/// A discounted game and how good the deal is for this user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Deal {
    pub game: GameCard,
    /// 0..=100, combining discount depth, price history and taste fit.
    pub deal_score: u8,
    /// Taste fit alone, 0..=100; absent without a usable taste profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taste_score: Option<u8>,
    /// True when the current price matches or beats the lowest recorded price.
    pub at_historic_low: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen_on: Option<StoreList>,
    pub reasons: Vec<String>,
    /// Facts that speak against the deal, including saved rules that
    /// could not be checked for this game.
    #[serde(default)]
    pub cautions: Vec<String>,
    /// Memories that influenced this entry.
    #[serde(default)]
    pub memory_ids: Vec<MemoryId>,
}

/// Current deals relevant to the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DealSet {
    pub items: Vec<Deal>,
    /// Strong deals that memories removed (at most five).
    #[serde(default)]
    pub excluded: Vec<Exclusion>,
    pub notes: Vec<Memory>,
    /// True when a source this answer should draw on could not be loaded,
    /// so the answer is partial. The caveats say which.
    #[serde(default, skip_serializing_if = "is_false")]
    pub degraded: bool,
    /// Present when store pages could not be loaded or are older copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_gaps: Option<StoreGaps>,
    pub caveats: Vec<String>,
}

/// One wishlist entry with its current offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WishlistEntry {
    pub game: GameCard,
    /// User-assigned rank; lower is more wanted, 0 is unranked.
    pub priority: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_at: Option<UnixSeconds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taste_score: Option<u8>,
    /// Set when a saved memory speaks against this entry (an avoided
    /// trait, a broken rule, "not interested"): one factual sentence.
    /// Such entries are listed after all others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Saved rules that could not be checked for this entry.
    #[serde(default)]
    pub cautions: Vec<String>,
    /// Memories that influenced this entry.
    #[serde(default)]
    pub memory_ids: Vec<MemoryId>,
}

/// The user's wishlist with current prices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WishlistView {
    pub items: Vec<WishlistEntry>,
    pub total: u32,
    pub on_sale: u32,
    /// Wishlist entries the store no longer has a page for (removed from
    /// the store). They cannot be shown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_on_store: Vec<AppId>,
    /// Wishlist entries whose store page could not be loaded right now.
    /// They are still on the wishlist; asking again later shows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_loaded: Vec<AppId>,
    /// True when a source this answer should draw on could not be loaded,
    /// so the answer is partial. The caveats say which.
    #[serde(default, skip_serializing_if = "is_false")]
    pub degraded: bool,
    /// Present when store pages could not be loaded or are older copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_gaps: Option<StoreGaps>,
    pub caveats: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_round_to_one_decimal() {
        assert_eq!(hours(0), 0.0);
        assert_eq!(hours(6), 0.1);
        assert_eq!(hours(89), 1.5);
        assert_eq!(hours(60 * 1234), 1234.0);
    }
}
