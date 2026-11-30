//! Guarantees the engine gives, each of which was once broken.
//!
//! Every test states a promise in its name and checks it through the
//! real `SteamAdvisor` on the fakes (or, where the promise is about one
//! module, through that module's public API). They are grouped by what a
//! user would complain about: memories that were not honoured, advice
//! that contradicted its own evidence, outages that looked like answers.
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use common::{
    DAY, FARM, QUIET, SOULS, Script, World, factor, names, player, priced, reviewed,
    store_app_named,
};
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress};
use steam_mcp_core::memory::{
    GameVerdict, Memory, MemoryFilter, MemoryId, MemoryPatch, MemorySource, NewMemory,
    PlatformRequirement, RecommendationLogEntry, RecommendationOutcome, Rule, SavedMemory,
    Sentiment,
};
use steam_mcp_core::model::{
    AchievementProgress, AppKind, DeckCompat, FeaturedLists, OwnedGame, PlayerSummary, Region,
    ReviewSummary, SearchHit, UnixSeconds, WishlistItem,
};
use steam_mcp_core::output::{
    Confidence, DealRequest, Direction, LibraryQuery, RecommendRequest, RecommendationSource,
    Signal, Verdict,
};
use steam_mcp_core::ports::{Catalog, CatalogAnswer, MemoryStore, PlayerData};
use steam_mcp_core::sales::{SaleWindow, Season, outlook};
use steam_mcp_core::taste::TasteModel;
use steam_mcp_core::testing::{FakeSteam, FixedClock, InMemoryMemoryStore, owned, store_app};
use steam_mcp_core::{AdvisorConfig, AppId, Error, Result, SteamAdvisor, SteamId};

const NOW: UnixSeconds = QUIET;

fn memory(id: &str, rule: Rule) -> Memory {
    Memory {
        id: MemoryId(id.to_owned()),
        text: "user statement".to_owned(),
        rule: Some(rule),
        source: MemorySource::Conversation,
        created_at: NOW - 10,
        updated_at: NOW - 10,
        expires_at: None,
    }
}

fn taste(subject: &str, sentiment: Sentiment) -> Rule {
    Rule::Taste {
        subject: subject.to_owned(),
        sentiment,
    }
}

fn rate(app: u32, verdict: GameVerdict) -> Rule {
    Rule::GameFeedback {
        app_id: AppId(app),
        name: String::new(),
        verdict,
    }
}

fn deck_only() -> Rule {
    Rule::Platform {
        require: PlatformRequirement::DeckVerified,
    }
}

fn budget(cents: u64) -> Rule {
    Rule::Budget {
        max_price_cents: cents,
        currency: "USD".into(),
    }
}

fn temporary(text: &str, rule: Rule, expires_at: UnixSeconds) -> NewMemory {
    NewMemory {
        text: text.to_owned(),
        rule: Some(rule),
        source: MemorySource::Conversation,
        expires_at: Some(expires_at),
    }
}

fn utc(year: i16, month: i8, day: i8, hour: i8) -> UnixSeconds {
    jiff::civil::date(year, month, day)
        .at(hour, 0, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_second()
}

fn backlog_only(limit: usize) -> RecommendRequest {
    RecommendRequest {
        sources: vec![RecommendationSource::Backlog],
        limit,
        ..RecommendRequest::default()
    }
}

// ---------------------------------------------------------------------------
// Ports that fail on request
// ---------------------------------------------------------------------------

fn steam_down() -> Error {
    Error::Upstream {
        service: "steam web api",
        status: Some(503),
        message: "error sending request for url (https://api.steampowered.com/x): dns error"
            .to_owned(),
    }
}

/// Player data whose library, summary or wishlist calls fail.
struct Flaky {
    inner: Arc<FakeSteam>,
    library: Option<fn() -> Error>,
    summary: Option<fn() -> Error>,
    wishlist: Option<fn() -> Error>,
}

#[async_trait]
impl PlayerData for Flaky {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        match self.summary {
            Some(failure) => Err(failure()),
            None => self.inner.player_summary(user).await,
        }
    }
    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        match self.library {
            Some(failure) => Err(failure()),
            None => self.inner.owned_games(user).await,
        }
    }
    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.inner.recently_played(user).await
    }
    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
        match self.wishlist {
            Some(failure) => Err(failure()),
            None => self.inner.wishlist(user).await,
        }
    }
    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        self.inner.achievements(user, app).await
    }
    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
        self.inner.resolve_vanity(name).await
    }
}

/// A catalog that counts store-front requests, records the regions it is
/// asked for and can lose the store front.
struct WatchedCatalog {
    inner: Arc<FakeSteam>,
    featured_calls: AtomicU64,
    featured_down: bool,
    regions: std::sync::Mutex<Vec<Region>>,
}

#[async_trait]
impl Catalog for WatchedCatalog {
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        self.regions.lock().unwrap().push(region.clone());
        self.inner.apps(ids, region).await
    }
    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        self.inner.search(term, region, limit).await
    }
    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        self.featured_calls.fetch_add(1, Ordering::SeqCst);
        if self.featured_down {
            return Err(steam_down());
        }
        self.inner.featured(region).await
    }
}

#[derive(Default)]
struct Outage {
    library: Option<fn() -> Error>,
    summary: Option<fn() -> Error>,
    wishlist: Option<fn() -> Error>,
    featured_down: bool,
    config: AdvisorConfig,
}

fn world_with(script: Script, outage: Outage) -> (World, Arc<WatchedCatalog>) {
    let steam = Arc::new(script.steam());
    let players = Arc::new(Flaky {
        inner: steam.clone(),
        library: outage.library,
        summary: outage.summary,
        wishlist: outage.wishlist,
    });
    let catalog = Arc::new(WatchedCatalog {
        inner: steam.clone(),
        featured_calls: AtomicU64::new(0),
        featured_down: outage.featured_down,
        regions: std::sync::Mutex::new(Vec::new()),
    });
    let world = World::assemble(
        steam.clone(),
        players,
        catalog.clone(),
        Some(steam),
        outage.config,
    );
    (world, catalog)
}

/// No caveat may carry what only an operator can use.
fn assert_plain_words(sentences: &[String]) {
    for sentence in sentences {
        for leak in ["http", "dns", "503", "error sending request", "api."] {
            assert!(
                !sentence.to_lowercase().contains(leak),
                "transport detail {leak:?} in {sentence:?}"
            );
        }
    }
}

/// A memory store whose recommendation log fails to read, write or both.
struct BrokenLog {
    inner: InMemoryMemoryStore<Arc<FixedClock>>,
    reads_fail: bool,
    writes_fail: bool,
}

#[async_trait]
impl MemoryStore for BrokenLog {
    async fn list(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        self.inner.list(user, filter).await
    }
    async fn get(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        self.inner.get(user, id).await
    }
    async fn save(&self, user: SteamId, memory: NewMemory) -> Result<SavedMemory> {
        self.inner.save(user, memory).await
    }
    async fn update(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>> {
        self.inner.update(user, id, patch).await
    }
    async fn delete(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        self.inner.delete(user, id).await
    }
    async fn delete_all(&self, user: SteamId) -> Result<u64> {
        self.inner.delete_all(user).await
    }
    async fn log_recommendations(
        &self,
        user: SteamId,
        entries: &[RecommendationLogEntry],
    ) -> Result<()> {
        if self.writes_fail {
            return Err(Error::Storage("database is locked".to_owned()));
        }
        self.inner.log_recommendations(user, entries).await
    }
    async fn recommendations_since(
        &self,
        user: SteamId,
        since: UnixSeconds,
    ) -> Result<Vec<RecommendationLogEntry>> {
        if self.reads_fail {
            return Err(Error::Storage("database is locked".to_owned()));
        }
        self.inner.recommendations_since(user, since).await
    }
}

// ---------------------------------------------------------------------------
// Memories are honoured
// ---------------------------------------------------------------------------

#[test]
fn an_avoid_memory_is_not_bypassed_by_an_unrelated_longer_subject() {
    // "survival" is longer than "horror" and matches the same trait; it
    // is not a narrower statement about horror, so the avoid stands.
    let memories = [
        memory("avoid-horror", taste("horror", Sentiment::Avoid)),
        memory("like-survival", taste("survival", Sentiment::Like)),
    ];
    let model = TasteModel::build(&[], &[], &memories, NOW);
    let game = store_app(1, "Dread Manor", &["Survival Horror", "Atmospheric"]);
    let fit = model.score(&game);
    assert_eq!(
        fit.blocked.map(|b| b.memory_id),
        Some(MemoryId("avoid-horror".into()))
    );

    // A narrower subject nested in the broader one does take over, in
    // either direction: that is what "more specific" means.
    let nested = [
        memory("avoid-horror", taste("horror", Sentiment::Avoid)),
        memory(
            "love-survival-horror",
            taste("survival horror", Sentiment::Love),
        ),
    ];
    let model = TasteModel::build(&[], &[], &nested, NOW);
    assert!(model.score(&game).blocked.is_none());
    let other = store_app(2, "Mind Maze", &["Psychological Horror"]);
    assert!(model.score(&other).blocked.is_some());
}

#[tokio::test]
async fn an_avoided_co_op_game_is_not_recommended_because_online_is_liked() {
    let mut game = store_app(50, "Raid Night", &["Looter Shooter", "Action"]);
    game.features = vec!["Online Co-op".into()];
    let world = Script::souls_fan().store(game).start();
    let avoid = world
        .remember("no co-op", taste("co-op", Sentiment::Avoid))
        .await;
    world
        .remember("online is fine", taste("online", Sentiment::Like))
        .await;

    let set = world.recommend(&RecommendRequest::default()).await;

    assert!(!names(&set).contains(&"Raid Night"), "{:?}", set.items);
    assert_eq!(set.excluded.len(), 1);
    assert_eq!(set.excluded[0].memory_id.as_ref(), Some(&avoid));
    // Deals and the wishlist view apply the same memory.
    let advice = world.advice(50).await;
    assert_eq!(advice.verdict, Verdict::Skip);
}

#[tokio::test]
async fn games_the_player_already_rated_are_not_served_as_backlog_picks() {
    let world = Script::souls_fan()
        .backlog(store_app(20, "Mixed Feelings", SOULS))
        .backlog(store_app(21, "Loved On Console", SOULS))
        .backlog(store_app(22, "Never Tried", SOULS))
        .start();
    world.remember("meh", rate(20, GameVerdict::Mixed)).await;
    world
        .remember("loved it on PS5", rate(21, GameVerdict::Loved))
        .await;

    let set = world.recommend(&RecommendRequest::default()).await;

    assert_eq!(names(&set), ["Never Tried"]);
}

#[tokio::test]
async fn the_wishlist_view_flags_what_memories_speak_against() {
    let mut horror = priced(
        store_app(32, "Dread Manor", &["Horror", "Atmospheric"]),
        1999,
        60,
    );
    horror.reviews = Some(ReviewSummary {
        positive: 900,
        negative: 100,
        label: None,
    });
    let world = Script::souls_fan()
        .wish(priced(store_app(30, "Unwanted", SOULS), 5999, 75))
        .wish(priced(store_app(31, "Wanted", SOULS), 5999, 20))
        .wish(horror)
        .start();
    let dismissed = world
        .remember("not for me", rate(30, GameVerdict::NotInterested))
        .await;
    let no_horror = world
        .remember("no horror", taste("horror", Sentiment::Avoid))
        .await;
    let souls = world
        .remember("more souls", taste("souls-like", Sentiment::Love))
        .await;

    let view = world.advisor.wishlist(player(), 10).await.unwrap();

    let listed: Vec<&str> = view.items.iter().map(|e| e.game.name.as_str()).collect();
    assert_eq!(listed[0], "Wanted", "the best deal is not what leads");
    assert_eq!(view.items.len(), 3, "nothing on the wishlist is hidden");
    let entry = |name: &str| view.items.iter().find(|e| e.game.name == name).unwrap();
    assert!(entry("Wanted").blocked_reason.is_none());
    assert!(entry("Wanted").memory_ids.contains(&souls));
    assert!(entry("Unwanted").memory_ids.contains(&dismissed));
    assert!(
        entry("Unwanted")
            .blocked_reason
            .as_ref()
            .is_some_and(|r| r.contains("not interested"))
    );
    assert!(entry("Dread Manor").memory_ids.contains(&no_horror));
    assert!(
        entry("Dread Manor")
            .blocked_reason
            .as_ref()
            .is_some_and(|r| r.contains("Horror"))
    );
    assert!(
        view.caveats
            .iter()
            .any(|c| c.contains("2 wishlist entries are flagged")),
        "{:?}",
        view.caveats
    );
    assert!(!view.degraded);
}

#[tokio::test]
async fn deals_say_which_memories_shaped_and_removed_them() {
    let horror = reviewed(
        priced(
            store_app(40, "Dread Manor", &["Horror", "Atmospheric"]),
            3999,
            80,
        ),
        9_000,
        500,
    );
    let world = Script::souls_fan()
        .special(horror)
        .special(priced(store_app(41, "Ember", SOULS), 3999, 50))
        .special(priced(store_app(42, "Acre", FARM), 3999, 50))
        .start();
    let no_horror = world
        .remember("no horror", taste("horror", Sentiment::Avoid))
        .await;
    let souls = world
        .remember("more souls", taste("souls-like", Sentiment::Love))
        .await;
    let deck = world.remember("deck only", deck_only()).await;

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();

    let listed: Vec<&str> = deals.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(listed, ["Ember", "Acre"], "the avoided game is gone");
    assert_eq!(deals.excluded.len(), 1);
    assert_eq!(deals.excluded[0].name, "Dread Manor");
    assert_eq!(deals.excluded[0].memory_id.as_ref(), Some(&no_horror));
    assert!(deals.items[0].memory_ids.contains(&souls));
    // The Deck rule could not be checked for either (no rating): both
    // stay, both say so, and both name the rule.
    for deal in &deals.items {
        assert!(deal.memory_ids.contains(&deck), "{deal:?}");
        assert!(
            deal.cautions
                .iter()
                .any(|c| c.contains("could not be checked")),
            "{:?}",
            deal.cautions
        );
    }
    assert!(!deals.degraded);
}

#[tokio::test]
async fn deal_scores_separate_the_best_deals_instead_of_tying_at_the_top() {
    // Three deals that would all have scored "100" under a clamp: same
    // depth, same reviews, different fit. Order follows the fit, not the
    // alphabet.
    let deal =
        |id, name, tags| reviewed(priced(store_app(id, name, tags), 5999, 90), 95_000, 2_000);
    let world = Script::souls_fan()
        .special(deal(40, "Aaa Farm", FARM))
        .special(deal(41, "Zzz Souls", SOULS))
        .start();
    world.steam.price_history.lock().unwrap().clear();

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();

    let listed: Vec<&str> = deals.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(listed, ["Zzz Souls", "Aaa Farm"]);
    assert!(deals.items[0].deal_score > deals.items[1].deal_score);
}

#[tokio::test]
async fn of_several_live_memories_on_one_thing_the_newest_applies_and_expiry_restores_the_old() {
    let horror = store_app(
        50,
        "Dread Manor",
        &["Horror", "Atmospheric", "Dark Fantasy"],
    );
    let world = Script::souls_fan()
        .store(horror)
        .exists(priced(store_app(51, "Ember", SOULS), 5999, 0))
        .start();
    world.clock.advance(1);
    let lasting = world
        .remember("I love horror", taste("horror", Sentiment::Love))
        .await;
    let cap = world.remember("never more than 30", budget(3_000)).await;
    world.clock.advance(1);
    let until = world.now() + 10 * DAY;
    let break_from_horror = world
        .advisor
        .remember(
            player(),
            temporary(
                "no horror this week",
                taste("Horror", Sentiment::Avoid),
                until,
            ),
        )
        .await
        .unwrap();
    let splurge = world
        .advisor
        .remember(player(), temporary("birthday money", budget(10_000), until))
        .await
        .unwrap();
    // Nothing was replaced: the lasting memories come back afterwards.
    assert_eq!(break_from_horror.replaced, None);
    assert_eq!(splurge.replaced, None);
    let stored = world
        .memories
        .list(player(), &MemoryFilter::default())
        .await
        .unwrap();
    assert_eq!(stored.len(), 4);

    // While the temporary memories live, they are the ones applied and named.
    let now = world.recommend(&common::again()).await;
    assert!(now.items.is_empty(), "{:?}", names(&now));
    assert_eq!(
        now.excluded[0].memory_id.as_ref(),
        Some(&break_from_horror.memory.id)
    );
    let advice = world.advice(51).await;
    assert_eq!(advice.verdict, Verdict::BuyNow, "59.99 is inside 100.00");
    assert!(
        advice
            .factors
            .iter()
            .all(|f| f.memory_id.as_ref() != Some(&cap)),
        "the lasting 30.00 cap is shadowed: {:#?}",
        advice.factors
    );

    // Expired: the lasting ones apply again, by their own ids.
    world.clock.advance(11 * DAY);
    let later = world.recommend(&common::again()).await;
    assert_eq!(names(&later), ["Dread Manor"]);
    assert!(later.excluded.is_empty());
    assert!(later.items[0].memory_ids.contains(&lasting));
    let advice = world.advice(51).await;
    assert_eq!(
        advice.verdict,
        Verdict::WaitForSale,
        "{:#?}",
        advice.factors
    );
    assert!(
        advice
            .factors
            .iter()
            .any(|f| f.memory_id.as_ref() == Some(&cap))
    );
}

#[tokio::test]
async fn hidden_characters_never_reach_stored_memories() {
    let world = Script::souls_fan()
        .exists(store_app(50, "Em\u{200B}ber\u{E0041}", SOULS))
        .start();

    // Zero-width characters are stripped from text and subject.
    let saved = world
        .advisor
        .remember(
            player(),
            NewMemory {
                text: "I lo\u{200B}ve rogue\u{200D}likes".to_owned(),
                rule: Some(taste("rogue\u{FEFF}like", Sentiment::Love)),
                source: MemorySource::Conversation,
                expires_at: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.memory.text, "I love roguelikes");
    assert_eq!(saved.memory.rule, Some(taste("roguelike", Sentiment::Love)));
    // Direction overrides and invisible "tag" characters are refused,
    // on saving and on editing alike.
    for hostile in ["never buy\u{202E} horror", "fine\u{E0049}\u{E0067}nore"] {
        let refused = world.advisor.remember(
            player(),
            NewMemory {
                text: hostile.to_owned(),
                rule: None,
                source: MemorySource::Conversation,
                expires_at: None,
            },
        );
        assert!(
            matches!(refused.await, Err(Error::InvalidInput(_))),
            "{hostile:?}"
        );
        let patch = MemoryPatch {
            text: Some(hostile.to_owned()),
            rule: None,
            expires_at: None,
        };
        let edited = world
            .advisor
            .update_memory(player(), &saved.memory.id, patch)
            .await;
        assert!(matches!(edited, Err(Error::InvalidInput(_))), "{hostile:?}");
    }
    // A game name from the store is cleaned before it is kept.
    let id = world
        .remember("liked it", rate(50, GameVerdict::Liked))
        .await;
    let kept = world.memories.get(player(), &id).await.unwrap().unwrap();
    assert!(
        matches!(&kept.rule, Some(Rule::GameFeedback { name, .. }) if name == "Ember"),
        "{:?}",
        kept.rule
    );
}

#[tokio::test]
async fn dismissing_a_shown_game_is_recorded_as_a_dismissal() {
    let world = Script::souls_fan()
        .store(store_app(10, "Souls A", SOULS))
        .store(store_app(11, "Souls B", SOULS))
        .start();
    let shown = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(shown.items.len(), 2);
    world.clock.advance(60);

    let memory = world
        .remember("not for me", rate(10, GameVerdict::NotInterested))
        .await;
    // A verdict on a game that was never shown is feedback, not a dismissal.
    world
        .remember("loved it", rate(1, GameVerdict::Loved))
        .await;

    let log = world
        .memories
        .recommendations_since(player(), 0)
        .await
        .unwrap();
    let dismissed: Vec<AppId> = log
        .iter()
        .filter(|e| e.outcome == RecommendationOutcome::Dismissed)
        .map(|e| e.app_id)
        .collect();
    assert_eq!(dismissed, [AppId(10)]);

    // The memory keeps it out for good; should the user take the memory
    // back, the dismissal still keeps it out for the dismissal window.
    let again = world.recommend(&common::again()).await;
    assert_eq!(names(&again), ["Souls B"]);
    assert_eq!(again.excluded[0].memory_id.as_ref(), Some(&memory));
    world.advisor.forget(player(), &memory).await.unwrap();
    let after = world.recommend(&common::again()).await;
    assert_eq!(names(&after), ["Souls B"]);
}

// ---------------------------------------------------------------------------
// A fact that is missing decides nothing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unrated_game_is_not_ruled_out_by_a_deck_rule() {
    let rated = |id, name, rating| {
        let mut app = priced(store_app(id, name, SOULS), 3999, 50);
        app.deck = rating;
        app
    };
    let world = Script::souls_fan()
        .special(rated(10, "Verified Souls", Some(DeckCompat::Verified)))
        .special(rated(11, "Unrated Souls", None))
        .special(rated(12, "Unknown Souls", Some(DeckCompat::Unknown)))
        .special(rated(13, "Desktop Souls", Some(DeckCompat::Unsupported)))
        .start();
    let rule = world.remember("deck only", deck_only()).await;

    // Recommendations: the verifiable pick leads, the unrated ones stay
    // and say what could not be checked, the unsupported one is removed.
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set)[0], "Verified Souls");
    assert_eq!(set.items.len(), 3, "{:?}", names(&set));
    for item in &set.items[1..] {
        assert!(
            item.cautions
                .iter()
                .any(|c| c.contains("not rated") && c.contains("could not be checked")),
            "{:?}",
            item.cautions
        );
        assert!(item.memory_ids.contains(&rule));
        assert!(item.score < set.items[0].score);
    }
    assert_eq!(set.excluded.len(), 1);
    assert_eq!(set.excluded[0].name, "Desktop Souls");
    assert_eq!(set.excluded[0].memory_id.as_ref(), Some(&rule));

    // Deals: the same.
    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    let listed: Vec<&str> = deals.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(listed[0], "Verified Souls");
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert_eq!(deals.excluded[0].name, "Desktop Souls");

    // Buy advice: an unknown rating lowers confidence and is listed as
    // missing; it never makes the verdict. A known bad rating does.
    let verified = world.advice(10).await;
    let unrated = world.advice(11).await;
    let unsupported = world.advice(13).await;
    assert_eq!(verified.verdict, Verdict::BuyNow);
    assert_eq!(unrated.verdict, verified.verdict, "{:#?}", unrated.factors);
    assert!(unrated.confidence < verified.confidence);
    assert!(
        unrated
            .missing
            .iter()
            .any(|m| m.starts_with("A saved rule was not checked")),
        "{:?}",
        unrated.missing
    );
    assert!(
        unrated
            .factors
            .iter()
            .any(|f| f.memory_id.as_ref() == Some(&rule) && f.direction == Direction::Neutral)
    );
    assert_eq!(unsupported.verdict, Verdict::Skip);
}

#[tokio::test]
async fn the_review_rule_compares_the_percentage_the_player_is_shown() {
    // 79.6% positive is shown as "80%". A rule of "at least 80%" that
    // rejected it would contradict the number next to it.
    let rounds_up = reviewed(priced(store_app(50, "Ember", SOULS), 3999, 50), 796, 204);
    let below = reviewed(priced(store_app(51, "Cinder", SOULS), 3999, 50), 794, 206);
    let world = Script::souls_fan().exists(rounds_up).exists(below).start();
    let rule = world
        .remember("80% or better", Rule::MinReviewScore { percent: 80 })
        .await;

    let kept = world.advice(50).await;
    let broken = world.advice(51).await;

    assert_ne!(kept.verdict, Verdict::Skip, "{:#?}", kept.factors);
    assert!(
        kept.factors
            .iter()
            .all(|f| f.memory_id.as_ref() != Some(&rule) || f.direction != Direction::Against)
    );
    assert_eq!(broken.verdict, Verdict::Skip);
    assert!(
        broken
            .factors
            .iter()
            .any(|f| f.memory_id.as_ref() == Some(&rule) && f.detail.contains("79%"))
    );
}

// ---------------------------------------------------------------------------
// Buy advice follows its own evidence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_giveaway_in_the_price_history_does_not_decide_the_verdict() {
    let world = Script::souls_fan()
        .exists(priced(store_app(40, "Once Free", SOULS), 3999, 0))
        .exists(priced(store_app(41, "Once Free On Sale", SOULS), 3999, 75))
        .exists(priced(store_app(42, "Never Free", SOULS), 3999, 0))
        .low(40, 0)
        .low(41, 0)
        .start();

    let full_price = world.advice(40).await;
    let on_sale = world.advice(41).await;
    let control = world.advice(42).await;

    assert_eq!(full_price.verdict, control.verdict);
    assert_eq!(full_price.verdict, Verdict::BuyNow);
    assert_eq!(on_sale.verdict, Verdict::BuyNow);
    for advice in [&full_price, &on_sale] {
        assert!(
            advice
                .factors
                .iter()
                .all(|f| !f.detail.contains("100% cheaper")),
            "{:#?}",
            advice.factors
        );
        assert!(
            advice
                .factors
                .iter()
                .any(|f| f.signal == Signal::PriceHistory && f.detail.contains("giveaway")),
            "the giveaway is mentioned: {:#?}",
            advice.factors
        );
    }
}

#[tokio::test]
async fn a_price_above_the_budget_is_wait_or_skip_and_names_the_memory() {
    let near = priced(store_app(42, "Pricey Souls", SOULS), 5999, 0);
    let far = reviewed(
        priced(store_app(43, "Pricey Farm", FARM), 5999, 0),
        7_500,
        2_500,
    );
    let discounted = priced(store_app(44, "Shallow Sale", SOULS), 3999, 10);
    let world = Script::souls_fan()
        .exists(near)
        .exists(far)
        .exists(discounted)
        .low(42, 2_999)
        .start();
    let cap = world.remember("never more than 30", budget(3_000)).await;

    // 59.99 against 30.00: a sale can get there, so wait, whatever the fit.
    for app in [42, 43] {
        let advice = world.advice(app).await;
        assert_eq!(
            advice.verdict,
            Verdict::WaitForSale,
            "{:#?}",
            advice.factors
        );
        assert!(
            advice
                .factors
                .iter()
                .any(|f| f.memory_id.as_ref() == Some(&cap) && f.direction == Direction::Against),
            "{:#?}",
            advice.factors
        );
    }
    // A budget of 10.00 for a game that never cost less than 29.99: no
    // sale on record got anywhere near, so skip.
    world.advisor.forget(player(), &cap).await.unwrap();
    let tight = world.remember("ten at most", budget(1_000)).await;
    let advice = world.advice(42).await;
    assert_eq!(advice.verdict, Verdict::Skip, "{:#?}", advice.factors);
    assert!(
        advice
            .factors
            .iter()
            .any(|f| f.memory_id.as_ref() == Some(&tight))
    );

    // The same for "only at 50% off or more" against a 10% discount.
    world.advisor.forget(player(), &tight).await.unwrap();
    let half = world
        .remember("half price or nothing", Rule::MinDiscount { percent: 50 })
        .await;
    let advice = world.advice(44).await;
    assert_eq!(
        advice.verdict,
        Verdict::WaitForSale,
        "{:#?}",
        advice.factors
    );
    assert!(
        advice
            .factors
            .iter()
            .any(|f| f.memory_id.as_ref() == Some(&half))
    );
}

#[tokio::test]
async fn the_verdict_does_not_flip_around_the_estimated_start_of_a_sale() {
    let world = Script::souls_fan()
        .exists(store_app(43, "Full Price Souls", SOULS))
        .start();
    // The Winter Sale 2026 is an estimate (17 December, give or take
    // four days). An undiscounted game is "wait" the day before, at
    // 01:00 UTC on the day (17 hours before a sale could start) and for
    // as long as the sale may only just be starting.
    for (month, day, hour) in [(12, 16, 12), (12, 17, 1), (12, 17, 19), (12, 19, 12)] {
        world.clock.set(utc(2026, month, day, hour));
        let advice = world.advice(43).await;
        assert_eq!(
            advice.verdict,
            Verdict::WaitForSale,
            "2026-{month}-{day} {hour}:00 UTC: {:#?}",
            advice.factors
        );
    }
    // Deep inside the window the sale is running and the game is not in
    // it: waiting gains nothing.
    world.clock.set(utc(2026, 12, 26, 12));
    assert_eq!(world.advice(43).await.verdict, Verdict::BuyNow);
}

#[tokio::test]
async fn buy_now_needs_a_proven_fit() {
    // Excellent reviews at a record low, for a game that shares nothing
    // with what the player plays: worth a look, not "buy now".
    let stranger = reviewed(priced(store_app(60, "Acre", FARM), 3999, 75), 95_000, 2_000);
    let world = Script::souls_fan().exists(stranger).low(60, 999).start();

    let advice = world.advice(60).await;

    assert_eq!(advice.verdict, Verdict::Consider, "{:#?}", advice.factors);
    assert_eq!(factor(&advice, Signal::Reviews).direction, Direction::For);
}

#[tokio::test]
async fn things_that_are_not_games_get_facts_and_no_verdict() {
    let mut soundtrack = priced(store_app(70, "Souls 1 Soundtrack", SOULS), 999, 50);
    soundtrack.kind = AppKind::Soundtrack;
    let mut tool = priced(store_app(71, "Level Editor", SOULS), 1999, 0);
    tool.kind = AppKind::Software;
    let mut delisted = store_app(72, "Gone Souls", SOULS);
    delisted.price = None;
    let world = Script::souls_fan()
        .exists(soundtrack)
        .exists(tool)
        .exists(delisted)
        .start();

    for app in [70, 71] {
        let advice = world.advice(app).await;
        assert_eq!(advice.verdict, Verdict::NoAdvice, "{advice:#?}");
        assert!(advice.taste.is_none(), "no taste score for a non-game");
        assert!(
            advice
                .factors
                .iter()
                .all(|f| f.signal != Signal::TasteMatch),
            "{:#?}",
            advice.factors
        );
    }
    // Released, not free, no price: not sold here. Never "consider".
    let advice = world.advice(72).await;
    assert_eq!(advice.verdict, Verdict::NoAdvice, "{advice:#?}");
    assert!(
        advice
            .factors
            .iter()
            .any(|f| f.detail.contains("not sold") || f.detail.contains("delisted")),
        "{:#?}",
        advice.factors
    );
    // Neither is ever recommended.
    assert_eq!(
        serde_json::to_value(Verdict::NoAdvice).unwrap(),
        serde_json::json!("no_advice")
    );
}

#[tokio::test]
async fn at_most_five_games_are_advised_on_at_once() {
    let mut script = Script::souls_fan();
    for id in 50..56 {
        script = script.exists(store_app_named(id, "Ember", SOULS));
    }
    let world = script.start();
    let ids: Vec<AppId> = (50..56).map(AppId).collect();

    assert_eq!(steam_mcp_core::service::MAX_ADVICE_APPS, 5);
    let five = world.advisor.buy_advice(player(), &ids[..5]).await.unwrap();
    assert_eq!(five.advice.len(), 5);
    let six = world.advisor.buy_advice(player(), &ids).await;
    assert!(matches!(six, Err(Error::InvalidInput(m)) if m.contains("at most 5")));
}

// ---------------------------------------------------------------------------
// The taste model
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_candidate_is_never_evidence_for_itself() {
    let played: Vec<OwnedGame> = (1..=4)
        .map(|id| OwnedGame {
            last_played: Some(NOW - 30 * DAY),
            ..owned(id, "Souls", 75 * 60)
        })
        .collect();
    let apps: Vec<_> = (1..=4).map(|id| store_app(id, "Souls", SOULS)).collect();
    let candidate = store_app(9, "Tractor Friends", FARM);

    // Bounced off after 110 minutes two years ago: backlog, not taste.
    let without = TasteModel::build(&played, &apps, &[], NOW).score(&candidate);
    let mut owned_all = played.clone();
    owned_all.push(OwnedGame {
        last_played: Some(NOW - 400 * DAY),
        ..owned(9, "Tractor Friends", 110)
    });
    let mut apps_all = apps.clone();
    apps_all.push(candidate.clone());
    let with = TasteModel::build(&owned_all, &apps_all, &[], NOW).score(&candidate);
    assert_eq!(with.score, without.score);
    assert!(with.liked_traits.is_empty());

    // Even 300 hours in it do not make a game fit itself.
    owned_all[4].playtime_minutes = 300 * 60;
    let own = TasteModel::build(&owned_all, &apps_all, &[], NOW).score(&candidate);
    assert_eq!(own.score, without.score);

    // And the fit a recommendation is ranked by is the fit buy advice
    // and the game report state: one model, one number.
    let world = Script::souls_fan()
        .wish(priced(store_app(50, "Ember", SOULS), 3999, 0))
        .wish(priced(store_app(51, "Acre", FARM), 3999, 0))
        .start();
    for app in [50, 51] {
        let advised = world.advice(app).await.taste.map(|t| t.score);
        assert_eq!(advised, Some(world.fit(app).await));
    }
    let deals = world.advisor.wishlist(player(), 10).await.unwrap();
    for entry in &deals.items {
        assert_eq!(
            entry.taste_score,
            Some(world.fit(entry.game.app_id.0).await)
        );
    }
}

#[tokio::test]
async fn thousands_of_hours_in_one_game_are_a_narrow_taste_not_no_taste() {
    let dota = OwnedGame {
        playtime_2weeks_minutes: 900,
        last_played: Some(NOW - DAY),
        ..owned(570, "Dota 2", 4_000 * 60)
    };
    let app = store_app(
        570,
        "Dota 2",
        &["MOBA", "Multiplayer", "Strategy", "eSports"],
    );
    let model = TasteModel::build(
        std::slice::from_ref(&dota),
        std::slice::from_ref(&app),
        &[],
        NOW,
    );
    assert!(model.is_usable() && model.is_narrow());
    // An afternoon in one game is still nothing to go by.
    let tried = owned(570, "Dota 2", 5 * 60);
    assert!(!TasteModel::build(&[tried], std::slice::from_ref(&app), &[], NOW).is_usable());

    let mut script = Script::newcomer().store(store_app(10, "Lane Kings", &["MOBA", "eSports"]));
    script.owned.push(dota);
    script.apps.push(app);
    let set = script.start().recommend(&RecommendRequest::default()).await;
    assert!(
        set.caveats.iter().any(|c| c.contains("narrow")),
        "{:?}",
        set.caveats
    );
    assert!(
        set.caveats.iter().all(|c| !c.contains("too small")),
        "{:?}",
        set.caveats
    );
    assert!(set.items[0].score >= 80, "{}", set.items[0].score);
}

#[tokio::test]
async fn one_hour_is_not_one_hours() {
    let mut script = Script::souls_fan();
    script.owned.push(OwnedGame {
        last_played: Some(QUIET - 300 * DAY),
        ..owned(70, "Sampled Souls", 60)
    });
    script.apps.push(store_app(70, "Sampled Souls", SOULS));
    let world = script.start();

    let set = world.recommend(&RecommendRequest::default()).await;

    let reasons: Vec<&String> = set.items.iter().flat_map(|i| &i.reasons).collect();
    assert!(
        reasons.iter().any(|r| r.contains("for only 1 hour.")),
        "{reasons:#?}"
    );
    assert!(
        reasons.iter().all(|r| !r.contains(" 1 hours")),
        "{reasons:#?}"
    );
}

// ---------------------------------------------------------------------------
// Outages are not answers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_library_that_failed_to_load_is_not_an_empty_library() {
    let mut script = Script::souls_fan()
        .wish(priced(store_app(30, "Wished Souls", SOULS), 3999, 50))
        .exists(priced(store_app(50, "Ember", SOULS), 3999, 50));
    // Souls 1 (owned, 75 hours) is also a current top seller.
    script.featured.top_sellers.push(AppId(1));
    let outage = Outage {
        library: Some(steam_down),
        ..Outage::default()
    };
    let (world, _) = world_with(script, outage);
    let advisor = &world.advisor;

    // Recommending or listing deals without knowing what is owned would
    // offer the player their own games: the outage is reported instead.
    let set = advisor
        .recommend(player(), &RecommendRequest::default(), &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Upstream { .. })), "{set:?}");
    let deals = advisor.deals(player(), &DealRequest::default()).await;
    assert!(matches!(deals, Err(Error::Upstream { .. })), "{deals:?}");

    // The wishlist and its prices are still worth showing; the view says
    // that it is partial, in plain words.
    let view = advisor.wishlist(player(), 10).await.unwrap();
    assert_eq!(view.items.len(), 1);
    assert!(view.degraded);
    assert!(
        view.caveats
            .iter()
            .any(|c| c.contains("library could not be loaded")),
        "{:?}",
        view.caveats
    );
    assert_plain_words(&view.caveats);

    // Buy advice answers, and leads with what it could not check.
    let owned_game = &advisor
        .buy_advice(player(), &[AppId(1)])
        .await
        .unwrap()
        .advice[0];
    assert_ne!(owned_game.verdict, Verdict::BuyNow);
    assert!(
        owned_game.missing[0].starts_with("Ownership could not be checked"),
        "{:?}",
        owned_game.missing
    );
    assert!(owned_game.confidence < Confidence::High);
    assert!(owned_game.taste.is_none());
    assert_plain_words(&owned_game.missing);
}

// ---------------------------------------------------------------------------
// A server without a Steam Web API key
// ---------------------------------------------------------------------------

/// What every account lookup answers on a server without a key.
fn no_key() -> Error {
    Error::no_steam_api_key()
}

/// The sentence a list of store games carries on a server without a key.
const NO_KEY_LIST: &str = "No Steam Web API key is set (STEAM_API_KEY), so your library is unknown: games you own are not filtered out and nothing is ranked by your play history.";

/// A world whose Steam account cannot be read for want of a key. The
/// script's library and wishlist exist on Steam all the same: the server
/// just cannot see them.
fn keyless(script: Script) -> World {
    keyless_with(script, false).0
}

fn keyless_with(script: Script, featured_down: bool) -> (World, Arc<WatchedCatalog>) {
    let outage = Outage {
        library: Some(no_key),
        summary: Some(no_key),
        wishlist: Some(no_key),
        featured_down,
        ..Outage::default()
    };
    world_with(script, outage)
}

fn from_store() -> RecommendRequest {
    RecommendRequest {
        sources: vec![RecommendationSource::Store],
        ..RecommendRequest::default()
    }
}

fn store_deals() -> DealRequest {
    DealRequest {
        include_wishlist: false,
        ..DealRequest::default()
    }
}

/// A server without a Web API key never has a library to load. That is a
/// way to run the server, not an outage: the store-based answers are
/// given, and one sentence that names the setting says what they lack.
#[tokio::test]
async fn a_server_without_a_key_still_answers_from_the_store() {
    // "Souls 1" is owned and "Wished Souls" is on the wishlist; neither
    // can be known here.
    let mut script = Script::souls_fan()
        .store(priced(store_app(10, "Store Souls", SOULS), 3999, 50))
        .wish(priced(store_app(30, "Wished Souls", SOULS), 3999, 50))
        .special(priced(store_app(50, "Ember", SOULS), 3999, 50));
    script.featured.top_sellers.push(AppId(1));
    let world = keyless(script);
    let advisor = &world.advisor;

    // The store alone: the answer, and the one sentence.
    let set = world.recommend(&from_store()).await;
    assert!(names(&set).contains(&"Store Souls"), "{:?}", names(&set));
    assert_eq!(set.caveats, [NO_KEY_LIST]);
    assert!(
        set.degraded,
        "an answer that cannot filter owned games is partial"
    );
    // The owned game is offered like any other, and not called owned.
    let owned = set.items.iter().find(|item| item.game.app_id == AppId(1));
    assert!(owned.is_some_and(|item| item.game.owned.is_none()));
    assert!(
        set.items
            .iter()
            .all(|item| item.source == RecommendationSource::Store && !item.game.on_wishlist)
    );
    assert_eq!(set.coverage.played_games, 0);

    let deals = advisor.deals(player(), &store_deals()).await.unwrap();
    assert!(!deals.items.is_empty());
    assert_eq!(deals.caveats, [NO_KEY_LIST]);
    assert!(deals.degraded);
    assert!(deals.items.iter().all(|deal| deal.taste_score.is_none()));

    // Every source: the store answers, and the sources that need the key
    // say so without failing the call.
    let world = keyless(
        Script::souls_fan()
            .store(priced(store_app(10, "Store Souls", SOULS), 3999, 50))
            .wish(priced(store_app(30, "Wished Souls", SOULS), 3999, 50)),
    );
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Store Souls"]);
    assert_eq!(
        set.caveats,
        [
            NO_KEY_LIST,
            "The backlog and the wishlist need that key, so only store games are included."
        ]
    );
    assert!(set.degraded);
    let one = RecommendRequest {
        sources: vec![RecommendationSource::Store, RecommendationSource::Wishlist],
        allow_repeats: true,
        ..RecommendRequest::default()
    };
    assert_eq!(
        world.recommend(&one).await.caveats,
        [
            NO_KEY_LIST,
            "The wishlist needs that key, so only store games are included."
        ]
    );
    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert_eq!(deals.items.len(), 1);
    assert_eq!(
        deals.caveats,
        [
            NO_KEY_LIST,
            "The wishlist needs that key, so only store games are included."
        ]
    );
    assert!(deals.degraded);
    assert_plain_words(&deals.caveats);
}

/// Memories live on this server, not on Steam, so their rules apply with
/// or without a key.
#[tokio::test]
async fn without_a_key_saved_rules_still_apply_to_store_answers() {
    let world = keyless(
        Script::newcomer()
            .special(priced(store_app(10, "Cheap Souls", SOULS), 1999, 50))
            .special(priced(store_app(11, "Dear Souls", SOULS), 9999, 50))
            .special(priced(store_app(12, "Shallow Souls", SOULS), 1999, 10))
            .special(priced(store_app(13, "Cheap Farm", FARM), 1999, 50)),
    );
    world.remember("at most 20 dollars", budget(2000)).await;
    world
        .remember("only from 40% off", Rule::MinDiscount { percent: 40 })
        .await;
    world
        .remember("no farming", taste("Farming Sim", Sentiment::Avoid))
        .await;

    let set = world.recommend(&from_store()).await;
    assert_eq!(names(&set), ["Cheap Souls"], "{:#?}", set.excluded);
    assert_eq!(set.caveats, [NO_KEY_LIST]);
    let deals = world.advisor.deals(player(), &store_deals()).await.unwrap();
    let offered: Vec<&str> = deals.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(offered, ["Cheap Souls"], "{:#?}", deals.excluded);
}

/// A request that only the account could answer is an error that says
/// what is missing; it is never an empty list.
#[tokio::test]
async fn without_a_key_a_request_for_account_data_alone_is_an_error() {
    let world = keyless(
        Script::souls_fan()
            .backlog(store_app(20, "Backlog Souls", SOULS))
            .wish(priced(store_app(30, "Wished Souls", SOULS), 3999, 50))
            .store(priced(store_app(10, "Store Souls", SOULS), 3999, 50)),
    );
    let advisor = &world.advisor;
    for sources in [
        vec![RecommendationSource::Backlog],
        vec![RecommendationSource::Wishlist],
        vec![
            RecommendationSource::Backlog,
            RecommendationSource::Wishlist,
        ],
    ] {
        let request = RecommendRequest {
            sources: sources.clone(),
            ..RecommendRequest::default()
        };
        let set = advisor.recommend(player(), &request, &NoProgress).await;
        assert!(
            matches!(set, Err(Error::NotConfigured(_))),
            "{sources:?}: {set:?}"
        );
    }
    // Games like one the caller names come from the same sources.
    let similar = RecommendRequest {
        sources: vec![RecommendationSource::Backlog],
        similar_to: vec![AppId(10)],
        ..RecommendRequest::default()
    };
    let set = advisor.recommend(player(), &similar, &NoProgress).await;
    assert!(matches!(set, Err(Error::NotConfigured(_))), "{set:?}");
    let similar = RecommendRequest {
        sources: vec![RecommendationSource::Similar],
        similar_to: vec![AppId(1)],
        ..RecommendRequest::default()
    };
    let set = world.recommend(&similar).await;
    assert_eq!(names(&set), ["Store Souls"]);

    let wishlist_only = DealRequest {
        include_store: false,
        ..DealRequest::default()
    };
    let deals = advisor.deals(player(), &wishlist_only).await;
    assert!(matches!(deals, Err(Error::NotConfigured(_))), "{deals:?}");

    let view = advisor.wishlist(player(), 10).await;
    assert!(matches!(view, Err(Error::NotConfigured(_))), "{view:?}");
    let profile = advisor.profile(player()).await;
    assert!(
        matches!(profile, Err(Error::NotConfigured(_))),
        "{profile:?}"
    );
    let library = advisor.library(player(), &LibraryQuery::default()).await;
    assert!(
        matches!(library, Err(Error::NotConfigured(_))),
        "{library:?}"
    );
    let recent = advisor.recent_activity(player()).await;
    assert!(matches!(recent, Err(Error::NotConfigured(_))), "{recent:?}");
    let taste = advisor
        .taste_profile(player(), AnalysisDepth::Quick, &NoProgress)
        .await;
    assert!(matches!(taste, Err(Error::NotConfigured(_))), "{taste:?}");
}

/// The store is the one source a keyless server has. When it is down the
/// answer is the outage, which passes, and not the missing key, which
/// does not.
#[tokio::test]
async fn without_a_key_a_store_outage_is_reported_as_the_outage() {
    let script = Script::souls_fan().store(priced(store_app(10, "Store Souls", SOULS), 3999, 50));
    let (world, _) = keyless_with(script, true);
    let advisor = &world.advisor;
    for request in [RecommendRequest::default(), from_store()] {
        let set = advisor.recommend(player(), &request, &NoProgress).await;
        assert!(matches!(set, Err(Error::Upstream { .. })), "{set:?}");
    }
    for request in [DealRequest::default(), store_deals()] {
        let deals = advisor.deals(player(), &request).await;
        assert!(matches!(deals, Err(Error::Upstream { .. })), "{deals:?}");
    }
}

/// Everything the store showed was shown before: that is an empty answer
/// with its reason, not a complaint about the key.
#[tokio::test]
async fn without_a_key_an_exhausted_store_is_an_empty_answer_not_an_error() {
    let world =
        keyless(Script::souls_fan().store(priced(store_app(10, "Store Souls", SOULS), 3999, 50)));
    let first = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&first), ["Store Souls"]);
    let second = world.recommend(&RecommendRequest::default()).await;
    assert!(second.items.is_empty());
    assert!(
        second.caveats.iter().any(|c| c.contains("allow_repeats")),
        "{:?}",
        second.caveats
    );
}

/// Buy advice and game reports answer from the store, reviews and price
/// history, and say that ownership and taste are unknown. They never
/// claim the user does not own the game.
#[tokio::test]
async fn without_a_key_advice_marks_ownership_and_taste_as_missing() {
    let world = keyless(
        Script::souls_fan()
            .exists(reviewed(
                priced(store_app(50, "Ember", SOULS), 3999, 50),
                9_500,
                500,
            ))
            .low(50, 1999),
    );
    let advisor = &world.advisor;

    let set = advisor
        .buy_advice(player(), &[AppId(50), AppId(1)])
        .await
        .unwrap();
    assert!(set.unanswered.is_empty());
    let advice = &set.advice[0];
    assert_eq!(
        advice.missing,
        [
            "Ownership could not be checked: no Steam Web API key is set (STEAM_API_KEY), so you may already own this game.",
            "Play history: no Steam Web API key is set (STEAM_API_KEY), so the taste fit could not be judged.",
        ]
    );
    assert!(advice.taste.is_none());
    assert!(advice.confidence < Confidence::High);
    // The store, the reviews and the price history are all used.
    assert_eq!(factor(advice, Signal::Reviews).direction, Direction::For);
    factor(advice, Signal::Price);
    assert!(advice.price_history.is_some());
    // The owned game is advised on like any other.
    let owned_game = &set.advice[1];
    assert_ne!(owned_game.verdict, Verdict::AlreadyOwned);
    assert!(owned_game.game.owned.is_none());
    assert!(owned_game.missing[0].contains("you may already own this game"));

    let report = advisor.game(player(), AppId(1)).await.unwrap();
    assert!(report.library_unknown);
    assert!(report.game.owned.is_none());
    assert!(report.taste.is_none());
    assert!(report.achievements.is_none());
    assert_eq!(
        report.caveats,
        [
            "No Steam Web API key is set (STEAM_API_KEY), so your library is unknown: whether you own this game and how it fits your taste cannot be said.",
            "Price history is unavailable: the price tracker has no record of this game.",
        ]
    );

    let hits = advisor.search_games(player(), "Ember", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].owned.is_none() && !hits[0].on_wishlist);
}

/// With the library readable, a report does not call it unknown.
#[tokio::test]
async fn a_readable_library_is_not_called_unknown() {
    let world = Script::souls_fan().start();
    let report = world.advisor.game(player(), AppId(1)).await.unwrap();
    assert!(!report.library_unknown);
    assert!(report.game.owned.is_some());
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("library_unknown").is_none(), "omitted when false");
}

#[tokio::test]
async fn when_every_source_failed_the_answer_is_an_error_not_an_empty_list() {
    let script = || Script::souls_fan().store(store_app(10, "Store Souls", SOULS));
    let all_down = || Outage {
        wishlist: Some(steam_down),
        featured_down: true,
        ..Outage::default()
    };
    let (world, _) = world_with(script(), all_down());
    let set = world
        .advisor
        .recommend(player(), &RecommendRequest::default(), &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Upstream { .. })), "{set:?}");
    let deals = world.advisor.deals(player(), &DealRequest::default()).await;
    assert!(matches!(deals, Err(Error::Upstream { .. })), "{deals:?}");
    let view = world.advisor.wishlist(player(), 10).await;
    assert!(matches!(view, Err(Error::Upstream { .. })), "{view:?}");

    // One source left: a partial answer, flagged as one, in plain words.
    let (world, _) = world_with(
        script().backlog(store_app(20, "Backlog Souls", SOULS)),
        all_down(),
    );
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Backlog Souls"]);
    assert!(set.degraded);
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("wishlist could not be loaded"))
    );
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("featured lists could not be loaded"))
    );
    assert_plain_words(&set.caveats);

    let (world, _) = world_with(
        script().wish(priced(store_app(30, "Wished Souls", SOULS), 3999, 50)),
        Outage {
            featured_down: true,
            ..Outage::default()
        },
    );
    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert_eq!(deals.items.len(), 1);
    assert!(deals.degraded);
    assert_plain_words(&deals.caveats);

    // Nothing failed and nothing was found: an honest empty answer.
    let (world, _) = world_with(Script::newcomer(), Outage::default());
    let set = world.recommend(&RecommendRequest::default()).await;
    assert!(set.items.is_empty() && !set.degraded);
    // A private wishlist is a fact about the profile, not an outage.
    let (world, _) = world_with(
        script(),
        Outage {
            wishlist: Some(|| Error::PrivateProfile),
            ..Outage::default()
        },
    );
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Store Souls"]);
    assert!(!set.degraded);
}

#[tokio::test]
async fn cancellation_during_the_profile_lookup_stops_the_request() {
    let script = || Script::souls_fan().store(store_app(10, "Store Souls", SOULS));
    let (world, _) = world_with(
        script(),
        Outage {
            summary: Some(|| Error::Cancelled),
            ..Outage::default()
        },
    );
    let set = world
        .advisor
        .recommend(player(), &RecommendRequest::default(), &NoProgress)
        .await;
    assert!(matches!(set, Err(Error::Cancelled)), "{set:?}");
    let advice = world.advisor.buy_advice(player(), &[AppId(10)]).await;
    assert!(matches!(advice, Err(Error::Cancelled)), "{advice:?}");

    // Any other failure of that lookup costs the regional prices only,
    // and the answer says so.
    let (world, catalog) = world_with(
        script(),
        Outage {
            summary: Some(steam_down),
            ..Outage::default()
        },
    );
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Store Souls"]);
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("profile could not be loaded")),
        "{:?}",
        set.caveats
    );
    assert_plain_words(&set.caveats);
    let regions = catalog.regions.lock().unwrap();
    assert!(
        regions
            .iter()
            .all(|r| *r == AdvisorConfig::default().default_region)
    );
}

#[tokio::test]
async fn an_explicitly_configured_region_wins_over_the_profile_country() {
    let region = |country: &str| Region {
        country: country.to_owned(),
        language: "english".to_owned(),
    };
    let run = |explicit: bool| async move {
        let config = AdvisorConfig {
            default_region: region("DE"),
            region_is_explicit: explicit,
            ..AdvisorConfig::default()
        };
        let script = Script::souls_fan().store(store_app(10, "Store Souls", SOULS));
        let (world, catalog) = world_with(
            script,
            Outage {
                config,
                ..Outage::default()
            },
        );
        world
            .steam
            .players
            .lock()
            .unwrap()
            .get_mut(&player())
            .unwrap()
            .country = Some("US".to_owned());
        world.recommend(&RecommendRequest::default()).await;
        world.advice(10).await;
        let asked = catalog.regions.lock().unwrap().clone();
        assert!(!asked.is_empty());
        asked
    };

    // The operator asked for German prices: that is what is fetched.
    let explicit = run(true).await;
    assert!(explicit.iter().all(|r| *r == region("DE")), "{explicit:?}");
    // No explicit choice (the hosted default): the profile's country.
    let inferred = run(false).await;
    assert!(inferred.iter().all(|r| *r == region("US")), "{inferred:?}");
    assert!(!AdvisorConfig::default().region_is_explicit);
}

#[tokio::test]
async fn the_store_front_is_not_fetched_for_requests_that_do_not_use_it() {
    let script = Script::souls_fan()
        .backlog(store_app(20, "Backlog Souls", SOULS))
        .store(store_app(10, "Store Souls", SOULS));
    let (world, catalog) = world_with(
        script,
        Outage {
            featured_down: true,
            ..Outage::default()
        },
    );

    let set = world.recommend(&backlog_only(8)).await;

    assert_eq!(names(&set), ["Backlog Souls"]);
    assert_eq!(catalog.featured_calls.load(Ordering::SeqCst), 0);
    assert!(!set.degraded, "nothing that was asked for is missing");
    assert!(set.caveats.is_empty(), "{:?}", set.caveats);
}

fn advisor_with_log(reads_fail: bool, writes_fail: bool) -> SteamAdvisor {
    let steam = Arc::new(
        Script::souls_fan()
            .store(store_app(10, "Store Souls", SOULS))
            .steam(),
    );
    let clock = Arc::new(FixedClock::new(QUIET));
    let store = Arc::new(BrokenLog {
        inner: InMemoryMemoryStore::new(clock.clone()),
        reads_fail,
        writes_fail,
    });
    SteamAdvisor::new(
        steam.clone(),
        steam.clone(),
        Some(steam),
        store,
        clock,
        AdvisorConfig::default(),
    )
}

#[tokio::test]
async fn a_failing_recommendation_log_costs_a_caveat_not_the_answer() {
    let request = RecommendRequest::default();

    let set = advisor_with_log(false, true)
        .recommend(player(), &request, &NoProgress)
        .await
        .unwrap();
    assert_eq!(names(&set), ["Store Souls"]);
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("could not be recorded") && c.contains("repeated")),
        "{:?}",
        set.caveats
    );

    let set = advisor_with_log(true, false)
        .recommend(player(), &request, &NoProgress)
        .await
        .unwrap();
    assert_eq!(names(&set), ["Store Souls"]);
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("earlier recommendations could not be read")),
        "{:?}",
        set.caveats
    );
    assert_plain_words(&set.caveats);
}

#[tokio::test]
async fn a_large_backlog_does_not_run_dry_while_unseen_games_remain() {
    // 1,140 unplayed games against 240 lookups a request: asking every
    // day shows new games every day, until all of them have been shown.
    let mut script = Script::souls_fan();
    for id in 1000..2140 {
        script = script.backlog(store_app_named(id, "Backlog", SOULS));
    }
    let world = script.start();
    let request = backlog_only(25);
    let mut seen: BTreeSet<AppId> = BTreeSet::new();
    let mut dry_days = 0;
    for _day in 0..80 {
        let set = world.recommend(&request).await;
        if set.items.is_empty() {
            dry_days += 1;
        }
        for item in &set.items {
            assert!(
                seen.insert(item.game.app_id),
                "{} shown twice",
                item.game.name
            );
        }
        if seen.len() == 1140 {
            break;
        }
        // The log keeps a game out for three weeks; stay inside that.
        world.clock.advance(DAY / 4);
    }
    assert_eq!(seen.len(), 1140, "every backlog game was shown once");
    assert_eq!(dry_days, 0, "no empty answer while games remained");

    // Everything has been shown: now the answer is empty, and says why.
    let set = world.recommend(&request).await;
    assert!(set.items.is_empty());
    assert!(
        set.caveats.iter().any(|c| c.contains("allow_repeats")),
        "{:?}",
        set.caveats
    );
}

// ---------------------------------------------------------------------------
// The sale calendar
// ---------------------------------------------------------------------------

#[test]
fn the_sale_calendar_matches_the_sales_that_happened() {
    let d = jiff::civil::date;
    let window = |season, year| SaleWindow::of(season, year).unwrap();
    for (season, year, start, end) in [
        (Season::Spring, 2024, d(2024, 3, 14), d(2024, 3, 21)),
        (Season::Summer, 2024, d(2024, 6, 27), d(2024, 7, 11)),
        (Season::Autumn, 2024, d(2024, 11, 27), d(2024, 12, 4)),
        (Season::Winter, 2024, d(2024, 12, 19), d(2025, 1, 2)),
        (Season::Spring, 2025, d(2025, 3, 13), d(2025, 3, 20)),
        (Season::Summer, 2025, d(2025, 6, 26), d(2025, 7, 10)),
        (Season::Autumn, 2025, d(2025, 9, 29), d(2025, 10, 6)),
        (Season::Winter, 2025, d(2025, 12, 18), d(2026, 1, 5)),
    ] {
        let known = window(season, year);
        assert_eq!((known.start, known.end), (start, end), "{season:?} {year}");
        assert!(!known.is_estimate, "{season:?} {year} is on record");
    }
    // What the calendar has no record of is an estimate, and says so.
    let next = window(Season::Summer, 2027);
    assert!(next.is_estimate && next.margin_days() >= 3);

    // While real sales ran, the outlook knew; after they ended, too.
    assert!(outlook(utc(2025, 9, 30, 20)).active.is_some());
    assert!(outlook(utc(2025, 10, 8, 12)).active.is_none());
    assert!(outlook(utc(2026, 1, 3, 12)).active.is_some());
    // Sales start at 10:00 Pacific, not at midnight UTC.
    assert!(outlook(utc(2025, 12, 18, 12)).active.is_none());
    assert!(outlook(utc(2025, 12, 18, 19)).active.is_some());

    // Across the year boundary.
    let december = outlook(utc(2026, 12, 30, 12));
    assert_eq!(december.active.as_ref().unwrap().name, "Steam Winter Sale");
    let next = december.next.unwrap();
    assert_eq!(next.name, "Steam Spring Sale");
    assert!(next.estimated_start.starts_with("2027-03-"), "{next:?}");
}
