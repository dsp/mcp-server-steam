//! Test support: a scriptable [`Advisor`] and realistic hand-built outputs.
//!
//! The protocol layer is tested against [`StubAdvisor`] rather than the real
//! advisor, so its tests say something about adapters, schemas, rendering
//! and error mapping, and nothing about Steam. Compiled for this crate's own
//! tests and, behind the `testing` feature, for dependents that want to
//! drive the server without a backend.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, ProgressSink};
use steam_mcp_core::memory::{
    Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory, Rule, SavedMemory,
};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::output::{
    AdviceSet, BuyAdvice, DealRequest, DealSet, GameCard, GameReport, LibraryPage, LibraryQuery,
    ProfileOverview, RecentActivity, RecommendRequest, RecommendationSet, TasteProfile,
    WishlistView,
};
use steam_mcp_core::ports::Clock;
use steam_mcp_core::{AppId, Error, Result, SteamId};

use crate::identity::Identity;
use crate::server::Services;

/// A clock that always says the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedNow(pub UnixSeconds);

impl Clock for FixedNow {
    fn now(&self) -> UnixSeconds {
        self.0
    }
}

/// The user every fixture belongs to.
pub fn user() -> SteamId {
    SteamId::new(76_561_197_960_287_930).expect("fixture steam id is valid")
}

/// A second, unrelated user.
pub fn other_user() -> SteamId {
    SteamId::new(76_561_197_960_287_931).expect("fixture steam id is valid")
}

/// "Now" in the fixtures and in [`services`]: 2026-11-29.
pub fn now() -> UnixSeconds {
    fixtures::day(2026, 11, 29)
}

/// [`Services`] around `advisor`, acting as [`user`] for every request.
pub fn services(advisor: Arc<StubAdvisor>) -> Services {
    Services {
        advisor,
        identity: Identity::single_user(user()),
        clock: Arc::new(FixedNow(now())),
    }
}

/// One call the stub received, with what the adapter passed on.
#[derive(Debug, Clone, PartialEq)]
pub enum StubCall {
    Profile,
    Library(LibraryQuery),
    RecentActivity,
    TasteProfile(AnalysisDepth),
    SearchGames { term: String, limit: usize },
    Game(AppId),
    BuyAdvice(Vec<AppId>),
    Wishlist { limit: usize },
    Deals(DealRequest),
    Recommend(RecommendRequest),
    Remember(NewMemory),
    Memories(MemoryFilter),
    UpdateMemory { id: MemoryId, patch: MemoryPatch },
    Forget(MemoryId),
    ForgetEverything,
}

type Failure = Box<dyn Fn() -> Error + Send + Sync>;

#[derive(Default)]
struct Script {
    failure: Option<Failure>,
    analysis_failure: Option<Failure>,
    delay: Option<Duration>,
    full_analysis_delay: Option<Duration>,
    taste_profile: Option<TasteProfile>,
    search_results: Option<Vec<GameCard>>,
    calls: Vec<(SteamId, StubCall)>,
    answered: usize,
}

/// An [`Advisor`] that answers from [`fixtures`], records what it was asked
/// and can be told to fail or to stall.
#[derive(Default)]
pub struct StubAdvisor {
    script: Mutex<Script>,
}

impl StubAdvisor {
    pub fn new() -> Self {
        Self::default()
    }

    fn script(&self) -> MutexGuard<'_, Script> {
        // A panicking test must not hide the calls recorded so far.
        self.script.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes every later call fail with the error `make` builds
    /// ([`Error`] is not `Clone`, hence a factory).
    pub fn fail_with(&self, make: impl Fn() -> Error + Send + Sync + 'static) {
        self.script().failure = Some(Box::new(make));
    }

    /// Makes every later taste analysis fail with the error `make` builds,
    /// while every other call still succeeds: the library can be read, the
    /// analysis of it goes wrong.
    pub fn fail_analysis_with(&self, make: impl Fn() -> Error + Send + Sync + 'static) {
        self.script().analysis_failure = Some(Box::new(make));
    }

    /// Makes later calls succeed again.
    pub fn succeed(&self) {
        let mut script = self.script();
        script.failure = None;
        script.analysis_failure = None;
    }

    /// Makes every later call wait this long before answering, to exercise
    /// timeouts and cancellation.
    pub fn stall_for(&self, delay: Duration) {
        self.script().delay = Some(delay);
    }

    /// Makes a full taste analysis take this long after its first progress
    /// report, while quick ones stay instant: a large, uncached library.
    pub fn stall_full_analysis(&self, delay: Duration) {
        self.script().full_analysis_delay = Some(delay);
    }

    /// Replaces the taste profile returned at every depth. By default it is
    /// [`fixtures::taste_profile`], a quick profile of a large library.
    pub fn set_taste_profile(&self, profile: TasteProfile) {
        self.script().taste_profile = Some(profile);
    }

    /// Replaces what store search returns, whatever the term. By default it
    /// returns Hades and Hades II.
    pub fn set_search_results(&self, results: Vec<GameCard>) {
        self.script().search_results = Some(results);
    }

    /// Every call received so far, oldest first, with the acting user.
    pub fn calls(&self) -> Vec<(SteamId, StubCall)> {
        self.script().calls.clone()
    }

    /// The most recent call, if any.
    pub fn last_call(&self) -> Option<StubCall> {
        self.script().calls.last().map(|(_, call)| call.clone())
    }

    /// How many calls ran to their answer. Fewer than [`Self::calls`] when
    /// a caller gave up (timeout, cancellation) while the stub was stalling.
    pub fn answered(&self) -> usize {
        self.script().answered
    }

    /// Records a call, waits as scripted and returns the scripted failure,
    /// without counting the call as answered yet.
    async fn arrive(&self, user: SteamId, call: StubCall) -> Option<Error> {
        let (delay, failure) = {
            let mut script = self.script();
            script.calls.push((user, call));
            (script.delay, script.failure.as_ref().map(|make| make()))
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        failure
    }

    fn leave(&self, failure: Option<Error>) -> Result<()> {
        self.script().answered += 1;
        failure.map_or(Ok(()), Err)
    }

    async fn enter(&self, user: SteamId, call: StubCall) -> Result<()> {
        let failure = self.arrive(user, call).await;
        self.leave(failure)
    }
}

/// The cards the stub's store knows.
fn known_card(app: AppId) -> Option<GameCard> {
    [
        fixtures::hades_card(),
        fixtures::hades2_card(),
        fixtures::silksong_card(),
    ]
    .into_iter()
    .find(|card| card.app_id == app)
}

fn unknown_app(app: AppId) -> Error {
    Error::NotFound(format!("no Steam app with id {app}"))
}

#[async_trait]
impl Advisor for StubAdvisor {
    async fn profile(&self, user: SteamId) -> Result<ProfileOverview> {
        self.enter(user, StubCall::Profile).await?;
        Ok(fixtures::profile())
    }

    async fn library(&self, user: SteamId, query: &LibraryQuery) -> Result<LibraryPage> {
        self.enter(user, StubCall::Library(query.clone())).await?;
        Ok(fixtures::library_page())
    }

    async fn recent_activity(&self, user: SteamId) -> Result<RecentActivity> {
        self.enter(user, StubCall::RecentActivity).await?;
        Ok(fixtures::recent_activity())
    }

    async fn taste_profile(
        &self,
        user: SteamId,
        depth: AnalysisDepth,
        progress: &dyn ProgressSink,
    ) -> Result<TasteProfile> {
        let failure = self.arrive(user, StubCall::TasteProfile(depth)).await;
        let failure = failure.or_else(|| {
            let script = self.script();
            script.analysis_failure.as_ref().map(|make| make())
        });
        if failure.is_some() {
            return self.leave(failure).map(|()| fixtures::taste_profile());
        }
        progress.report(1, 3, "Loading library");
        let stall = match depth {
            AnalysisDepth::Full => self.script().full_analysis_delay,
            AnalysisDepth::Quick => None,
        };
        if let Some(delay) = stall {
            tokio::time::sleep(delay).await;
        }
        self.leave(None)?;
        progress.report(2, 3, "Fetching store data");
        progress.report(3, 3, "Scoring traits");
        let scripted = self.script().taste_profile.clone();
        Ok(scripted.unwrap_or_else(fixtures::taste_profile))
    }

    async fn search_games(&self, user: SteamId, term: &str, limit: usize) -> Result<Vec<GameCard>> {
        let call = StubCall::SearchGames {
            term: term.to_owned(),
            limit,
        };
        self.enter(user, call).await?;
        let mut results = self
            .script()
            .search_results
            .clone()
            .unwrap_or_else(|| vec![fixtures::hades_card(), fixtures::hades2_card()]);
        results.truncate(limit);
        Ok(results)
    }

    async fn game(&self, user: SteamId, app: AppId) -> Result<GameReport> {
        self.enter(user, StubCall::Game(app)).await?;
        let report = fixtures::game_report();
        if report.game.app_id == app {
            Ok(report)
        } else {
            Err(unknown_app(app))
        }
    }

    async fn buy_advice(&self, user: SteamId, apps: &[AppId]) -> Result<AdviceSet> {
        self.enter(user, StubCall::BuyAdvice(apps.to_vec())).await?;
        let advice = apps
            .iter()
            .map(|app| {
                let game = known_card(*app).ok_or_else(|| unknown_app(*app))?;
                Ok(BuyAdvice {
                    game,
                    ..fixtures::buy_advice()
                })
            })
            .collect::<Result<Vec<BuyAdvice>>>()?;
        Ok(fixtures::advice_set(advice))
    }

    async fn wishlist(&self, user: SteamId, limit: usize) -> Result<WishlistView> {
        self.enter(user, StubCall::Wishlist { limit }).await?;
        Ok(fixtures::wishlist())
    }

    async fn deals(&self, user: SteamId, request: &DealRequest) -> Result<DealSet> {
        self.enter(user, StubCall::Deals(request.clone())).await?;
        Ok(fixtures::deals())
    }

    async fn recommend(
        &self,
        user: SteamId,
        request: &RecommendRequest,
        progress: &dyn ProgressSink,
    ) -> Result<RecommendationSet> {
        self.enter(user, StubCall::Recommend(request.clone()))
            .await?;
        progress.report(1, 2, "Collecting candidates");
        progress.report(2, 2, "Ranking");
        Ok(fixtures::recommendations())
    }

    async fn remember(&self, user: SteamId, memory: NewMemory) -> Result<SavedMemory> {
        self.enter(user, StubCall::Remember(memory.clone())).await?;
        // Like the real advisor: game feedback gets the store's name.
        let rule = match memory.rule {
            Some(Rule::GameFeedback {
                app_id, verdict, ..
            }) => {
                let card = known_card(app_id).ok_or_else(|| unknown_app(app_id))?;
                Some(Rule::GameFeedback {
                    app_id,
                    name: card.name,
                    verdict,
                })
            }
            other => other,
        };
        Ok(SavedMemory {
            memory: Memory {
                id: MemoryId("m_6".to_owned()),
                text: memory.text,
                rule,
                source: memory.source,
                created_at: now(),
                updated_at: now(),
                expires_at: memory.expires_at,
            },
            replaced: None,
        })
    }

    async fn memories(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        self.enter(user, StubCall::Memories(filter.clone())).await?;
        let query = filter.query.as_ref().map(|query| query.to_lowercase());
        Ok(fixtures::memories()
            .into_iter()
            .filter(|memory| filter.kind.is_none_or(|kind| memory.kind() == kind))
            .filter(|memory| {
                query
                    .as_ref()
                    .is_none_or(|query| memory.text.to_lowercase().contains(query))
            })
            .collect())
    }

    async fn update_memory(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>> {
        let call = StubCall::UpdateMemory {
            id: id.clone(),
            patch: patch.clone(),
        };
        self.enter(user, call).await?;
        let Some(mut memory) = fixtures::memories().into_iter().find(|m| &m.id == id) else {
            return Ok(None);
        };
        if let Some(text) = patch.text {
            memory.text = text;
        }
        if let Some(rule) = patch.rule {
            memory.rule = rule;
        }
        if let Some(expires_at) = patch.expires_at {
            memory.expires_at = expires_at;
        }
        memory.updated_at = now();
        Ok(Some(memory))
    }

    async fn forget(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        self.enter(user, StubCall::Forget(id.clone())).await?;
        Ok(fixtures::memories().into_iter().find(|m| &m.id == id))
    }

    async fn forget_everything(&self, user: SteamId) -> Result<u64> {
        self.enter(user, StubCall::ForgetEverything).await?;
        Ok(fixtures::memories().len() as u64)
    }
}

/// Hand-built outputs for one plausible user: a Dota veteran who likes
/// action roguelikes, avoids horror and keeps a 20 EUR budget.
pub mod fixtures {
    use steam_mcp_core::AppId;
    use steam_mcp_core::memory::{GameVerdict, Memory, MemoryId, MemorySource, Rule, Sentiment};
    use steam_mcp_core::model::{
        AchievementProgress, AppKind, Availability, DeckCompat, Platforms, PlayerSummary, Price,
        PriceHistory, PricePoint, ProfileVisibility, StoreList, UnixSeconds,
    };
    use steam_mcp_core::output::{
        AdviceSet, BuyAdvice, Confidence, Coverage, Deal, DealSet, Direction, Exclusion, Factor,
        GameCard, GameReport, LibraryEntry, LibraryPage, LibraryStats, Ownership, ProfileOverview,
        RecentActivity, Recommendation, RecommendationSet, RecommendationSource, Sampled, Signal,
        SimilarPlayed, TasteMatch, TasteProfile, TraitAffinity, TraitKind, UpcomingSale, Verdict,
        WishlistEntry, WishlistView,
    };

    /// Midnight UTC of a calendar day, as unix seconds.
    pub fn day(year: i16, month: i8, day: i8) -> UnixSeconds {
        jiff::civil::date(year, month, day)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .expect("fixture date is valid")
            .timestamp()
            .as_second()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn memory_id(id: &str) -> MemoryId {
        MemoryId(id.to_owned())
    }

    pub fn hades_card() -> GameCard {
        GameCard {
            app_id: AppId(1_145_360),
            name: "Hades".to_owned(),
            kind: AppKind::Game,
            store_url: "https://store.steampowered.com/app/1145360".to_owned(),
            header_image: None,
            short_description: Some(
                "Defy the god of the dead as you hack and slash out of the Underworld.".to_owned(),
            ),
            is_free: false,
            availability: Availability::Available,
            stale_as_of: None,
            price: Some(Price {
                currency: "EUR".to_owned(),
                initial_cents: 2499,
                final_cents: 1249,
                discount_percent: 50,
                discount_ends_at: Some(day(2026, 12, 3)),
            }),
            review_percent: Some(98),
            review_count: Some(251_000),
            review_label: Some("Overwhelmingly Positive".to_owned()),
            tags: strings(&["Action Roguelike", "Hack and Slash", "Mythology"]),
            release_date: Some("2020-09-17".to_owned()),
            coming_soon: false,
            early_access: false,
            platforms: Platforms {
                windows: true,
                mac: true,
                linux: false,
            },
            deck: Some(DeckCompat::Verified),
            owned: Some(Ownership {
                playtime_hours: 45.2,
                playtime_2weeks_hours: 3.1,
                last_played: Some(day(2026, 11, 28)),
            }),
            on_wishlist: false,
        }
    }

    pub fn silksong_card() -> GameCard {
        GameCard {
            app_id: AppId(1_030_300),
            name: "Hollow Knight: Silksong".to_owned(),
            kind: AppKind::Game,
            store_url: "https://store.steampowered.com/app/1030300".to_owned(),
            header_image: None,
            short_description: None,
            is_free: false,
            availability: Availability::Available,
            stale_as_of: None,
            price: Some(Price {
                currency: "EUR".to_owned(),
                initial_cents: 1999,
                final_cents: 1999,
                discount_percent: 0,
                discount_ends_at: None,
            }),
            review_percent: Some(91),
            review_count: Some(80_000),
            review_label: Some("Very Positive".to_owned()),
            tags: strings(&["Metroidvania", "Souls-like"]),
            release_date: Some("2025-09-04".to_owned()),
            coming_soon: false,
            early_access: false,
            platforms: Platforms {
                windows: true,
                mac: true,
                linux: true,
            },
            deck: Some(DeckCompat::Verified),
            owned: None,
            on_wishlist: true,
        }
    }

    pub fn hades2_card() -> GameCard {
        GameCard {
            app_id: AppId(1_145_350),
            name: "Hades II".to_owned(),
            kind: AppKind::Game,
            store_url: "https://store.steampowered.com/app/1145350".to_owned(),
            header_image: None,
            short_description: None,
            is_free: false,
            availability: Availability::Available,
            stale_as_of: None,
            price: Some(Price {
                currency: "EUR".to_owned(),
                initial_cents: 2899,
                final_cents: 2899,
                discount_percent: 0,
                discount_ends_at: None,
            }),
            review_percent: Some(94),
            review_count: Some(60_000),
            review_label: Some("Very Positive".to_owned()),
            tags: strings(&["Action Roguelike", "Early Access"]),
            release_date: Some("2024-05-06".to_owned()),
            coming_soon: false,
            early_access: true,
            platforms: Platforms {
                windows: true,
                mac: false,
                linux: false,
            },
            deck: None,
            owned: None,
            on_wishlist: false,
        }
    }

    fn dota_entry() -> LibraryEntry {
        LibraryEntry {
            app_id: AppId(570),
            name: "Dota 2".to_owned(),
            playtime_hours: 1200.0,
            playtime_2weeks_hours: 0.0,
            last_played: Some(day(2026, 11, 20)),
        }
    }

    fn hades_entry() -> LibraryEntry {
        LibraryEntry {
            app_id: AppId(1_145_360),
            name: "Hades".to_owned(),
            playtime_hours: 45.2,
            playtime_2weeks_hours: 3.1,
            last_played: Some(day(2026, 11, 28)),
        }
    }

    fn stats() -> LibraryStats {
        LibraryStats {
            total_games: 312,
            played_games: 198,
            unplayed_games: 114,
            barely_played_games: 40,
            total_hours: 4210.5,
            hours_last_2_weeks: 23.4,
            games_played_last_2_weeks: 3,
            median_played_hours: 6.2,
            top10_hours_share: 0.48,
            deck_hours: 120.0,
        }
    }

    fn coverage() -> Coverage {
        Coverage {
            played_games: 198,
            games_with_metadata: 150,
            hours_covered: 0.92,
            // A quick analysis: the 150 most played games, by design.
            complete: true,
            sampled: Some(Sampled {
                analysed: 150,
                total: 198,
                playtime_share: 0.92,
            }),
        }
    }

    fn hades_as_similar() -> SimilarPlayed {
        SimilarPlayed {
            app_id: AppId(1_145_360),
            name: "Hades".to_owned(),
            playtime_hours: 45.2,
            shared_traits: strings(&["Action Roguelike", "Hack and Slash"]),
        }
    }

    pub fn profile() -> ProfileOverview {
        ProfileOverview {
            player: PlayerSummary {
                steam_id: super::user(),
                persona_name: "gabe".to_owned(),
                profile_url: "https://steamcommunity.com/id/gabe".to_owned(),
                avatar_url: None,
                visibility: ProfileVisibility::Public,
                created_at: Some(day(2003, 9, 12)),
                country: Some("DE".to_owned()),
            },
            library: Some(stats()),
            library_private: false,
            top_games: vec![dota_entry(), hades_entry()],
            memory_count: 3,
        }
    }

    pub fn library_page() -> LibraryPage {
        LibraryPage {
            items: vec![dota_entry(), hades_entry()],
            total_matching: 198,
            next_offset: Some(2),
        }
    }

    pub fn recent_activity() -> RecentActivity {
        RecentActivity {
            games: vec![hades_entry()],
            hours_last_2_weeks: 3.1,
            previously_active: vec![dota_entry()],
        }
    }

    pub fn taste_profile() -> TasteProfile {
        TasteProfile {
            generated_at: day(2026, 11, 29),
            coverage: coverage(),
            likes: vec![
                TraitAffinity {
                    name: "Action Roguelike".to_owned(),
                    kind: TraitKind::Tag,
                    score: 0.82,
                    hours: 420.0,
                    games: 12,
                    examples: strings(&["Hades", "Dead Cells"]),
                    memory_id: None,
                },
                TraitAffinity {
                    name: "Co-op".to_owned(),
                    kind: TraitKind::Feature,
                    score: 0.6,
                    hours: 0.0,
                    games: 0,
                    examples: Vec::new(),
                    memory_id: Some(memory_id("m_1")),
                },
            ],
            dislikes: vec![TraitAffinity {
                name: "Horror".to_owned(),
                kind: TraitKind::Tag,
                score: -1.0,
                hours: 0.5,
                games: 1,
                examples: Vec::new(),
                memory_id: Some(memory_id("m_2")),
            }],
            defining_games: vec![dota_entry()],
            stats: stats(),
            memories_applied: vec![memory_id("m_1"), memory_id("m_2")],
            degraded: false,
            store_gaps: None,
            caveats: Vec::new(),
        }
    }

    pub fn game_report() -> GameReport {
        GameReport {
            library_unknown: false,
            game: hades_card(),
            genres: strings(&["Action", "Indie", "RPG"]),
            features: strings(&["Single-player", "Full controller support"]),
            developers: strings(&["Supergiant Games"]),
            publishers: strings(&["Supergiant Games"]),
            metacritic: Some(93),
            recent_review_percent: Some(97),
            achievements: Some(AchievementProgress {
                app_id: AppId(1_145_360),
                unlocked: 30,
                total: 49,
                last_unlocked_at: Some(day(2026, 11, 28)),
            }),
            feedback: memories().into_iter().find(|m| m.id.0 == "m_3"),
            price_history: Some(PriceHistory {
                steam_low: Some(PricePoint {
                    currency: "EUR".to_owned(),
                    cents: 999,
                    discount_percent: 60,
                    at: Some(day(2025, 12, 22)),
                    shop: "Steam".to_owned(),
                }),
                all_time_low: Some(PricePoint {
                    currency: "EUR".to_owned(),
                    cents: 849,
                    discount_percent: 66,
                    at: Some(day(2025, 6, 26)),
                    shop: "Humble Store".to_owned(),
                }),
                best_current_elsewhere: None,
            }),
            store_gaps: None,
            taste: Some(TasteMatch {
                score: 93,
                liked_traits: strings(&["Action Roguelike", "Hack and Slash"]),
                disliked_traits: strings(&["Permadeath"]),
                similar_played: vec![SimilarPlayed {
                    app_id: AppId(588_650),
                    name: "Dead Cells".to_owned(),
                    playtime_hours: 80.0,
                    shared_traits: strings(&["Action Roguelike"]),
                }],
                similar_in_backlog: vec![LibraryEntry {
                    app_id: AppId(1_123_770),
                    name: "Curse of the Dead Gods".to_owned(),
                    playtime_hours: 0.0,
                    playtime_2weeks_hours: 0.0,
                    last_played: None,
                }],
            }),
            caveats: strings(&["Price history covers authorized shops only."]),
        }
    }

    /// Advice for every requested game, with nothing missing.
    pub fn advice_set(advice: Vec<BuyAdvice>) -> AdviceSet {
        AdviceSet {
            advice,
            unanswered: Vec::new(),
            degraded: false,
            store_gaps: None,
            caveats: Vec::new(),
        }
    }

    pub fn buy_advice() -> BuyAdvice {
        BuyAdvice {
            game: hades2_card(),
            verdict: Verdict::WaitForSale,
            confidence: Confidence::Medium,
            factors: vec![
                Factor {
                    signal: Signal::TasteMatch,
                    direction: Direction::For,
                    weight: 3,
                    detail: "Shares Action Roguelike and Hack and Slash with Hades (45.2 h)."
                        .to_owned(),
                    memory_id: None,
                },
                Factor {
                    signal: Signal::Price,
                    direction: Direction::Against,
                    weight: 2,
                    detail: "28.99 EUR is above the user's budget of 20.00 EUR.".to_owned(),
                    memory_id: Some(memory_id("m_4")),
                },
                Factor {
                    signal: Signal::SaleTiming,
                    direction: Direction::Against,
                    weight: 1,
                    detail: "A major sale is expected within three weeks.".to_owned(),
                    memory_id: None,
                },
            ],
            price_history: Some(PriceHistory {
                steam_low: Some(PricePoint {
                    currency: "EUR".to_owned(),
                    cents: 2319,
                    discount_percent: 20,
                    at: Some(day(2026, 6, 26)),
                    shop: "Steam".to_owned(),
                }),
                all_time_low: None,
                best_current_elsewhere: None,
            }),
            next_major_sale: Some(UpcomingSale {
                name: "Steam Winter Sale".to_owned(),
                estimated_start: "2026-12-17".to_owned(),
                days_until: 18,
                is_estimate: true,
            }),
            taste: Some(TasteMatch {
                score: 88,
                liked_traits: strings(&["Action Roguelike"]),
                disliked_traits: Vec::new(),
                similar_played: vec![hades_as_similar()],
                similar_in_backlog: Vec::new(),
            }),
            notes: memories().into_iter().filter(|m| m.id.0 == "m_5").collect(),
            missing: strings(&["recent review trend"]),
        }
    }

    pub fn wishlist() -> WishlistView {
        WishlistView {
            items: vec![WishlistEntry {
                game: silksong_card(),
                priority: 1,
                added_at: Some(day(2024, 6, 1)),
                taste_score: Some(77),
                blocked_reason: None,
                cautions: Vec::new(),
                memory_ids: Vec::new(),
            }],
            total: 42,
            on_sale: 5,
            not_on_store: Vec::new(),
            not_loaded: Vec::new(),
            degraded: false,
            store_gaps: None,
            caveats: strings(&["Prices are for region DE."]),
        }
    }

    pub fn deals() -> DealSet {
        DealSet {
            items: vec![Deal {
                game: hades_card(),
                deal_score: 84,
                taste_score: Some(93),
                at_historic_low: true,
                seen_on: Some(StoreList::Specials),
                reasons: strings(&["Half price", "Matches Action Roguelike"]),
                cautions: Vec::new(),
                memory_ids: Vec::new(),
            }],
            excluded: Vec::new(),
            notes: memories().into_iter().filter(|m| m.id.0 == "m_5").collect(),
            degraded: false,
            store_gaps: None,
            caveats: Vec::new(),
        }
    }

    pub fn recommendations() -> RecommendationSet {
        RecommendationSet {
            items: vec![Recommendation {
                game: hades2_card(),
                score: 91,
                source: RecommendationSource::Store,
                reasons: strings(&[
                    "Sequel to a game you played for 45.2 h",
                    "Matches Action Roguelike",
                ]),
                cautions: strings(&["Still in Early Access"]),
                similar_played: vec![hades_as_similar()],
                memory_ids: vec![memory_id("m_1")],
            }],
            excluded: vec![Exclusion {
                app_id: AppId(238_320),
                name: "Outlast".to_owned(),
                reason: "matches Horror, which the user avoids".to_owned(),
                memory_id: Some(memory_id("m_2")),
            }],
            notes: memories().into_iter().filter(|m| m.id.0 == "m_5").collect(),
            coverage: coverage(),
            backlog: None,
            degraded: false,
            store_gaps: None,
            caveats: strings(&["Wishlist is private, so it was not searched."]),
        }
    }

    /// Five memories, newest first: a note, a budget, game feedback and two
    /// taste rules.
    pub fn memories() -> Vec<Memory> {
        let memory = |id: &str, text: &str, rule: Option<Rule>, created: UnixSeconds| Memory {
            id: memory_id(id),
            text: text.to_owned(),
            rule,
            source: MemorySource::Conversation,
            created_at: created,
            updated_at: created,
            expires_at: None,
        };
        vec![
            memory(
                "m_5",
                "I mostly play on the couch with a controller",
                None,
                day(2026, 11, 5),
            ),
            Memory {
                updated_at: day(2026, 11, 10),
                expires_at: Some(day(2027, 1, 1)),
                ..memory(
                    "m_4",
                    "Never more than 20 euros for a game",
                    Some(Rule::Budget {
                        max_price_cents: 2000,
                        currency: "EUR".to_owned(),
                    }),
                    day(2026, 11, 4),
                )
            },
            memory(
                "m_3",
                "Hades is one of my favourites",
                Some(Rule::GameFeedback {
                    app_id: AppId(1_145_360),
                    name: "Hades".to_owned(),
                    verdict: GameVerdict::Loved,
                }),
                day(2026, 11, 1),
            ),
            memory(
                "m_2",
                "No horror games, ever",
                Some(Rule::Taste {
                    subject: "Horror".to_owned(),
                    sentiment: Sentiment::Avoid,
                }),
                day(2026, 11, 1),
            ),
            memory(
                "m_1",
                "I like co-op games",
                Some(Rule::Taste {
                    subject: "Co-op".to_owned(),
                    sentiment: Sentiment::Like,
                }),
                day(2026, 11, 1),
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steam_mcp_core::advisor::NoProgress;
    use steam_mcp_core::memory::MemoryKind;

    #[tokio::test]
    async fn records_calls_and_fails_on_request() {
        let stub = StubAdvisor::new();
        assert!(stub.profile(user()).await.is_ok());
        stub.fail_with(|| Error::PrivateProfile);
        assert!(matches!(
            stub.wishlist(other_user(), 3).await,
            Err(Error::PrivateProfile)
        ));
        stub.succeed();
        assert!(
            stub.taste_profile(user(), AnalysisDepth::Full, &NoProgress)
                .await
                .is_ok()
        );
        assert_eq!(
            stub.calls(),
            [
                (user(), StubCall::Profile),
                (other_user(), StubCall::Wishlist { limit: 3 }),
                (user(), StubCall::TasteProfile(AnalysisDepth::Full)),
            ]
        );
    }

    #[tokio::test]
    async fn memories_filter_like_the_real_thing() {
        let stub = StubAdvisor::new();
        let taste = MemoryFilter {
            kind: Some(MemoryKind::Taste),
            ..MemoryFilter::default()
        };
        let found = stub.memories(user(), &taste).await.expect("memories");
        assert_eq!(found.len(), 2);
        let couch = MemoryFilter {
            query: Some("COUCH".to_owned()),
            ..MemoryFilter::default()
        };
        let found = stub.memories(user(), &couch).await.expect("memories");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id.0, "m_5");
    }

    #[test]
    fn fixture_days_are_utc_midnights() {
        assert_eq!(fixtures::day(1970, 1, 1), 0);
        assert_eq!(fixtures::day(2026, 11, 30), 1_795_996_800);
    }
}
