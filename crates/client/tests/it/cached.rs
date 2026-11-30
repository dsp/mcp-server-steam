//! The caching decorators, over the core crate's in-memory fakes.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use steam_mcp_client::{
    AppLookup, AppPage, AppSource, Availability, CachedCatalog, CachedPlayerData,
    CachedPriceHistory,
};
use steam_mcp_core::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, PricePoint, Region,
    SearchHit, StoreApp, WishlistItem,
};
use steam_mcp_core::ports::{
    AppAnswer, CacheEntry, Catalog, CatalogAnswer, CatalogApp, Clock, KeyValueCache, PlayerData,
    PriceHistoryProvider,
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
    Down,
    BadRequest,
}

impl Outage {
    fn error(self) -> Error {
        match self {
            Outage::Throttled => Error::RateLimited {
                service: "Fake",
                retry_after: None,
            },
            Outage::Down => Error::Upstream {
                service: "Fake",
                status: None,
                message: "connection refused".to_owned(),
            },
            Outage::BadRequest => Error::InvalidInput("bad".to_owned()),
        }
    }
}

/// A working cache that records everything written to it.
struct Recording {
    inner: InMemoryCache<Arc<FixedClock>>,
    written: Mutex<Vec<(String, String, String)>>,
}

impl Recording {
    fn new(clock: Arc<FixedClock>) -> Arc<Self> {
        Arc::new(Recording {
            inner: InMemoryCache::new(clock),
            written: Mutex::new(Vec::new()),
        })
    }

    /// Every (namespace, key, value) written so far.
    fn written(&self) -> Vec<(String, String, String)> {
        self.written.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyValueCache for Recording {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<CacheEntry>> {
        self.inner.get(namespace, key).await
    }

    async fn get_many(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<Vec<(String, CacheEntry)>> {
        self.inner.get_many(namespace, keys).await
    }

    async fn put(&self, namespace: &str, key: &str, value: &str, ttl: u64) -> Result<()> {
        self.written
            .lock()
            .unwrap()
            .push((namespace.to_owned(), key.to_owned(), value.to_owned()));
        self.inner.put(namespace, key, value, ttl).await
    }

    async fn put_many(
        &self,
        namespace: &str,
        entries: &[(String, String)],
        ttl: u64,
    ) -> Result<()> {
        for (key, value) in entries {
            self.put(namespace, key, value, ttl).await?;
        }
        Ok(())
    }

    async fn purge_expired(&self, grace: u64) -> Result<u64> {
        self.inner.purge_expired(grace).await
    }
}

/// A store that can say, per app, that it could not look it up: what the
/// real store reports when a batch fails for more apps than the per-app
/// fallback may serve.
#[derive(Default)]
struct PartlyDown {
    steam: FakeSteam,
    unreachable: Mutex<HashSet<AppId>>,
    asked: Mutex<Vec<Vec<u32>>>,
    availability: Mutex<Availability>,
}

impl PartlyDown {
    fn outage() -> Error {
        Error::Upstream {
            service: "Fake",
            status: Some(503),
            message: "busy".to_owned(),
        }
    }

    fn asked(&self) -> Vec<Vec<u32>> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl AppSource for PartlyDown {
    async fn lookup(&self, ids: &[AppId], region: &Region) -> Result<AppLookup> {
        let mut asked: Vec<u32> = ids.iter().map(|id| id.0).collect();
        asked.sort_unstable();
        self.asked.lock().unwrap().push(asked);

        let unreachable = self.unreachable.lock().unwrap().clone();
        let (unresolved, reachable): (Vec<AppId>, Vec<AppId>) =
            ids.iter().partition(|id| unreachable.contains(id));
        let answer = self.steam.apps(&reachable, region).await?;
        let availability = *self.availability.lock().unwrap();
        Ok(AppLookup {
            missing: answer.missing,
            found: answer
                .found
                .into_iter()
                .map(|page| AppPage {
                    app: page.app,
                    availability,
                })
                .collect(),
            failure: (!unresolved.is_empty()).then(Self::outage),
            unresolved,
        })
    }
}

#[async_trait]
impl Catalog for PartlyDown {
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        let lookup = self.lookup(ids, region).await?;
        Ok(CatalogAnswer {
            found: lookup
                .found
                .into_iter()
                .map(|page| CatalogApp {
                    app: page.app,
                    fetched_at: 0,
                    stale: false,
                })
                .collect(),
            missing: lookup.missing,
            unresolved: lookup.unresolved,
            failure: lookup.failure,
        })
    }

    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        self.steam.search(term, region, limit).await
    }

    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        self.steam.featured(region).await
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
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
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

    let first = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(sorted_ids(&first), [1, 2]);

    let second = catalog
        .apps(&ids(&[2, 3, 3]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(sorted_ids(&second), [2, 3]);
    assert_eq!(
        second
            .iter()
            .find(|app| app.app_id.0 == 2)
            .expect("cached")
            .name,
        "Celeste"
    );

    let third = catalog
        .apps(&ids(&[1, 2, 3]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(sorted_ids(&third), [1, 2, 3]);

    assert_eq!(rig.upstream.apps_asked(), [vec![1, 2], vec![3]]);
}

#[tokio::test]
async fn store_pages_are_refetched_after_an_hour() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();

    rig.clock.advance(HOUR - 1);
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(rig.upstream.apps_asked().len(), 1, "still fresh");

    rig.clock.advance(1);
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(rig.upstream.apps_asked().len(), 2, "expired");
}

#[tokio::test]
async fn store_pages_are_cached_per_country_and_language() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    // Same region, written differently.
    catalog
        .apps(&ids(&[1]), &region("us", "English"))
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(rig.upstream.apps_asked().len(), 1);

    // Prices differ by country and text by language.
    catalog
        .apps(&ids(&[1]), &region("DE", "english"))
        .await
        .expect("apps")
        .into_apps();
    catalog
        .apps(&ids(&[1]), &region("US", "german"))
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(rig.upstream.apps_asked().len(), 3);
}

#[tokio::test]
async fn apps_the_store_has_no_page_for_are_remembered_like_pages() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();

    assert!(
        catalog
            .app(AppId(404), &us())
            .await
            .expect("answered")
            .is_missing()
    );
    assert!(
        catalog
            .app(AppId(404), &us())
            .await
            .expect("answered")
            .is_missing()
    );
    assert_eq!(rig.upstream.apps_asked(), [vec![404]]);

    // The app gets listed. A delisted game sits in a library for good, so
    // the answer is kept as long as a page: asked again after an hour.
    rig.upstream
        .steam
        .apps
        .lock()
        .unwrap()
        .insert(AppId(404), store_app(404, "Late Arrival", &[]));
    rig.clock.advance(HOUR - 1);
    assert!(
        catalog
            .app(AppId(404), &us())
            .await
            .expect("answered")
            .is_missing()
    );
    assert_eq!(rig.upstream.apps_asked().len(), 1);
    rig.clock.advance(1);
    let app = catalog.app(AppId(404), &us()).await.expect("answered");
    assert_eq!(app.found().expect("now listed").name, "Late Arrival");
}

#[tokio::test]
async fn stale_pages_are_served_while_the_store_is_down() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("apps")
        .into_apps();

    rig.clock.advance(3 * HOUR);
    rig.upstream.fail(Outage::Throttled);
    let stale = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("stale data");
    // The pages say that they are older copies, and from when.
    assert!(
        stale
            .found
            .iter()
            .all(|page| page.stale && page.fetched_at == START)
    );
    assert!(stale.unresolved.is_empty() && stale.missing.is_empty());
    assert!(matches!(stale.failure, Some(Error::RateLimited { .. })));
    assert_eq!(sorted_ids(&stale.into_apps()), [1, 2]);

    // Recovery replaces the stale entries.
    rig.upstream.recover();
    rig.upstream
        .steam
        .apps
        .lock()
        .unwrap()
        .insert(AppId(1), store_app(1, "Hades II", &[]));
    let fresh = catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(fresh[0].name, "Hades II");
}

/// A page may be served past its freshness while the store is down, but
/// not forever, and a price much sooner stops being worth showing than a
/// description does: a sale ends, and advice to buy at last week's price
/// is wrong advice.
#[tokio::test]
async fn stale_pages_are_served_for_a_week_and_their_prices_for_a_day() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    let fresh = catalog.lookup(&ids(&[1]), &us()).await.expect("lookup");
    assert_eq!(fresh.found.len(), 1);
    assert!(!fresh.found[0].stale);
    assert_eq!(fresh.found[0].fetched_at, START);
    assert!(fresh.failure.is_none());

    rig.upstream.fail(Outage::Down);

    // Two hours old: served, marked stale, with its price and its age.
    rig.clock.set(START + 2 * HOUR);
    let lookup = catalog.lookup(&ids(&[1]), &us()).await.expect("lookup");
    assert!(lookup.found[0].stale);
    assert_eq!(lookup.found[0].fetched_at, START);
    assert!(lookup.found[0].page.app.price.is_some());
    assert!(lookup.unresolved.is_empty());
    assert!(lookup.failure.is_some(), "the caller is told why");

    // A day old: still with its price. One second more: without.
    rig.clock.set(START + 24 * HOUR);
    let apps = catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("stale")
        .into_apps();
    assert!(apps[0].price.is_some());
    rig.clock.set(START + 24 * HOUR + 1);
    let apps = catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("stale")
        .into_apps();
    assert_eq!(apps[0].name, "Hades");
    assert_eq!(apps[0].price, None, "a day-old price is not shown");
    let lookup = catalog.lookup(&ids(&[1]), &us()).await.expect("lookup");
    assert!(lookup.found[0].stale);
    assert_eq!(lookup.found[0].page.app.price, None);

    // A week old: still served. One second more: not at all, and the
    // app is "not looked up", never "does not exist".
    rig.clock.set(START + 7 * 24 * HOUR);
    assert_eq!(
        catalog
            .apps(&ids(&[1]), &us())
            .await
            .expect("stale")
            .into_apps()
            .len(),
        1
    );
    rig.clock.set(START + 7 * 24 * HOUR + 1);
    let lookup = catalog.lookup(&ids(&[1]), &us()).await.expect("lookup");
    assert!(lookup.found.is_empty());
    assert!(lookup.missing.is_empty());
    assert_eq!(lookup.unresolved, ids(&[1]));
    let answer = catalog.apps(&ids(&[1]), &us()).await.expect("answered");
    assert!(answer.found.is_empty() && answer.missing.is_empty());
    assert_eq!(answer.unresolved, ids(&[1]));
    let single = catalog.app(AppId(1), &us()).await.expect("answered");
    assert!(matches!(single, AppAnswer::Unresolved(_)), "{single:?}");

    // The stored price itself was never altered: recovery is not needed
    // to see it again within the day.
    rig.clock.set(START + 3 * HOUR);
    let apps = catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("stale")
        .into_apps();
    assert!(apps[0].price.is_some());
}

/// The apps a store could not look up are not apps without a page. They
/// are reported apart, never written to the cache, and asked about again
/// on the next call.
#[tokio::test]
async fn apps_that_were_not_looked_up_are_never_remembered_as_missing() {
    let store = Arc::new(PartlyDown {
        steam: FakeSteam::new().with_apps(vec![
            store_app(1, "Hades", &[]),
            store_app(2, "Celeste", &[]),
            store_app(9, "Portal", &[]),
        ]),
        ..PartlyDown::default()
    });
    store.unreachable.lock().unwrap().extend(ids(&[2, 9]));
    let clock = Arc::new(FixedClock::new(START));
    let cache = Recording::new(clock.clone());
    let catalog = CachedCatalog::over(store.clone(), cache.clone(), clock.clone());

    let lookup = catalog
        .lookup(&ids(&[1, 2, 9, 404]), &us())
        .await
        .expect("lookup");
    assert_eq!(lookup.found.len(), 1);
    assert_eq!(lookup.found[0].page.app.name, "Hades");
    assert_eq!(lookup.missing, ids(&[404]));
    let mut unresolved = lookup.unresolved.clone();
    unresolved.sort();
    assert_eq!(unresolved, ids(&[2, 9]));
    assert!(matches!(
        lookup.failure,
        Some(Error::Upstream {
            status: Some(503),
            ..
        })
    ));

    // Only what the store answered was written.
    let mut written: Vec<(String, String)> = cache
        .written()
        .into_iter()
        .map(|(namespace, key, _)| (namespace, key))
        .collect();
    written.sort();
    assert_eq!(
        written,
        [
            ("steam.app.v3".to_owned(), "1:US:english".to_owned()),
            ("steam.app.v3".to_owned(), "404:US:english".to_owned()),
        ]
    );

    // Through the port, the same three states: a partial answer for the
    // batch, and for a single app "could not be looked up", not "no such
    // app".
    let answer = catalog
        .apps(&ids(&[1, 2, 9, 404]), &us())
        .await
        .expect("partial");
    assert_eq!(answer.missing, ids(&[404]));
    let mut unresolved = answer.unresolved.clone();
    unresolved.sort();
    assert_eq!(unresolved, ids(&[2, 9]));
    assert!(answer.failure.as_ref().is_some_and(Error::is_transient));
    assert_eq!(sorted_ids(&answer.into_apps()), [1]);
    let single = catalog.app(AppId(2), &us()).await.expect("answered");
    assert!(
        matches!(&single, AppAnswer::Unresolved(error) if error.is_transient()),
        "{single:?}"
    );
    assert!(
        catalog
            .app(AppId(404), &us())
            .await
            .expect("answered")
            .is_missing()
    );

    // Each of those calls asked the store again, and only for the apps
    // it had not answered for.
    assert_eq!(store.asked(), [vec![1, 2, 9, 404], vec![2, 9], vec![2]]);

    // The store recovers: the apps turn out to exist.
    store.unreachable.lock().unwrap().clear();
    let lookup = catalog
        .lookup(&ids(&[1, 2, 9, 404]), &us())
        .await
        .expect("lookup");
    assert_eq!(lookup.found.len(), 3);
    assert_eq!(lookup.missing, ids(&[404]));
    assert!(lookup.unresolved.is_empty());
    assert!(lookup.failure.is_none());
}

/// What the store said about a page's availability is kept in the cache
/// with the page and comes back with it.
#[tokio::test]
async fn availability_is_cached_with_the_page() {
    let store = Arc::new(PartlyDown {
        steam: FakeSteam::new().with_apps(vec![store_app(1, "Region Locked", &[])]),
        ..PartlyDown::default()
    });
    let locked = Availability {
        visible: Some(false),
        restricted_in_country: true,
    };
    *store.availability.lock().unwrap() = locked;
    let clock = Arc::new(FixedClock::new(START));
    let cache = Recording::new(clock.clone());
    let catalog = CachedCatalog::over(store.clone(), cache.clone(), clock.clone());

    for _ in 0..2 {
        let lookup = catalog.lookup(&ids(&[1]), &us()).await.expect("lookup");
        assert_eq!(lookup.found[0].page.availability, locked);
    }
    assert_eq!(
        store.asked().len(),
        1,
        "the second answer came from the cache"
    );
    let (_, _, value) = &cache.written()[0];
    let stored: serde_json::Value = serde_json::from_str(value).expect("json");
    assert_eq!(
        stored["page"]["availability"],
        serde_json::json!({"visible": false, "restricted_in_country": true})
    );
}

#[tokio::test]
async fn an_outage_with_nothing_cached_leaves_every_app_unresolved() {
    let rig = Rig::with_games();
    rig.upstream.fail(Outage::Throttled);
    let catalog = rig.catalog();

    let answer = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("answered per app");
    assert!(answer.found.is_empty(), "nothing to serve");
    assert!(answer.missing.is_empty(), "and nothing is called missing");
    assert_eq!(answer.unresolved, ids(&[1, 2]));
    assert!(
        matches!(answer.failure, Some(Error::RateLimited { .. })),
        "{:?}",
        answer.failure
    );
    // In particular a single app is never reported as non-existent.
    let single = catalog.app(AppId(1), &us()).await.expect("answered");
    assert!(
        matches!(single, AppAnswer::Unresolved(Error::RateLimited { .. })),
        "{single:?}"
    );
}

/// What the cache holds can be read without asking the store: pages of
/// any age, what the store had no page for, and what was never looked up.
#[tokio::test]
async fn the_cache_alone_says_what_is_known_without_asking_the_store() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    let nothing = catalog
        .cached_apps(&ids(&[1, 2, 404]), &us())
        .await
        .expect("cache");
    assert!(nothing.found.is_empty() && nothing.missing.is_empty());
    assert_eq!(nothing.unresolved, ids(&[1, 2, 404]));
    assert!(nothing.failure.is_none(), "not knowing is not a failure");
    assert_eq!(rig.upstream.calls(), 0);

    catalog
        .apps(&ids(&[1, 404]), &us())
        .await
        .expect("apps")
        .into_apps();
    let calls = rig.upstream.calls();

    let known = catalog
        .cached_apps(&ids(&[1, 2, 404, 1]), &us())
        .await
        .expect("cache");
    assert_eq!(known.found.len(), 1);
    assert_eq!(known.found[0].app.app_id, AppId(1));
    assert!(!known.found[0].stale);
    assert_eq!(known.found[0].fetched_at, START);
    assert_eq!(known.missing, ids(&[404]));
    assert_eq!(known.unresolved, ids(&[2]));
    // Another region is another set of pages.
    let elsewhere = catalog
        .cached_apps(&ids(&[1]), &region("DE", "german"))
        .await
        .expect("cache");
    assert_eq!(elsewhere.unresolved, ids(&[1]));

    // Past its freshness a page is still known, and says how old it is.
    rig.clock.set(START + 2 * HOUR);
    let known = catalog
        .cached_apps(&ids(&[1, 404]), &us())
        .await
        .expect("cache");
    assert!(known.found[0].stale);
    assert_eq!(known.found[0].fetched_at, START);
    assert!(known.found[0].app.price.is_some());
    assert_eq!(known.missing, ids(&[404]));

    // A price too old to quote is not handed out. The page is: its tags
    // still describe the game.
    rig.clock.set(START + 30 * 24 * HOUR);
    let known = catalog
        .cached_apps(&ids(&[1, 404]), &us())
        .await
        .expect("cache");
    assert_eq!(known.found[0].app.price, None);
    assert_eq!(known.found[0].app.tags, ["Roguelike"]);
    // "No page" is not believed forever: after a week it is unknown
    // again, so that the store is asked.
    assert!(known.missing.is_empty());
    assert_eq!(known.unresolved, ids(&[404]));

    assert_eq!(rig.upstream.calls(), calls, "the store was never asked");
}

#[tokio::test]
async fn an_outage_serves_what_is_cached_and_leaves_out_the_rest() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();

    rig.upstream.fail(Outage::Throttled);
    let partial = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("partial")
        .into_apps();
    assert_eq!(sorted_ids(&partial), [1]);

    // The app that could not be fetched was not recorded as unknown.
    rig.upstream.recover();
    let both = catalog
        .apps(&ids(&[1, 2]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(sorted_ids(&both), [1, 2]);
}

#[tokio::test]
async fn a_bad_request_is_not_papered_over_with_stale_data() {
    let rig = Rig::with_games();
    let catalog = rig.catalog();
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    catalog.search("hades", &us(), 5).await.expect("search");
    let before = rig.upstream.calls();

    rig.clock.advance(2 * HOUR);
    rig.upstream.fail(Outage::BadRequest);
    assert_eq!(rig.upstream.calls(), before);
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
        .put(
            "steam.app.v3",
            "1:US:english",
            r#"{"page": {"app_id": "one"}}"#,
            3600,
        )
        .await
        .expect("put");

    let apps = rig
        .catalog()
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(apps[0].name, "Hades");
    assert_eq!(rig.upstream.apps_asked(), [vec![1]]);
}

#[tokio::test]
async fn store_pages_are_stored_under_a_versioned_namespace() {
    let rig = Rig::with_games();
    rig.catalog()
        .apps(&ids(&[1, 404]), &us())
        .await
        .expect("apps")
        .into_apps();

    let known = rig
        .cache
        .get("steam.app.v3", "1:US:english")
        .await
        .expect("get")
        .expect("stored");
    let stored: serde_json::Value = serde_json::from_str(&known.value).expect("json");
    let app: StoreApp =
        serde_json::from_value(stored["page"]["app"].clone()).expect("a store page");
    assert_eq!(app.name, "Hades");
    // The store's availability flags are kept next to the page.
    assert_eq!(
        stored["page"]["availability"],
        serde_json::json!({"visible": null, "restricted_in_country": false})
    );
    assert_eq!(known.stored_at, START, "the fetch time is the entry's");
    assert_eq!(known.expires_at - known.stored_at, HOUR);

    let unknown = rig
        .cache
        .get("steam.app.v3", "404:US:english")
        .await
        .expect("get")
        .expect("stored");
    assert_eq!(unknown.value, r#"{"page":null}"#);
    assert_eq!(unknown.expires_at - unknown.stored_at, HOUR);

    // Entries of the previous format are not read as anything.
    rig.cache
        .put("steam.app.v3", "2:US:english", "null", 3_600)
        .await
        .expect("put");
    let apps = rig
        .catalog()
        .apps(&ids(&[2]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(apps[0].name, "Celeste");
}

#[tokio::test]
async fn a_broken_cache_costs_speed_not_answers() {
    // Complete featured lists: a half-empty answer would be held in
    // process memory for a minute, whatever the cache does.
    let upstream = Scripted::new(
        FakeSteam::new()
            .with_apps(vec![store_app(1, "Hades", &[])])
            .with_featured(FeaturedLists {
                specials: ids(&[1]),
                most_played: ids(&[1]),
                ..FeaturedLists::default()
            }),
    );
    let clock = Arc::new(FixedClock::new(START));
    let catalog = CachedCatalog::new(upstream.clone(), Arc::new(BrokenCache), clock.clone());

    for _ in 0..2 {
        let apps = catalog
            .apps(&ids(&[1]), &us())
            .await
            .expect("apps")
            .into_apps();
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
    // Search results live in process memory, not in the broken cache.
    assert_eq!(upstream.calls(), 5, "every other call went upstream");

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
async fn search_results_are_remembered_in_memory_and_never_written_down() {
    let rig = Rig::with_games();
    let cache = Recording::new(rig.clock.clone());
    let catalog = CachedCatalog::new(rig.upstream.clone(), cache.clone(), rig.clock.clone());

    let hits = catalog.search("hades", &us(), 5).await.expect("search");
    assert_eq!(hits.len(), 1);
    catalog.search("  HADES ", &us(), 5).await.expect("search");
    assert_eq!(rig.upstream.calls(), 1, "same query, differently typed");

    catalog.search("hades", &us(), 1).await.expect("search");
    assert_eq!(
        rig.upstream.calls(),
        1,
        "different limit reuses cached results"
    );
    catalog.search("celeste", &us(), 5).await.expect("search");
    catalog
        .search("hades", &region("DE", "english"), 5)
        .await
        .expect("search");
    assert_eq!(rig.upstream.calls(), 3);

    rig.clock.advance(15 * 60);
    catalog.search("hades", &us(), 5).await.expect("search");
    assert_eq!(rig.upstream.calls(), 4, "expired after fifteen minutes");

    // Nothing a user typed is ever written to the shared, persistent
    // cache: not as a key, not as a value, under no namespace.
    assert_eq!(cache.written(), [], "a search wrote to the durable cache");

    // What is written for the pages a search leads to is keyed by app
    // id, country and language, and by nothing else.
    catalog
        .apps(&ids(&[1, 404]), &us())
        .await
        .expect("apps")
        .into_apps();
    catalog.featured(&us()).await.expect("featured");
    for (namespace, key, value) in cache.written() {
        let allowed = match namespace.as_str() {
            "steam.app.v3" => ["1:US:english", "404:US:english"].contains(&key.as_str()),
            "steam.featured.v2" => key == "US:english",
            _ => false,
        };
        assert!(allowed, "{namespace} {key}");
        assert!(!value.to_lowercase().contains("celeste"), "{value}");
    }

    // So there is no stale copy to fall back on either.
    rig.clock.advance(HOUR);
    rig.upstream.fail(Outage::Throttled);
    assert!(catalog.search("hades", &us(), 5).await.is_err());
    assert!(catalog.search("never searched", &us(), 5).await.is_err());

    // Terms that could never be searched are refused before anything is
    // remembered or sent.
    rig.upstream.recover();
    let before = rig.upstream.calls();
    for term in ["", " \u{200b} ", &"x".repeat(201)] {
        let err = catalog.search(term, &us(), 5).await.expect_err("refused");
        assert!(matches!(err, Error::InvalidInput(_)), "{term:?}: {err:?}");
    }
    assert_eq!(rig.upstream.calls(), before);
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

    // For a week, and no longer.
    rig.clock.set(START + 7 * 24 * HOUR);
    assert_eq!(catalog.featured(&us()).await.expect("stale"), lists);
    rig.clock.advance(1);
    assert!(catalog.featured(&us()).await.is_err());
}

/// One of the two sources behind the featured lists failing leaves its
/// half empty. That answer is not written to the shared cache, but it is
/// not fetched again on every call either.
#[tokio::test]
async fn half_failed_featured_lists_are_retried_after_a_minute() {
    let half = FeaturedLists {
        specials: ids(&[1, 2]),
        ..FeaturedLists::default()
    };
    let full = FeaturedLists {
        specials: ids(&[1, 2]),
        most_played: ids(&[3]),
        ..FeaturedLists::default()
    };
    let rig = Rig::new(FakeSteam::new().with_featured(half.clone()));
    let catalog = rig.catalog();
    let set = |lists: &FeaturedLists| *rig.upstream.steam.featured.lock().unwrap() = lists.clone();

    // Nothing cached and one half missing: asked once, then held briefly.
    assert_eq!(catalog.featured(&us()).await.expect("half"), half);
    assert_eq!(catalog.featured(&us()).await.expect("half"), half);
    assert_eq!(rig.upstream.calls(), 1);
    rig.clock.advance(60);
    set(&full);
    assert_eq!(catalog.featured(&us()).await.expect("full"), full);
    assert_eq!(rig.upstream.calls(), 2);

    // With a stale copy the missing half comes from it, again held briefly
    // and never written over the full copy for the full TTL.
    rig.clock.advance(15 * 60);
    set(&FeaturedLists {
        specials: ids(&[4]),
        ..FeaturedLists::default()
    });
    let merged = FeaturedLists {
        specials: ids(&[4]),
        most_played: ids(&[3]),
        ..FeaturedLists::default()
    };
    assert_eq!(catalog.featured(&us()).await.expect("merged"), merged);
    assert_eq!(catalog.featured(&us()).await.expect("merged"), merged);
    assert_eq!(rig.upstream.calls(), 3);
    rig.clock.advance(60);
    set(&full);
    assert_eq!(catalog.featured(&us()).await.expect("full"), full);
    assert_eq!(rig.upstream.calls(), 4);
    assert_eq!(catalog.featured(&us()).await.expect("cached"), full);
    assert_eq!(rig.upstream.calls(), 4);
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

    // Prices are served stale for a day after they were fetched, and no
    // longer: an old "lowest price ever" is worse than none.
    rig.clock.advance(24 * HOUR);
    rig.upstream.fail(Outage::Throttled);
    let stale = cached.price_history(AppId(1), &us()).await.expect("stale");
    assert_eq!(stale, Some(history()));
    assert!(cached.price_history(AppId(2), &us()).await.is_err());
    rig.clock.advance(1);
    assert!(cached.price_history(AppId(1), &us()).await.is_err());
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
async fn a_private_profile_is_remembered_for_a_minute() {
    let rig = players_rig();
    let players = rig.players();
    rig.upstream.steam.make_private(test_user());

    // A tool that is called again and again for a private profile asks
    // Steam once, not every time.
    for _ in 0..5 {
        let err = players.owned_games(test_user()).await.expect_err("private");
        assert!(matches!(err, Error::PrivateProfile));
    }
    assert_eq!(rig.upstream.calls(), 1, "the answer is remembered");

    // Per kind of data: the wishlist has its own answer, asked once too.
    for _ in 0..3 {
        let err = players.wishlist(test_user()).await.expect_err("private");
        assert!(matches!(err, Error::PrivateProfile));
    }
    assert_eq!(rig.upstream.calls(), 2);

    // Per account: nobody else is affected.
    assert_eq!(
        players
            .owned_games(other_user())
            .await
            .expect("library")
            .len(),
        1
    );

    // The user fixes their privacy settings; within the minute the old
    // answer still stands, after it the library is read.
    rig.upstream.steam.private.lock().unwrap().clear();
    rig.clock.advance(59);
    assert!(players.owned_games(test_user()).await.is_err());
    rig.clock.advance(1);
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
async fn other_errors_about_an_account_are_never_remembered() {
    let rig = players_rig();
    let players = rig.players();
    rig.upstream.fail(Outage::Down);
    for _ in 0..2 {
        assert!(players.owned_games(test_user()).await.is_err());
    }
    assert_eq!(rig.upstream.calls(), 2, "an outage is asked about again");
    rig.upstream.recover();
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
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    rig.clock.set(START + 10 * HOUR);
    catalog
        .apps(&ids(&[1]), &us())
        .await
        .expect("apps")
        .into_apps();
    assert_eq!(rig.upstream.apps_asked().len(), 2);
}
