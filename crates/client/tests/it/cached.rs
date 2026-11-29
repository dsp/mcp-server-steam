//! The caching decorators, over the core crate's in-memory fakes.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use steam_mcp_client::{CachedCatalog, CachedPlayerData, CachedPriceHistory};
use steam_mcp_core::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, PricePoint, Region,
    SearchHit, StoreApp, WishlistItem,
};
use steam_mcp_core::ports::{
    CacheEntry, Catalog, Clock, KeyValueCache, PlayerData, PriceHistoryProvider,
};
use steam_mcp_core::testing::{
    FakeSteam, FixedClock, InMemoryCache, other_user, owned, store_app, test_user,
};
use steam_mcp_core::{AppId, Error, Result, SteamId};

use crate::support::region;

const START: i64 = 1_800_000_000;
const HOUR: i64 = 3600;

/// How the scripted upstream should fail, if at all.
#[derive(Clone, Copy)]
enum Outage {
    Throttled,
    BadRequest,
}

impl Outage {
    fn error(self) -> Error {
        match self {
            Outage::Throttled => Error::RateLimited {
                service: "Fake",
                retry_after: None,
            },
            Outage::BadRequest => Error::InvalidInput("bad".to_owned()),
        }
    }
}

/// `FakeSteam` plus a record of what was asked and a switch to make it fail.
#[derive(Default)]
struct Scripted {
    steam: FakeSteam,
    outage: Mutex<Option<Outage>>,
    apps_asked: Mutex<Vec<Vec<AppId>>>,
    calls: AtomicUsize,
}

impl Scripted {
    fn new(steam: FakeSteam) -> Arc<Self> {
        Arc::new(Scripted {
            steam,
            ..Scripted::default()
        })
    }

    fn fail(&self, outage: Outage) {
        *self.outage.lock().unwrap() = Some(outage);
    }

    fn recover(&self) {
        *self.outage.lock().unwrap() = None;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The id lists of every `apps` call so far, each sorted.
    fn apps_asked(&self) -> Vec<Vec<u32>> {
        self.apps_asked
            .lock()
            .unwrap()
            .iter()
            .map(|ids| {
                let mut ids: Vec<u32> = ids.iter().map(|id| id.0).collect();
                ids.sort_unstable();
                ids
            })
            .collect()
    }

    fn enter(&self) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match *self.outage.lock().unwrap() {
            Some(outage) => Err(outage.error()),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl Catalog for Scripted {
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<Vec<StoreApp>> {
        self.apps_asked.lock().unwrap().push(ids.to_vec());
        self.enter()?;
        self.steam.apps(ids, region).await
    }

    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        self.enter()?;
        self.steam.search(term, region, limit).await
    }

    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        self.enter()?;
        self.steam.featured(region).await
    }
}

#[async_trait]
impl PriceHistoryProvider for Scripted {
    async fn price_history(&self, app: AppId, region: &Region) -> Result<Option<PriceHistory>> {
        self.enter()?;
        self.steam.price_history(app, region).await
    }
}

#[async_trait]
impl PlayerData for Scripted {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        self.enter()?;
        self.steam.player_summary(user).await
    }

    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.enter()?;
        self.steam.owned_games(user).await
    }

    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.enter()?;
        self.steam.recently_played(user).await
    }

    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
        self.enter()?;
        self.steam.wishlist(user).await
    }

    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        self.enter()?;
        self.steam.achievements(user, app).await
    }

    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
        self.enter()?;
        self.steam.resolve_vanity(&name.to_lowercase()).await
    }
}

/// A cache whose every operation fails, as when the database is gone.
struct BrokenCache;

#[async_trait]
impl KeyValueCache for BrokenCache {
    async fn get(&self, _: &str, _: &str) -> Result<Option<CacheEntry>> {
        Err(Error::Storage("disk on fire".to_owned()))
    }

    async fn get_many(&self, _: &str, _: &[String]) -> Result<Vec<(String, CacheEntry)>> {
        Err(Error::Storage("disk on fire".to_owned()))
    }

    async fn put(&self, _: &str, _: &str, _: &str, _: u64) -> Result<()> {
        Err(Error::Storage("disk on fire".to_owned()))
    }

    async fn put_many(&self, _: &str, _: &[(String, String)], _: u64) -> Result<()> {
        Err(Error::Storage("disk on fire".to_owned()))
    }

    async fn purge_expired(&self, _: u64) -> Result<u64> {
        Err(Error::Storage("disk on fire".to_owned()))
    }
}

struct Rig {
    upstream: Arc<Scripted>,
    clock: Arc<FixedClock>,
    cache: Arc<InMemoryCache<Arc<FixedClock>>>,
}

impl Rig {
    fn new(steam: FakeSteam) -> Self {
        let clock = Arc::new(FixedClock::new(START));
        Rig {
            upstream: Scripted::new(steam),
            cache: Arc::new(InMemoryCache::new(clock.clone())),
            clock,
        }
    }

    fn with_games() -> Self {
        Self::new(FakeSteam::new().with_apps(vec![
            store_app(1, "Hades", &["Roguelike"]),
            store_app(2, "Celeste", &["Platformer"]),
            store_app(3, "Portal", &["Puzzle"]),
        ]))
    }

    fn catalog(&self) -> CachedCatalog {
        CachedCatalog::new(
            self.upstream.clone(),
            self.cache.clone(),
            self.clock.clone(),
        )
    }

    fn price_history(&self) -> CachedPriceHistory {
        CachedPriceHistory::new(
            self.upstream.clone(),
            self.cache.clone(),
            self.clock.clone(),
        )
    }

    fn players(&self) -> CachedPlayerData {
        CachedPlayerData::new(self.upstream.clone(), self.clock.clone())
    }
}

fn us() -> Region {
    region("US", "english")
}

fn ids(list: &[u32]) -> Vec<AppId> {
    list.iter().copied().map(AppId).collect()
}

fn sorted_ids(apps: &[StoreApp]) -> Vec<u32> {
    let mut ids: Vec<u32> = apps.iter().map(|app| app.app_id.0).collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn only_the_misses_of_a_batch_are_fetched() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();

    let first = catalog.apps(&ids(&[1, 2]), &us()).await.expect("apps");
    assert_eq!(sorted_ids(&first), [1, 2]);

    let second = catalog.apps(&ids(&[2, 3, 3]), &us()).await.expect("apps");
    assert_eq!(sorted_ids(&second), [2, 3]);
    assert_eq!(
        second
            .iter()
            .find(|app| app.app_id.0 == 2)
            .expect("cached")
            .name,
        "Celeste"
    );

    let third = catalog.apps(&ids(&[1, 2, 3]), &us()).await.expect("apps");
    assert_eq!(sorted_ids(&third), [1, 2, 3]);

    assert_eq!(rig.upstream.apps_asked(), [vec![1, 2], vec![3]]);
}

#[tokio::test]
async fn store_pages_are_refetched_after_an_hour() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");

    rig.clock.advance(HOUR - 1);
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    assert_eq!(rig.upstream.apps_asked().len(), 1, "still fresh");

    rig.clock.advance(1);
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    assert_eq!(rig.upstream.apps_asked().len(), 2, "expired");
}

#[tokio::test]
async fn store_pages_are_cached_per_country_and_language() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    // Same region, written differently.
    catalog
        .apps(&ids(&[1]), &region("us", "English"))
        .await
        .expect("apps");
    assert_eq!(rig.upstream.apps_asked().len(), 1);

    // Prices differ by country and text by language.
    catalog
        .apps(&ids(&[1]), &region("DE", "english"))
        .await
        .expect("apps");
    catalog
        .apps(&ids(&[1]), &region("US", "german"))
        .await
        .expect("apps");
    assert_eq!(rig.upstream.apps_asked().len(), 3);
}

#[tokio::test]
async fn unknown_apps_are_remembered_but_only_briefly() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();

    assert_eq!(
        catalog.app(AppId(404), &us()).await.expect("answered"),
        None
    );
    assert_eq!(
        catalog.app(AppId(404), &us()).await.expect("answered"),
        None
    );
    assert_eq!(rig.upstream.apps_asked(), [vec![404]]);

    // The app gets listed; the negative entry expires well before a
    // positive one would.
    rig.upstream
        .steam
        .apps
        .lock()
        .unwrap()
        .insert(AppId(404), store_app(404, "Late Arrival", &[]));
    rig.clock.advance(15 * 60);
    let app = catalog.app(AppId(404), &us()).await.expect("answered");
    assert_eq!(app.expect("now listed").name, "Late Arrival");
}

#[tokio::test]
async fn stale_pages_are_served_while_the_store_is_down() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog.apps(&ids(&[1, 2]), &us()).await.expect("apps");

    rig.clock.advance(3 * HOUR);
    rig.upstream.fail(Outage::Throttled);
    let stale = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("stale data");
    assert_eq!(sorted_ids(&stale), [1, 2]);

    // Recovery replaces the stale entries.
    rig.upstream.recover();
    rig.upstream
        .steam
        .apps
        .lock()
        .unwrap()
        .insert(AppId(1), store_app(1, "Hades II", &[]));
    let fresh = catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    assert_eq!(fresh[0].name, "Hades II");
}

#[tokio::test]
async fn an_outage_is_an_error_when_nothing_is_cached() {
    let rig = Rig::with_games();
    rig.upstream.fail(Outage::Throttled);
    let catalog = rig.catalog();

    let err = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect_err("nothing to serve");
    assert!(matches!(err, Error::RateLimited { .. }), "{err:?}");
    // In particular a single app is never reported as non-existent.
    assert!(catalog.app(AppId(1), &us()).await.is_err());
}

#[tokio::test]
async fn an_outage_serves_what_is_cached_and_leaves_out_the_rest() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");

    rig.upstream.fail(Outage::Throttled);
    let partial = catalog.apps(&ids(&[1, 2]), &us()).await.expect("partial");
    assert_eq!(sorted_ids(&partial), [1]);

    // The app that could not be fetched was not recorded as unknown.
    rig.upstream.recover();
    let both = catalog.apps(&ids(&[1, 2]), &us()).await.expect("apps");
    assert_eq!(sorted_ids(&both), [1, 2]);
}

#[tokio::test]
async fn a_bad_request_is_not_papered_over_with_stale_data() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    catalog.search("hades", &us(), 5).await.expect("search");

    rig.clock.advance(2 * HOUR);
    rig.upstream.fail(Outage::BadRequest);
    assert!(matches!(
        catalog.apps(&ids(&[1]), &us()).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        catalog.search("hades", &us(), 5).await,
        Err(Error::InvalidInput(_))
    ));
}

#[tokio::test]
async fn entries_that_no_longer_parse_are_fetched_again() {
    let rig = Rig::with_games();
    // What an older release with a different model might have left behind.
    rig.cache
        .put("steam.app.v1", "1:US:english", r#"{"app_id": "one"}"#, 3600)
        .await
        .expect("put");

    let apps = rig.catalog().apps(&ids(&[1]), &us()).await.expect("apps");
    assert_eq!(apps[0].name, "Hades");
    assert_eq!(rig.upstream.apps_asked(), [vec![1]]);
}

#[tokio::test]
async fn store_pages_are_stored_under_a_versioned_namespace() {
    let rig = Rig::with_games();
    rig.catalog()
        .apps(&ids(&[1, 404]), &us())
        .await
        .expect("apps");

    let known = rig
        .cache
        .get("steam.app.v1", "1:US:english")
        .await
        .expect("get")
        .expect("stored");
    let app: StoreApp = serde_json::from_str(&known.value).expect("a store page");
    assert_eq!(app.name, "Hades");
    assert_eq!(known.expires_at - known.stored_at, HOUR);

    let unknown = rig
        .cache
        .get("steam.app.v1", "404:US:english")
        .await
        .expect("get")
        .expect("stored");
    assert_eq!(unknown.value, "null");
    assert_eq!(unknown.expires_at - unknown.stored_at, 15 * 60);
}

#[tokio::test]
async fn a_broken_cache_costs_speed_not_answers() {
    let upstream = Scripted::new(FakeSteam::new().with_apps(vec![store_app(1, "Hades", &[])]));
    let clock = Arc::new(FixedClock::new(START));
    let catalog = CachedCatalog::new(upstream.clone(), Arc::new(BrokenCache), clock.clone());

    for _ in 0..2 {
        let apps = catalog.apps(&ids(&[1]), &us()).await.expect("apps");
        assert_eq!(apps[0].name, "Hades");
        assert_eq!(
            catalog
                .search("hades", &us(), 5)
                .await
                .expect("search")
                .len(),
            1
        );
        catalog.featured(&us()).await.expect("featured");
    }
    assert_eq!(upstream.calls(), 6, "every call went upstream");

    let history = CachedPriceHistory::new(upstream.clone(), Arc::new(BrokenCache), clock);
    assert_eq!(
        history
            .price_history(AppId(1), &us())
            .await
            .expect("history"),
        None
    );
}

#[tokio::test]
async fn search_results_are_cached_per_query() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();

    let hits = catalog.search("hades", &us(), 5).await.expect("search");
    assert_eq!(hits.len(), 1);
    catalog.search("  HADES ", &us(), 5).await.expect("search");
    assert_eq!(rig.upstream.calls(), 1, "same query, differently typed");

    catalog.search("hades", &us(), 1).await.expect("search");
    catalog.search("celeste", &us(), 5).await.expect("search");
    catalog
        .search("hades", &region("DE", "english"), 5)
        .await
        .expect("search");
    assert_eq!(rig.upstream.calls(), 4);

    rig.clock.advance(15 * 60);
    catalog.search("hades", &us(), 5).await.expect("search");
    assert_eq!(rig.upstream.calls(), 5, "expired after fifteen minutes");

    rig.clock.advance(HOUR);
    rig.upstream.fail(Outage::Throttled);
    let stale = catalog.search("hades", &us(), 5).await.expect("stale");
    assert_eq!(stale, hits);
    assert!(catalog.search("never searched", &us(), 5).await.is_err());
}

#[tokio::test]
async fn featured_lists_are_cached_and_served_stale() {
    let lists = FeaturedLists {
        specials: ids(&[1, 2]),
        most_played: ids(&[3]),
        ..FeaturedLists::default()
    };
    let rig = Rig::new(FakeSteam::new().with_featured(lists.clone()));
    let catalog = rig.catalog();

    assert_eq!(catalog.featured(&us()).await.expect("featured"), lists);
    assert_eq!(catalog.featured(&us()).await.expect("featured"), lists);
    assert_eq!(rig.upstream.calls(), 1);

    rig.clock.advance(15 * 60);
    rig.upstream.fail(Outage::Throttled);
    assert_eq!(catalog.featured(&us()).await.expect("stale"), lists);
    assert!(catalog.featured(&region("JP", "japanese")).await.is_err());
}

fn history() -> PriceHistory {
    PriceHistory {
        steam_low: Some(PricePoint {
            currency: "USD".to_owned(),
            cents: 999,
            discount_percent: 60,
            at: Some(1_700_000_000),
            shop: "Steam".to_owned(),
        }),
        ..PriceHistory::default()
    }
}

#[tokio::test]
async fn price_history_is_cached_for_six_hours_per_country() {
    let rig = Rig::new(FakeSteam::new());
    rig.upstream
        .steam
        .price_history
        .lock()
        .unwrap()
        .insert(AppId(1), history());
    let cached = rig.price_history();

    for language in ["english", "german"] {
        let found = cached
            .price_history(AppId(1), &region("US", language))
            .await
            .expect("history");
        assert_eq!(found, Some(history()));
    }
    assert_eq!(rig.upstream.calls(), 1, "the language does not matter");

    cached
        .price_history(AppId(1), &region("DE", "english"))
        .await
        .expect("history");
    assert_eq!(rig.upstream.calls(), 2, "the country does");

    rig.clock.advance(6 * HOUR - 1);
    cached
        .price_history(AppId(1), &us())
        .await
        .expect("history");
    assert_eq!(rig.upstream.calls(), 2);
    rig.clock.advance(1);
    cached
        .price_history(AppId(1), &us())
        .await
        .expect("history");
    assert_eq!(rig.upstream.calls(), 3);

    rig.clock.advance(24 * HOUR);
    rig.upstream.fail(Outage::Throttled);
    let stale = cached.price_history(AppId(1), &us()).await.expect("stale");
    assert_eq!(stale, Some(history()));
    assert!(cached.price_history(AppId(2), &us()).await.is_err());
}

#[tokio::test]
async fn an_untracked_app_is_remembered_for_a_shorter_time() {
    let rig = Rig::new(FakeSteam::new());
    let cached = rig.price_history();

    assert_eq!(
        cached
            .price_history(AppId(7), &us())
            .await
            .expect("answered"),
        None
    );
    assert_eq!(
        cached
            .price_history(AppId(7), &us())
            .await
            .expect("answered"),
        None
    );
    assert_eq!(rig.upstream.calls(), 1);

    rig.clock.advance(HOUR);
    cached
        .price_history(AppId(7), &us())
        .await
        .expect("answered");
    assert_eq!(rig.upstream.calls(), 2);
}

fn players_rig() -> Rig {
    let steam = FakeSteam::new()
        .with_library(test_user(), vec![owned(1, "Hades", 600)])
        .with_library(other_user(), vec![owned(2, "Celeste", 30)])
        .with_wishlist(test_user(), &[3]);
    steam
        .vanity
        .lock()
        .unwrap()
        .insert("gaben".to_owned(), test_user());
    Rig::new(steam)
}

#[tokio::test]
async fn account_data_is_remembered_for_five_minutes() {
    let rig = players_rig();
    let players = rig.players();

    for _ in 0..3 {
        assert_eq!(
            players
                .owned_games(test_user())
                .await
                .expect("library")
                .len(),
            1
        );
        assert_eq!(
            players.wishlist(test_user()).await.expect("wishlist").len(),
            1
        );
        players.player_summary(test_user()).await.expect("summary");
        players.recently_played(test_user()).await.expect("recent");
        players
            .achievements(test_user(), AppId(1))
            .await
            .expect("achievements");
    }
    assert_eq!(rig.upstream.calls(), 5, "one call per kind of data");

    rig.clock.advance(5 * 60 - 1);
    players.owned_games(test_user()).await.expect("library");
    assert_eq!(rig.upstream.calls(), 5);
    rig.clock.advance(1);
    players.owned_games(test_user()).await.expect("library");
    assert_eq!(rig.upstream.calls(), 6);
}

#[tokio::test]
async fn account_data_is_never_shared_between_users() {
    let rig = players_rig();
    let players = rig.players();

    let mine = players.owned_games(test_user()).await.expect("library");
    let theirs = players.owned_games(other_user()).await.expect("library");
    assert_eq!(mine[0].name, "Hades");
    assert_eq!(theirs[0].name, "Celeste");
    assert_eq!(
        players.owned_games(test_user()).await.expect("library"),
        mine
    );
    assert!(
        players
            .wishlist(other_user())
            .await
            .expect("wishlist")
            .is_empty()
    );

    // Achievements are per user and per game.
    rig.upstream.steam.achievements.lock().unwrap().insert(
        (test_user(), AppId(1)),
        AchievementProgress {
            app_id: AppId(1),
            unlocked: 3,
            total: 10,
            last_unlocked_at: None,
        },
    );
    let progress = |user: SteamId, app: u32| {
        let players = &players;
        async move {
            players
                .achievements(user, AppId(app))
                .await
                .expect("achievements")
        }
    };
    assert_eq!(
        progress(test_user(), 1).await.expect("progress").unlocked,
        3
    );
    assert_eq!(progress(test_user(), 2).await, None);
    assert_eq!(progress(other_user(), 1).await, None);
}

#[tokio::test]
async fn a_private_profile_is_asked_again_right_away() {
    let rig = players_rig();
    let players = rig.players();
    rig.upstream.steam.make_private(test_user());

    for _ in 0..2 {
        let err = players.owned_games(test_user()).await.expect_err("private");
        assert!(matches!(err, Error::PrivateProfile));
    }
    assert_eq!(rig.upstream.calls(), 2, "errors are not remembered");

    // The user fixes their privacy settings and retries.
    rig.upstream.steam.private.lock().unwrap().clear();
    assert_eq!(
        players
            .owned_games(test_user())
            .await
            .expect("library")
            .len(),
        1
    );
}

#[tokio::test]
async fn the_number_of_remembered_accounts_is_bounded() {
    let users: Vec<SteamId> = (0..4)
        .map(|offset| SteamId::new(test_user().as_u64() + 10 + offset).expect("steam id"))
        .collect();
    let steam = users.iter().fold(FakeSteam::new(), |steam, user| {
        steam.with_library(*user, vec![owned(1, "Hades", 1)])
    });
    let upstream = Scripted::new(steam);
    let clock = Arc::new(FixedClock::new(START));
    let players =
        CachedPlayerData::with_limits(upstream.clone(), clock.clone(), Duration::from_secs(300), 2);

    for user in &users[..3] {
        players.owned_games(*user).await.expect("library");
        clock.advance(1);
    }
    assert_eq!(upstream.calls(), 3);

    // The two most recent are still remembered; the first was evicted.
    players.owned_games(users[1]).await.expect("library");
    players.owned_games(users[2]).await.expect("library");
    assert_eq!(upstream.calls(), 3);
    players.owned_games(users[0]).await.expect("library");
    assert_eq!(upstream.calls(), 4);
}

#[tokio::test]
async fn vanity_lookups_are_remembered_case_insensitively() {
    let rig = players_rig();
    let players = rig.players();

    assert_eq!(
        players.resolve_vanity("gaben").await.expect("found"),
        Some(test_user())
    );
    assert_eq!(
        players.resolve_vanity(" GabeN ").await.expect("found"),
        Some(test_user())
    );
    assert_eq!(players.resolve_vanity("nobody").await.expect("miss"), None);
    assert_eq!(players.resolve_vanity("nobody").await.expect("miss"), None);
    assert_eq!(rig.upstream.calls(), 2);
}

#[tokio::test]
async fn the_clock_decides_freshness() {
    // A sanity check on the test rig itself: the decorators read time from
    // the injected clock, not from the system.
    let rig = Rig::with_games();
    assert_eq!(rig.clock.now(), START);
    let catalog = rig.catalog();
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    rig.clock.set(START + 10 * HOUR);
    catalog.apps(&ids(&[1]), &us()).await.expect("apps");
    assert_eq!(rig.upstream.apps_asked().len(), 2);
}
