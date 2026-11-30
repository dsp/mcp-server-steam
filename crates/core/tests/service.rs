//! How the advisor behaves as a service: what it asks of its ports, what
//! it does when one of them fails, and what it accepts as input.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{
    DAY, FARM, QUIET, SOULS, Script, World, again, names, player, priced, store_app_named,
};
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress, ProgressSink};
use steam_mcp_core::memory::{
    GameVerdict, MAX_SUBJECT_CHARS, Memory, MemoryFilter, MemoryId, MemoryKind, MemoryPatch,
    MemorySource, NewMemory, RecommendationLogEntry, RecommendationOutcome, Rule, SavedMemory,
    Sentiment,
};
use steam_mcp_core::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, Region,
    ReviewSummary, SearchHit, UnixSeconds, WishlistItem,
};
use steam_mcp_core::output::{
    Confidence, DealRequest, LibraryQuery, LibraryStatus, RecommendRequest, UnansweredReason,
    Verdict,
};
use steam_mcp_core::ports::{
    Catalog, CatalogAnswer, MemoryStore, PlayerData, PriceHistoryProvider,
};
use steam_mcp_core::service::{MAX_ADVICE_APPS, MAX_SEARCH_RESULTS};
use steam_mcp_core::testing::{FakeSteam, other_user, owned, store_app};
use steam_mcp_core::{AdvisorConfig, AppId, Error, Result, SteamId};

// ---------------------------------------------------------------------------
// Ports that misbehave on request
// ---------------------------------------------------------------------------

fn upstream_down() -> Error {
    Error::Upstream {
        service: "steam store",
        status: Some(503),
        message: "service unavailable".to_owned(),
    }
}

/// A catalog in front of the fake Steam that fails where told to and
/// records the regions it was asked for.
struct ScriptedCatalog {
    inner: Arc<FakeSteam>,
    /// `apps` calls that ask for this app fail.
    poison: Option<AppId>,
    /// Every `apps` call fails.
    down: bool,
    featured_down: bool,
    failure: fn() -> Error,
    regions: Mutex<Vec<Region>>,
}

impl ScriptedCatalog {
    fn healthy(inner: Arc<FakeSteam>) -> ScriptedCatalog {
        ScriptedCatalog {
            inner,
            poison: None,
            down: false,
            featured_down: false,
            failure: upstream_down,
            regions: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Catalog for ScriptedCatalog {
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        self.regions.lock().unwrap().push(region.clone());
        if self.down || self.poison.is_some_and(|id| ids.contains(&id)) {
            return Err((self.failure)());
        }
        self.inner.apps(ids, region).await
    }

    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        self.inner.search(term, region, limit).await
    }

    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        if self.featured_down {
            return Err((self.failure)());
        }
        self.inner.featured(region).await
    }
}

/// A public library behind a wishlist Steam refuses to show.
struct HiddenWishlist(Arc<FakeSteam>);

#[async_trait]
impl PlayerData for HiddenWishlist {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        self.0.player_summary(user).await
    }

    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.0.owned_games(user).await
    }

    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.0.recently_played(user).await
    }

    async fn wishlist(&self, _user: SteamId) -> Result<Vec<WishlistItem>> {
        Err(Error::PrivateProfile)
    }

    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        self.0.achievements(user, app).await
    }

    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
        self.0.resolve_vanity(name).await
    }
}

/// A price tracker that answers every lookup with the same failure.
struct FailingTracker(fn() -> Error);

#[async_trait]
impl PriceHistoryProvider for FailingTracker {
    async fn price_history(&self, _app: AppId, _region: &Region) -> Result<Option<PriceHistory>> {
        Err((self.0)())
    }
}

/// A memory store whose database is gone.
struct BrokenStore;

fn storage_down<T>() -> Result<T> {
    Err(Error::Storage("database is locked".to_owned()))
}

#[async_trait]
impl MemoryStore for BrokenStore {
    async fn list(&self, _: SteamId, _: &MemoryFilter) -> Result<Vec<Memory>> {
        storage_down()
    }

    async fn get(&self, _: SteamId, _: &MemoryId) -> Result<Option<Memory>> {
        storage_down()
    }

    async fn save(&self, _: SteamId, _: NewMemory) -> Result<SavedMemory> {
        storage_down()
    }

    async fn update(&self, _: SteamId, _: &MemoryId, _: MemoryPatch) -> Result<Option<Memory>> {
        storage_down()
    }

    async fn delete(&self, _: SteamId, _: &MemoryId) -> Result<Option<Memory>> {
        storage_down()
    }

    async fn delete_all(&self, _: SteamId) -> Result<u64> {
        storage_down()
    }

    async fn log_recommendations(&self, _: SteamId, _: &[RecommendationLogEntry]) -> Result<()> {
        storage_down()
    }

    async fn recommendations_since(
        &self,
        _: SteamId,
        _: UnixSeconds,
    ) -> Result<Vec<RecommendationLogEntry>> {
        storage_down()
    }
}

/// Remembers every progress report.
#[derive(Default)]
struct Recorder(Mutex<Vec<(u64, u64, String)>>);

impl ProgressSink for Recorder {
    fn report(&self, done: u64, total: u64, message: &str) {
        self.0
            .lock()
            .unwrap()
            .push((done, total, message.to_owned()));
    }
}

impl Recorder {
    fn messages(&self) -> Vec<String> {
        let reports = self.0.lock().unwrap();
        reports
            .iter()
            .map(|(_, _, message)| message.clone())
            .collect()
    }

    fn steps(&self) -> Vec<(u64, u64)> {
        let reports = self.0.lock().unwrap();
        reports
            .iter()
            .map(|(done, total, _)| (*done, *total))
            .collect()
    }
}

/// A world whose catalog is scripted; the handle allows inspecting it.
fn with_catalog(script: Script, adjust: impl FnOnce(&mut ScriptedCatalog)) -> World {
    with_catalog_and_config(script, AdvisorConfig::default(), adjust).0
}

fn with_catalog_and_config(
    script: Script,
    config: AdvisorConfig,
    adjust: impl FnOnce(&mut ScriptedCatalog),
) -> (World, Arc<ScriptedCatalog>) {
    let steam = Arc::new(script.steam());
    let mut catalog = ScriptedCatalog::healthy(steam.clone());
    adjust(&mut catalog);
    let catalog = Arc::new(catalog);
    let world = World::assemble(
        steam.clone(),
        steam.clone(),
        catalog.clone(),
        Some(steam),
        config,
    );
    (world, catalog)
}

fn with_tracker(script: Script, tracker: Option<Arc<dyn PriceHistoryProvider>>) -> World {
    let steam = Arc::new(script.steam());
    World::assemble(
        steam.clone(),
        steam.clone(),
        steam,
        tracker,
        AdvisorConfig::default(),
    )
}

/// One catalog call per app, one at a time: failures hit exactly one app
/// and progress is easy to count.
fn one_by_one() -> AdvisorConfig {
    AdvisorConfig {
        metadata_batch_size: 1,
        metadata_concurrency: 1,
        ..AdvisorConfig::default()
    }
}

fn new_memory(text: &str, rule: Option<Rule>) -> NewMemory {
    NewMemory {
        text: text.to_owned(),
        rule,
        source: MemorySource::Conversation,
        expires_at: None,
    }
}

fn like(subject: &str) -> Rule {
    Rule::Taste {
        subject: subject.to_owned(),
        sentiment: Sentiment::Like,
    }
}

fn feedback(app: u32, name: &str, verdict: GameVerdict) -> Rule {
    Rule::GameFeedback {
        app_id: AppId(app),
        name: name.to_owned(),
        verdict,
    }
}

fn invalid<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::InvalidInput(message)) => message,
        other => panic!("expected invalid input, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Fetching
// ---------------------------------------------------------------------------

#[tokio::test]
async fn metadata_loading_reports_progress_batch_by_batch() {
    let config = AdvisorConfig {
        metadata_batch_size: 2,
        metadata_concurrency: 3,
        ..AdvisorConfig::default()
    };
    let script = Script::souls_fan()
        .backlog(store_app(10, "Backlog Souls", SOULS))
        .store(store_app(11, "Store Souls", SOULS))
        .store(store_app(12, "Store Farm", FARM));
    let world = World::configured(Arc::new(script.steam()), config);

    let recorder = Recorder::default();
    world
        .advisor
        .recommend(player(), &RecommendRequest::default(), &recorder)
        .await
        .unwrap();

    // Four played games and three candidates, two per catalog call.
    assert_eq!(recorder.steps(), [(0, 7), (2, 7), (4, 7), (6, 7), (7, 7)]);
    assert!(
        recorder
            .messages()
            .iter()
            .all(|message| message == "Loading store data")
    );

    let recorder = Recorder::default();
    let calls_before = world
        .steam
        .catalog_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    world
        .advisor
        .taste_profile(player(), AnalysisDepth::Full, &recorder)
        .await
        .unwrap();
    assert_eq!(recorder.steps(), [(0, 4), (2, 4), (4, 4)]);
    let calls = world
        .steam
        .catalog_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(calls - calls_before, 2, "one catalog call per batch");
}

#[tokio::test]
async fn a_quick_analysis_covers_the_most_played_games_and_says_it_is_a_sample() {
    let config = AdvisorConfig {
        quick_analysis_games: 2,
        ..AdvisorConfig::default()
    };
    let script = Script::newcomer()
        .played(store_app(1, "Most Played", SOULS), 300, 10)
        .played(store_app(2, "Second", SOULS), 200, 10)
        .played(store_app(3, "Third", FARM), 20, 10)
        .played(store_app(4, "Fourth", FARM), 10, 10);
    let world = World::configured(Arc::new(script.steam()), config);

    let quick = world
        .advisor
        .taste_profile(player(), AnalysisDepth::Quick, &NoProgress)
        .await
        .unwrap();
    assert_eq!(quick.coverage.played_games, 4);
    assert_eq!(quick.coverage.games_with_metadata, 2);
    // Looking at the most played games only is what "quick" means. It
    // is said as a fact about the analysis, and it is not incompleteness:
    // asking again would give the same answer.
    assert!(quick.coverage.complete);
    let sampled = quick.coverage.sampled.expect("a quick analysis says so");
    assert_eq!((sampled.analysed, sampled.total), (2, 4));
    assert!(
        sampled.playtime_share > 0.9 && quick.coverage.hours_covered > 0.9,
        "the top two hold most of the hours"
    );
    assert!(quick.caveats.is_empty() && quick.store_gaps.is_none());
    assert!(quick.likes.iter().all(|l| l.name != "Farming Sim"));

    let full = world
        .advisor
        .taste_profile(player(), AnalysisDepth::Full, &NoProgress)
        .await
        .unwrap();
    assert_eq!(full.coverage.games_with_metadata, 4);
    assert!(full.coverage.complete);
    assert_eq!(full.coverage.hours_covered, 1.0);
    assert!(full.likes.iter().any(|l| l.name == "Farming Sim"));
    assert_eq!(full.generated_at, QUIET);
}

#[tokio::test]
async fn a_game_the_player_rated_is_analysed_even_outside_the_most_played() {
    let config = AdvisorConfig {
        quick_analysis_games: 1,
        ..AdvisorConfig::default()
    };
    let script = Script::newcomer()
        .played(store_app(1, "Most Played", SOULS), 300, 10)
        .played(store_app(2, "Short And Sweet", FARM), 2, 10);
    let world = World::configured(Arc::new(script.steam()), config);
    world
        .remember(
            "Loved it",
            feedback(2, "Short And Sweet", GameVerdict::Loved),
        )
        .await;

    let profile = world.taste().await;

    assert!(profile.likes.iter().any(|l| l.name == "Farming Sim"));
    assert_eq!(profile.coverage.games_with_metadata, 2);
}

#[tokio::test]
async fn the_store_region_follows_the_country_on_the_profile() {
    let config = AdvisorConfig {
        default_region: Region {
            country: "GB".to_owned(),
            language: "german".to_owned(),
        },
        ..AdvisorConfig::default()
    };
    let script = Script::souls_fan().store(store_app(10, "Store Souls", SOULS));
    let (world, catalog) = with_catalog_and_config(script, config, |_| {});
    let set_country = |country: Option<&str>| {
        let mut players = world.steam.players.lock().unwrap();
        players.get_mut(&player()).unwrap().country = country.map(str::to_owned);
    };
    let asked = || std::mem::take(&mut *catalog.regions.lock().unwrap());
    let region = |country: &str| Region {
        country: country.to_owned(),
        language: "german".to_owned(),
    };

    set_country(Some("de"));
    world.advice(10).await;
    let regions = asked();
    assert!(!regions.is_empty());
    assert!(regions.iter().all(|r| *r == region("DE")), "{regions:?}");

    // No country, or something that is not a country code: the default.
    for hidden in [None, Some("Germany"), Some("")] {
        set_country(hidden);
        world.recommend(&again()).await;
        let regions = asked();
        assert!(
            regions.iter().all(|r| *r == region("GB")),
            "{hidden:?}: {regions:?}"
        );
    }
}

#[tokio::test]
async fn candidates_and_wishlist_lookups_are_capped() {
    let config = AdvisorConfig {
        candidate_cap: 3,
        ..AdvisorConfig::default()
    };
    let mut script = Script::souls_fan();
    for id in 10..20 {
        script = script.wish(priced(store_app_named(id, "Wish", SOULS), 1999, 10));
    }
    let world = World::configured(Arc::new(script.steam()), config);

    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(set.items.len(), 3);

    let view = world.advisor.wishlist(player(), 50).await.unwrap();
    assert_eq!(view.total, 10, "the total is the real size of the wishlist");
    assert_eq!(view.items.len(), 3);
    assert!(
        view.caveats
            .contains(&"Only the first 3 of 10 wishlist entries were looked up.".to_owned())
    );
}

// ---------------------------------------------------------------------------
// Partial failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_price_tracker_that_is_down_costs_confidence_not_the_answer() {
    let script = Script::souls_fan().special(priced(store_app(50, "Ember", SOULS), 3999, 50));
    let world = with_tracker(script, Some(Arc::new(FailingTracker(upstream_down))));

    let advice = world.advice(50).await;
    assert_eq!(advice.verdict, Verdict::BuyNow);
    assert_eq!(advice.confidence, Confidence::Medium);
    assert!(advice.price_history.is_none());
    assert_eq!(
        advice.missing,
        ["Price history: the price tracker could not be reached."]
    );

    let report = world.advisor.game(player(), AppId(50)).await.unwrap();
    assert!(report.price_history.is_none());
    assert_eq!(
        report.caveats,
        ["Price history is unavailable: the price tracker could not be reached."]
    );

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert_eq!(deals.items.len(), 1);
    assert!(!deals.items[0].at_historic_low);
    assert!(
        deals
            .caveats
            .iter()
            .any(|c| c.contains("price tracker could not be reached"))
    );
}

#[tokio::test]
async fn the_price_tracker_is_optional() {
    let script = Script::souls_fan().special(priced(store_app(50, "Ember", SOULS), 3999, 50));
    let world = with_tracker(script, None);

    let advice = world.advice(50).await;
    assert_eq!(advice.verdict, Verdict::BuyNow);
    assert_eq!(
        advice.missing,
        ["Price history: no price tracker is configured."]
    );

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert_eq!(deals.items.len(), 1);
    assert!(
        deals
            .caveats
            .iter()
            .any(|c| c.starts_with("No price tracker is configured"))
    );

    // A tracker that reports itself unconfigured reads the same.
    let script = Script::souls_fan().exists(priced(store_app(50, "Ember", SOULS), 3999, 50));
    let unconfigured = || Error::NotConfigured("ITAD_API_KEY".to_owned());
    let world = with_tracker(script, Some(Arc::new(FailingTracker(unconfigured))));
    assert_eq!(
        world.advice(50).await.missing,
        ["Price history: no price tracker is configured."]
    );
}

#[tokio::test]
async fn a_game_the_tracker_does_not_know_is_reported_as_such() {
    let world = Script::souls_fan()
        .exists(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .start();

    assert_eq!(
        world.advice(50).await.missing,
        ["Price history: the price tracker has no record of this game."]
    );
}

#[tokio::test]
async fn a_private_wishlist_is_a_caveat_not_an_error() {
    let script = Script::souls_fan()
        .backlog(store_app(10, "Backlog Souls", SOULS))
        .wish(store_app(11, "Wished Souls", SOULS));
    let steam = Arc::new(script.steam());
    let world = World::assemble(
        steam.clone(),
        Arc::new(HiddenWishlist(steam.clone())),
        steam.clone(),
        Some(steam),
        AdvisorConfig::default(),
    );

    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Backlog Souls"]);
    assert_eq!(
        set.caveats,
        ["Your Steam wishlist is private, so wishlist games are not included."]
    );

    let advice = world.advice(11).await;
    assert!(!advice.game.on_wishlist, "unknown is not claimed");
    assert_eq!(
        advice.confidence,
        Confidence::Medium,
        "the library is still known"
    );

    let view = world.advisor.wishlist(player(), 10).await.unwrap();
    assert!(view.items.is_empty());
    assert!(view.caveats[0].starts_with("Your Steam wishlist is private"));

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert!(
        deals
            .caveats
            .iter()
            .any(|c| c.contains("wishlist is private"))
    );
}

#[tokio::test]
async fn a_failed_metadata_batch_costs_those_games_only() {
    let script = Script::souls_fan()
        .store(store_app(10, "Unreachable", SOULS))
        .store(store_app(11, "Reachable", SOULS));
    let (world, _) = with_catalog_and_config(script, one_by_one(), |catalog| {
        catalog.poison = Some(AppId(10));
    });

    let set = world.recommend(&RecommendRequest::default()).await;

    assert_eq!(names(&set), ["Reachable"]);
    assert!(
        set.caveats.iter().any(
            |c| c.starts_with("Store pages could not be loaded right now for 1 of the 6 games")
        ),
        "{:?}",
        set.caveats
    );
    assert!(set.degraded, "a partial answer says that it is one");
    let gaps = set.store_gaps.expect("the gap is counted");
    assert_eq!((gaps.looked_up, gaps.not_loaded, gaps.stale), (6, 1, 0));
    assert!(
        set.caveats
            .iter()
            .all(|c| !c.contains("503") && !c.contains("service unavailable")),
        "transport details stay in the log: {:?}",
        set.caveats
    );
    assert!(!set.coverage.complete);
    assert_eq!(set.coverage.games_with_metadata, 4);
}

#[tokio::test]
async fn missing_taste_evidence_is_listed_with_the_advice() {
    let script = Script::souls_fan().exists(priced(store_app(50, "Ember", SOULS), 3999, 50));
    let (world, _) = with_catalog_and_config(script, one_by_one(), |catalog| {
        catalog.poison = Some(AppId(1));
    });

    let advice = world.advice(50).await;

    assert_eq!(
        advice.verdict,
        Verdict::BuyNow,
        "three favourites still make the case"
    );
    assert!(
        advice.missing.iter().any(
            |m| m.starts_with("Store pages could not be loaded right now for 1 of the 4 games")
        ),
        "{:?}",
        advice.missing
    );
}

#[tokio::test]
async fn the_store_front_being_down_leaves_backlog_and_wishlist() {
    let script = Script::souls_fan()
        .backlog(store_app(10, "Backlog Souls", SOULS))
        .wish(priced(store_app(11, "Wished Souls", SOULS), 3999, 50))
        .store(store_app(12, "Store Souls", SOULS));
    let world = with_catalog(script, |catalog| catalog.featured_down = true);

    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(set.items.len(), 2);
    assert!(!names(&set).contains(&"Store Souls"));
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("featured lists could not be loaded"))
    );

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert_eq!(deals.items.len(), 1);
    assert!(
        deals
            .caveats
            .iter()
            .any(|c| c.contains("featured lists could not be loaded"))
    );

    // Wishlist deals alone never ask for the store front.
    let wishlist_only = DealRequest {
        include_store: false,
        ..DealRequest::default()
    };
    let deals = world.advisor.deals(player(), &wishlist_only).await.unwrap();
    assert_eq!(deals.items.len(), 1);
    assert!(deals.caveats.iter().all(|c| !c.contains("featured lists")));
}

#[tokio::test]
async fn a_store_that_is_down_entirely_fails_what_is_about_the_store() {
    let script = Script::souls_fan().store(store_app(10, "Store Souls", SOULS));
    let world = with_catalog(script, |catalog| catalog.down = true);
    let advisor = &world.advisor;

    // Nothing can be said about a game without its store page...
    let advice = advisor.buy_advice(player(), &[AppId(10)]).await;
    assert!(matches!(advice, Err(Error::Upstream { .. })));
    let report = advisor.game(player(), AppId(10)).await;
    assert!(matches!(report, Err(Error::Upstream { .. })));
    // ...or about taste without a single game's tags.
    let profile = advisor
        .taste_profile(player(), AnalysisDepth::Quick, &NoProgress)
        .await;
    assert!(matches!(profile, Err(Error::Upstream { .. })));

    // Recommendations and deals have candidates and not one store page:
    // that is an outage to report, not "nothing to recommend". (This
    // used to be an empty success with a caveat, which callers took for
    // a real answer.)
    let set = advisor
        .recommend(player(), &RecommendRequest::default(), &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Upstream { .. })), "{set:?}");
    let deals = advisor.deals(player(), &DealRequest::default()).await;
    assert!(matches!(deals, Err(Error::Upstream { .. })), "{deals:?}");

    // Search still returns names and prices from the search index.
    let hits = advisor
        .search_games(player(), "store souls", 5)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "Store Souls");
    assert!(hits[0].tags.is_empty() && hits[0].review_percent.is_none());
    assert_eq!(hits[0].price.as_ref().map(|p| p.final_cents), Some(1999));

    // What does not need the store is unaffected.
    assert!(advisor.profile(player()).await.is_ok());
    assert!(
        advisor
            .library(player(), &LibraryQuery::default())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn cancellation_is_never_swallowed() {
    let script = || {
        Script::souls_fan()
            .wish(store_app(10, "Wished Souls", SOULS))
            .store(store_app(11, "Store Souls", SOULS))
    };
    let cancelled = || Error::Cancelled;

    let world = with_catalog(script(), |catalog| {
        catalog.poison = Some(AppId(11));
        catalog.failure = cancelled;
    });
    let request = RecommendRequest::default();
    let set = world
        .advisor
        .recommend(player(), &request, &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Cancelled)));

    let world = with_catalog(script(), |catalog| {
        catalog.featured_down = true;
        catalog.failure = cancelled;
    });
    let set = world
        .advisor
        .recommend(player(), &request, &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Cancelled)));
    let deals = world.advisor.deals(player(), &DealRequest::default()).await;
    assert!(matches!(deals, Err(Error::Cancelled)));

    let world = with_tracker(script(), Some(Arc::new(FailingTracker(cancelled))));
    let advice = world.advisor.buy_advice(player(), &[AppId(10)]).await;
    assert!(matches!(advice, Err(Error::Cancelled)));
    let report = world.advisor.game(player(), AppId(10)).await;
    assert!(matches!(report, Err(Error::Cancelled)));
}

#[tokio::test]
async fn storage_failures_are_not_papered_over() {
    let steam = Arc::new(
        Script::souls_fan()
            .store(store_app(10, "Store Souls", SOULS))
            .steam(),
    );
    let advisor = steam_mcp_core::SteamAdvisor::new(
        steam.clone(),
        steam.clone(),
        Some(steam),
        Arc::new(BrokenStore),
        Arc::new(steam_mcp_core::testing::FixedClock::new(QUIET)),
        AdvisorConfig::default(),
    );

    // Advice that ignored the player's stated rules would contradict them.
    let set = advisor
        .recommend(player(), &RecommendRequest::default(), &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Storage(_))));
    let advice = advisor.buy_advice(player(), &[AppId(10)]).await;
    assert!(matches!(advice, Err(Error::Storage(_))));
    let saved = advisor.remember(player(), new_memory("a note", None)).await;
    assert!(matches!(saved, Err(Error::Storage(_))));

    // The library itself has nothing to do with memories.
    assert!(
        advisor
            .library(player(), &LibraryQuery::default())
            .await
            .is_ok()
    );
    assert!(advisor.recent_activity(player()).await.is_ok());
}

// ---------------------------------------------------------------------------
// The recommendation log
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shown_recommendations_are_logged_and_forgotten_on_request() {
    let world = Script::souls_fan()
        .store(store_app(10, "Souls A", SOULS))
        .store(store_app(11, "Souls B", SOULS))
        .start();
    let request = RecommendRequest {
        limit: 1,
        ..RecommendRequest::default()
    };

    let first = world.recommend(&request).await;
    let log = world
        .memories
        .recommendations_since(player(), 0)
        .await
        .unwrap();
    assert_eq!(
        log,
        [RecommendationLogEntry {
            app_id: first.items[0].game.app_id,
            at: QUIET,
            outcome: RecommendationOutcome::Shown,
        }]
    );
    // The log is per player.
    assert!(
        world
            .memories
            .recommendations_since(other_user(), 0)
            .await
            .unwrap()
            .is_empty()
    );

    world.note("something to forget").await;
    assert_eq!(world.advisor.forget_everything(player()).await.unwrap(), 1);
    let fresh = world.recommend(&request).await;
    assert_eq!(names(&fresh), names(&first), "the slate is clean");
    assert!(fresh.notes.is_empty());
}

#[tokio::test]
async fn an_empty_answer_logs_nothing() {
    let world = Script::newcomer().start();

    let set = world.recommend(&RecommendRequest::default()).await;

    assert!(set.items.is_empty());
    assert!(
        set.caveats
            .contains(&"No candidate passed the filters.".to_owned())
    );
    let log = world
        .memories
        .recommendations_since(player(), 0)
        .await
        .unwrap();
    assert!(log.is_empty());
}

// ---------------------------------------------------------------------------
// Remembering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn game_feedback_is_saved_under_the_stores_name() {
    let world = Script::souls_fan()
        .exists(store_app(50, "ELDEN RING", SOULS))
        .start();
    let advisor = &world.advisor;

    let memory = new_memory(
        "  loved elden ring  ",
        Some(feedback(50, "eldenring lol", GameVerdict::Loved)),
    );
    let saved = advisor.remember(player(), memory).await.unwrap();

    assert_eq!(saved.memory.text, "loved elden ring");
    assert_eq!(
        saved.memory.rule,
        Some(feedback(50, "ELDEN RING", GameVerdict::Loved))
    );
    assert_eq!(saved.memory.kind(), MemoryKind::GameFeedback);
    let report = advisor.game(player(), AppId(50)).await.unwrap();
    assert_eq!(report.feedback.map(|m| m.id), Some(saved.memory.id.clone()));

    // A second verdict on the same game replaces the first.
    let memory = new_memory("cooled on it", Some(feedback(50, "", GameVerdict::Mixed)));
    let changed = advisor.remember(player(), memory).await.unwrap();
    assert_eq!(changed.replaced.map(|m| m.id), Some(saved.memory.id));

    // Feedback on something that is not on the store cannot be applied.
    let memory = new_memory("?", Some(feedback(999, "Ghost", GameVerdict::Liked)));
    let unknown = advisor.remember(player(), memory).await;
    assert!(
        matches!(&unknown, Err(Error::NotFound(what)) if what.starts_with("app 999 has no store page")),
        "{unknown:?}"
    );
    let all = advisor
        .memories(player(), &MemoryFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
}

#[tokio::test]
async fn rules_that_could_never_apply_are_rejected_with_a_reason() {
    let world = Script::newcomer().start();
    let advisor = &world.advisor;
    let save = |rule: Rule| advisor.remember(player(), new_memory("a statement", Some(rule)));
    let budget = |currency: &str| Rule::Budget {
        max_price_cents: 2000,
        currency: currency.to_owned(),
    };

    assert!(invalid(save(Rule::MinDiscount { percent: 101 }).await).contains("between 0 and 100"));
    assert!(invalid(save(Rule::MinReviewScore { percent: 200 }).await).contains("0 and 100"));
    for currency in ["usd", "US", "USDT", "U$D", ""] {
        assert!(
            invalid(save(budget(currency)).await).contains("ISO 4217"),
            "{currency}"
        );
    }
    assert!(invalid(save(like("   ")).await).contains("subject is empty"));
    assert!(invalid(save(like("!!!")).await).contains("subject is empty"));
    let sentence = "x".repeat(MAX_SUBJECT_CHARS + 1);
    assert!(invalid(save(like(&sentence)).await).contains("longer than 60 characters"));

    let empty_text = advisor
        .remember(player(), new_memory("  ", Some(like("Co-op"))))
        .await;
    assert!(invalid(empty_text).contains("text is empty"));
    let expired = NewMemory {
        expires_at: Some(QUIET - DAY),
        ..new_memory("too late", None)
    };
    assert!(invalid(advisor.remember(player(), expired).await).contains("must be in the future"));

    let stored = advisor
        .memories(player(), &MemoryFilter::default())
        .await
        .unwrap();
    assert!(stored.is_empty(), "nothing invalid was stored");

    // The boundaries themselves are fine, and subjects are trimmed.
    assert!(save(Rule::MinDiscount { percent: 100 }).await.is_ok());
    assert!(save(Rule::MinReviewScore { percent: 0 }).await.is_ok());
    assert!(save(budget("EUR")).await.is_ok());
    let saved = save(like("  Co-op ")).await.unwrap();
    assert_eq!(saved.memory.rule, Some(like("Co-op")));
    let boundary = "y".repeat(MAX_SUBJECT_CHARS);
    assert!(save(like(&boundary)).await.is_ok());
}

#[tokio::test]
async fn memories_can_be_changed_listed_and_forgotten() {
    let world = Script::souls_fan()
        .exists(store_app(50, "Ember", SOULS))
        .start();
    let advisor = &world.advisor;
    let id = world.note("I play on a laptop").await;
    world.remember("I like co-op", like("Co-op")).await;

    // Turning a note into a rule validates the rule like `remember` does.
    let patch = |rule: Rule| MemoryPatch {
        rule: Some(Some(rule)),
        ..MemoryPatch::default()
    };
    let bad = advisor
        .update_memory(player(), &id, patch(Rule::MinDiscount { percent: 150 }))
        .await;
    assert!(invalid(bad).contains("between 0 and 100"));
    let named = advisor
        .update_memory(
            player(),
            &id,
            patch(feedback(50, "wrong name", GameVerdict::Liked)),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(named.rule, Some(feedback(50, "Ember", GameVerdict::Liked)));
    let ghost = advisor
        .update_memory(
            player(),
            &id,
            patch(feedback(999, "Ghost", GameVerdict::Liked)),
        )
        .await;
    assert!(matches!(ghost, Err(Error::NotFound(_))));

    // Text and expiry are checked too; an untouched field stays as it was.
    let retexted = MemoryPatch {
        text: Some("  I play on a Steam Deck now ".to_owned()),
        ..MemoryPatch::default()
    };
    let updated = advisor
        .update_memory(player(), &id, retexted)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.text, "I play on a Steam Deck now");
    assert_eq!(updated.rule, named.rule);
    let blank = MemoryPatch {
        text: Some(" ".to_owned()),
        ..MemoryPatch::default()
    };
    assert!(invalid(advisor.update_memory(player(), &id, blank).await).contains("empty"));
    let past = MemoryPatch {
        expires_at: Some(Some(QUIET - 1)),
        ..MemoryPatch::default()
    };
    assert!(
        invalid(advisor.update_memory(player(), &id, past).await).contains("must be in the future")
    );
    let cleared = MemoryPatch {
        rule: Some(None),
        expires_at: Some(None),
        ..MemoryPatch::default()
    };
    let note = advisor
        .update_memory(player(), &id, cleared)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(note.kind(), MemoryKind::Note);

    let missing = MemoryId("mem_nope".to_owned());
    let nothing = advisor
        .update_memory(player(), &missing, MemoryPatch::default())
        .await;
    assert!(matches!(nothing, Ok(None)));
    assert!(advisor.forget(player(), &missing).await.unwrap().is_none());

    // Listing filters by kind; forgetting returns what was forgotten.
    let tastes = MemoryFilter {
        kind: Some(MemoryKind::Taste),
        ..MemoryFilter::default()
    };
    let listed = advisor.memories(player(), &tastes).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].text, "I like co-op");
    let forgotten = advisor.forget(player(), &id).await.unwrap().unwrap();
    assert_eq!(forgotten.id, id);
    assert_eq!(advisor.profile(player()).await.unwrap().memory_count, 1);
}

#[tokio::test]
async fn one_players_memories_never_steer_another_players_answers() {
    let script = Script::souls_fan().store(store_app(10, "Store Souls", SOULS));
    let games = script.owned.clone();
    let world = World::on(Arc::new(script.steam().with_library(other_user(), games)));
    world
        .remember(
            "No Souls-likes",
            Rule::Taste {
                subject: "Souls-like".to_owned(),
                sentiment: Sentiment::Avoid,
            },
        )
        .await;

    let mine = world.recommend(&again()).await;
    let theirs = world
        .advisor
        .recommend(other_user(), &again(), &NoProgress)
        .await
        .unwrap();

    assert!(mine.items.is_empty());
    assert_eq!(names(&theirs), ["Store Souls"]);
    assert!(theirs.excluded.is_empty() && theirs.items[0].memory_ids.is_empty());
    assert_eq!(
        world
            .advisor
            .profile(other_user())
            .await
            .unwrap()
            .memory_count,
        0
    );
}

// ---------------------------------------------------------------------------
// Inputs and lookups
// ---------------------------------------------------------------------------

#[tokio::test]
async fn buy_advice_validates_what_it_is_asked_about() {
    let world = Script::souls_fan()
        .exists(store_app(50, "Ember", SOULS))
        .exists(store_app(51, "Cinder", SOULS))
        .start();
    let advisor = &world.advisor;

    assert!(invalid(advisor.buy_advice(player(), &[]).await).contains("no app ids"));
    let too_many: Vec<AppId> = (1..=MAX_ADVICE_APPS as u32 + 1).map(AppId).collect();
    assert!(invalid(advisor.buy_advice(player(), &too_many).await).contains("at most 5"));
    assert_eq!(MAX_ADVICE_APPS, 5, "the limit the tool schema promises");

    // An app without a store page costs the others nothing: it is named
    // as such, next to the advice for the rest.
    let mixed = advisor
        .buy_advice(player(), &[AppId(50), AppId(999)])
        .await
        .unwrap();
    assert_eq!(mixed.advice.len(), 1);
    assert_eq!(mixed.advice[0].game.app_id, AppId(50));
    assert_eq!(mixed.unanswered.len(), 1);
    assert_eq!(mixed.unanswered[0].app_id, AppId(999));
    assert_eq!(mixed.unanswered[0].reason, UnansweredReason::NoStorePage);
    assert!(!mixed.degraded, "a wrong id is an answer, not an outage");
    assert!(
        mixed.caveats[0].starts_with("1 requested game has no store page"),
        "{:?}",
        mixed.caveats
    );
    // With nothing to advise on, the call fails and says why.
    let unknown = advisor.buy_advice(player(), &[AppId(999)]).await;
    assert!(
        matches!(&unknown, Err(Error::NotFound(what)) if what.starts_with("app 999 has no store page")),
        "{unknown:?}"
    );

    // Order and duplicates are the caller's business.
    let asked = [AppId(51), AppId(50), AppId(51)];
    let advice = advisor.buy_advice(player(), &asked).await.unwrap().advice;
    let answered: Vec<AppId> = advice.iter().map(|a| a.game.app_id).collect();
    assert_eq!(answered, asked);
    assert_eq!(advice[0], advice[2]);
}

#[tokio::test]
async fn expansions_are_judged_against_the_base_game() {
    let mut expansion = store_app(60, "Souls 1: The Depths", SOULS);
    expansion.kind = steam_mcp_core::model::AppKind::Dlc;
    expansion.parent_app = Some(AppId(1));
    let mut orphan = store_app(61, "Other Game: Expansion", SOULS);
    orphan.kind = steam_mcp_core::model::AppKind::Dlc;
    orphan.parent_app = Some(AppId(777));
    let world = Script::souls_fan().exists(expansion).exists(orphan).start();

    let advice = world
        .advisor
        .buy_advice(player(), &[AppId(60), AppId(61)])
        .await
        .unwrap()
        .advice;

    let says = |index: usize, sentence: &str| {
        let factors = &advice[index].factors;
        factors.iter().any(|f| f.detail == sentence)
    };
    assert!(says(0, "This is DLC for a game you own."));
    assert!(says(
        1,
        "This is DLC and you do not own the base game it needs, so it is at most worth considering together with the base game."
    ));
    // The sentence is acted on: the same expansion at the same price is
    // a purchase for the owner of the base game and at most a maybe for
    // everyone else.
    assert_eq!(advice[0].verdict, Verdict::BuyNow, "{:#?}", advice[0]);
    assert_eq!(advice[1].verdict, Verdict::Consider, "{:#?}", advice[1]);

    // With a private library, owning the base game is unknown, not denied.
    world.steam.make_private(player());
    let advice = world
        .advisor
        .buy_advice(player(), &[AppId(60)])
        .await
        .unwrap()
        .advice;
    let factors = &advice[0].factors;
    assert!(
        factors
            .iter()
            .any(|f| f.detail == "This is DLC and needs its base game."),
        "{factors:#?}"
    );
}

#[tokio::test]
async fn a_game_report_gathers_everything_known_about_one_game() {
    let mut app = priced(store_app(1, "Souls 1", SOULS), 3999, 0);
    app.genres = vec!["RPG".to_owned()];
    app.features = vec!["Single-player".to_owned()];
    app.developers = vec!["Ash Studio".to_owned()];
    app.publishers = vec!["Ember Publishing".to_owned()];
    app.metacritic = Some(91);
    app.recent_reviews = Some(ReviewSummary {
        positive: 80,
        negative: 20,
        label: None,
    });
    let script = Script::souls_fan().exists(app).low(1, 999);
    let world = script.start();
    world.steam.achievements.lock().unwrap().insert(
        (player(), AppId(1)),
        AchievementProgress {
            app_id: AppId(1),
            unlocked: 30,
            total: 42,
            last_unlocked_at: Some(QUIET - DAY),
        },
    );
    let memory = world
        .remember("A favourite", feedback(1, "", GameVerdict::Loved))
        .await;

    let report = world.advisor.game(player(), AppId(1)).await.unwrap();

    assert_eq!(
        report.game.owned.as_ref().map(|o| o.playtime_hours),
        Some(75.0)
    );
    assert_eq!(report.achievements.as_ref().map(|a| a.unlocked), Some(30));
    assert_eq!(report.feedback.map(|m| m.id), Some(memory));
    assert_eq!(report.price_history.unwrap().steam_low.unwrap().cents, 999);
    assert_eq!(report.recent_review_percent, Some(80));
    assert_eq!(report.metacritic, Some(91));
    assert_eq!(report.genres, ["RPG"]);
    assert_eq!(report.features, ["Single-player"]);
    assert_eq!(report.developers, ["Ash Studio"]);
    assert_eq!(report.publishers, ["Ember Publishing"]);
    assert!(report.taste.unwrap().score >= 80);
    assert!(report.caveats.is_empty(), "{:?}", report.caveats);

    let unknown = world.advisor.game(player(), AppId(999)).await;
    assert!(
        matches!(&unknown, Err(Error::NotFound(what)) if what.starts_with("app 999 has no store page")),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn a_thin_library_is_said_to_be_too_thin_to_judge_fit() {
    let world = Script::newcomer()
        .played(store_app(1, "Only Game", SOULS), 50, 10)
        .exists(store_app(50, "Ember", SOULS))
        .start();

    let report = world.advisor.game(player(), AppId(50)).await.unwrap();
    assert!(report.taste.is_none());
    assert!(
        report
            .caveats
            .iter()
            .any(|c| c.starts_with("Too few played games"))
    );

    let advice = world.advice(50).await;
    assert!(advice.taste.is_none());
    assert!(advice.confidence < Confidence::High);
    assert!(
        advice.missing.iter().any(|m| m.contains("taste")),
        "{:?}",
        advice.missing
    );
}

#[tokio::test]
async fn search_results_carry_what_the_player_owns_and_wants() {
    let mut script = Script::souls_fan()
        .backlog(store_app(10, "Lantern Keep", SOULS))
        .wish(store_app(11, "Lantern Road", FARM))
        .exists(store_app(12, "Lanternfall", FARM));
    for id in 100..140 {
        script = script.exists(store_app_named(id, "Lantern Clone", FARM));
    }
    let world = script.start();
    let advisor = &world.advisor;

    let hits = advisor
        .search_games(player(), "  LANTERN ", 3)
        .await
        .unwrap();
    assert_eq!(hits.len(), 3);
    let by_name = |name: &str| hits.iter().find(|h| h.name == name).unwrap();
    assert_eq!(
        by_name("Lantern Keep")
            .owned
            .as_ref()
            .map(|o| o.playtime_hours),
        Some(0.0)
    );
    assert!(by_name("Lantern Road").on_wishlist && by_name("Lantern Road").owned.is_none());
    assert!(!by_name("Lanternfall").on_wishlist && by_name("Lanternfall").owned.is_none());
    assert_eq!(by_name("Lanternfall").review_percent, Some(90));

    let many = advisor
        .search_games(player(), "lantern", 1_000)
        .await
        .unwrap();
    assert_eq!(many.len(), MAX_SEARCH_RESULTS);
    assert_eq!(
        advisor
            .search_games(player(), "lantern", 0)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        advisor
            .search_games(player(), "no such game", 5)
            .await
            .unwrap()
            .is_empty()
    );

    assert!(invalid(advisor.search_games(player(), "   ", 5).await).contains("empty"));
    let essay = "a".repeat(101);
    assert!(invalid(advisor.search_games(player(), &essay, 5).await).contains("longer than 100"));
}

#[tokio::test]
async fn the_library_views_are_served_from_steam_as_is() {
    let mut script = Script::souls_fan()
        .backlog(store_app(10, "Never Launched", SOULS))
        .backlog(store_app(11, "Also Never Launched", FARM));
    script.owned[0].playtime_2weeks_minutes = 120;
    script.owned[0].last_played = Some(QUIET - DAY);
    let world = script.start();
    let advisor = &world.advisor;

    let profile = advisor.profile(player()).await.unwrap();
    let stats = profile.library.unwrap();
    assert_eq!(
        (stats.total_games, stats.played_games, stats.unplayed_games),
        (6, 4, 2)
    );
    assert_eq!(stats.total_hours, 300.0);
    assert!(!profile.library_private);
    assert_eq!(
        profile.top_games.len(),
        4,
        "only played games are top games"
    );
    assert_eq!(profile.memory_count, 0);

    let backlog = LibraryQuery {
        status: LibraryStatus::Backlog,
        limit: 1,
        ..LibraryQuery::default()
    };
    let page = advisor.library(player(), &backlog).await.unwrap();
    assert_eq!(page.total_matching, 2);
    assert_eq!(
        page.items[0].name, "Also Never Launched",
        "ties are broken by name"
    );
    assert_eq!(page.next_offset, Some(1));

    let recent = advisor.recent_activity(player()).await.unwrap();
    assert_eq!(recent.games.len(), 1);
    assert_eq!(recent.games[0].name, "Souls 1");
    assert_eq!(recent.hours_last_2_weeks, 2.0);
    assert_eq!(recent.previously_active.len(), 3);

    // Nobody by that id: the profile is the one thing that needs the player.
    let nobody = SteamId::new(76_561_197_960_299_999).unwrap();
    assert!(matches!(
        advisor.profile(nobody).await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn a_game_played_without_owning_it_still_counts_as_recent_activity() {
    /// Steam lists a family-shared game as recently played but not as owned.
    struct FamilyShare(Arc<FakeSteam>);

    #[async_trait]
    impl PlayerData for FamilyShare {
        async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
            self.0.player_summary(user).await
        }

        async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
            self.0.owned_games(user).await
        }

        async fn recently_played(&self, _user: SteamId) -> Result<Vec<OwnedGame>> {
            Ok(vec![OwnedGame {
                playtime_2weeks_minutes: 90,
                last_played: Some(QUIET - DAY),
                ..owned(77, "Borrowed Game", 90)
            }])
        }

        async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
            self.0.wishlist(user).await
        }

        async fn achievements(
            &self,
            user: SteamId,
            app: AppId,
        ) -> Result<Option<AchievementProgress>> {
            self.0.achievements(user, app).await
        }

        async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
            self.0.resolve_vanity(name).await
        }
    }

    let steam = Arc::new(Script::souls_fan().steam());
    let world = World::assemble(
        steam.clone(),
        Arc::new(FamilyShare(steam.clone())),
        steam.clone(),
        Some(steam),
        AdvisorConfig::default(),
    );

    let recent = world.advisor.recent_activity(player()).await.unwrap();

    assert_eq!(recent.games.len(), 1);
    assert_eq!(recent.games[0].name, "Borrowed Game");
    assert_eq!(recent.hours_last_2_weeks, 1.5);
}
