//! Caching decorators over the Steam-facing ports.
//!
//! Two different caches are used on purpose:
//!
//! - Store pages, search results, featured lists and price history are
//!   public and identical for every user, so they go into the shared,
//!   persistent [`KeyValueCache`]. Expired entries stay readable there,
//!   which lets these decorators answer from stale data while Steam is
//!   down or throttling.
//! - Libraries, wishlists and achievements are personal. They are kept in
//!   process memory only, briefly and in bounded number, so they are never
//!   written to disk and disappear with the process.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use steam_mcp_core::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, Region, SearchHit,
    StoreApp, UnixSeconds, WishlistItem,
};
use steam_mcp_core::ports::{Catalog, Clock, KeyValueCache, PlayerData, PriceHistoryProvider};
use steam_mcp_core::{AppId, Error, Result, SteamId};

use crate::region::Locale;
use crate::store::DEFAULT_TAG_TTL;

// Cache namespaces. The suffix is bumped whenever the stored JSON changes
// incompatibly; entries that no longer parse are treated as missing, so a
// forgotten bump costs a refetch, not an error.
const APPS: &str = "steam.app.v1";
const SEARCH: &str = "steam.search.v1";
const FEATURED: &str = "steam.featured.v1";
const PRICE_HISTORY: &str = "itad.price_history.v1";

/// How long each kind of data is considered fresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheTtls {
    /// A store page. Bounded by how stale a displayed price may be.
    pub app: Duration,
    /// "This app does not exist." Short, so a newly listed app shows up
    /// soon, but long enough that delisted games in a library are not
    /// looked up again on every request.
    pub unknown_app: Duration,
    /// The tag dictionary, which changes a few times a year.
    pub tags: Duration,
    pub search: Duration,
    pub featured: Duration,
    /// Historic lows only move when a new low happens.
    pub price_history: Duration,
    /// "The tracker does not know this app."
    pub unknown_price_history: Duration,
    /// Per-account data, held in process memory only.
    pub player: Duration,
}

impl Default for CacheTtls {
    fn default() -> Self {
        const MINUTE: u64 = 60;
        const HOUR: u64 = 60 * MINUTE;
        CacheTtls {
            app: Duration::from_secs(HOUR),
            unknown_app: Duration::from_secs(15 * MINUTE),
            tags: DEFAULT_TAG_TTL,
            search: Duration::from_secs(15 * MINUTE),
            featured: Duration::from_secs(15 * MINUTE),
            price_history: Duration::from_secs(6 * HOUR),
            unknown_price_history: Duration::from_secs(HOUR),
            player: Duration::from_secs(5 * MINUTE),
        }
    }
}

/// Whether cached data may stand in for a failed call. Stale data cannot
/// fix a request that was wrong to begin with.
fn may_serve_stale(error: &Error) -> bool {
    !matches!(error, Error::InvalidInput(_) | Error::Cancelled)
}

/// Read-through access to single JSON documents in the shared cache.
struct Documents {
    cache: Arc<dyn KeyValueCache>,
    clock: Arc<dyn Clock>,
}

impl Documents {
    /// Returns the cached document while fresh; otherwise runs `fetch`,
    /// stores its result for `ttl_for(result)`, and falls back to the
    /// expired document if `fetch` fails.
    ///
    /// The cache is an optimisation: when it cannot be read or written the
    /// call still succeeds from upstream, and the problem is logged.
    async fn read_through<T, F>(
        &self,
        namespace: &'static str,
        key: &str,
        ttl_for: impl FnOnce(&T) -> Duration,
        fetch: F,
    ) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T>>,
    {
        let mut stale = None;
        match self.cache.get(namespace, key).await {
            Ok(Some(entry)) => {
                if let Ok(value) = serde_json::from_str::<T>(&entry.value) {
                    if entry.is_fresh(self.clock.now()) {
                        return Ok(value);
                    }
                    stale = Some(value);
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(namespace, %error, "cache read failed"),
        }

        match fetch.await {
            Ok(value) => {
                let stored = match serde_json::to_string(&value) {
                    Ok(json) => {
                        self.cache
                            .put(namespace, key, &json, ttl_for(&value).as_secs())
                            .await
                    }
                    Err(error) => Err(Error::Storage(error.to_string())),
                };
                if let Err(error) = stored {
                    tracing::warn!(namespace, %error, "cache write failed");
                }
                Ok(value)
            }
            Err(error) if may_serve_stale(&error) => match stale {
                Some(value) => {
                    tracing::warn!(namespace, %error, "upstream failed; serving stale cached data");
                    Ok(value)
                }
                None => Err(error),
            },
            Err(error) => Err(error),
        }
    }
}

/// A [`Catalog`] that remembers store data in the shared cache.
///
/// # Degraded mode
///
/// When the wrapped catalog fails, [`Catalog::apps`] answers with whatever
/// it has cached, expired or not. Apps it has never seen are then missing
/// from the result even though they may exist. It only returns the error
/// when it has nothing at all for the request, which is always the case for
/// a single app that was never cached, so [`Catalog::app`] does not turn an
/// outage into "no such app".
pub struct CachedCatalog {
    inner: Arc<dyn Catalog>,
    documents: Documents,
    ttls: CacheTtls,
}

impl CachedCatalog {
    pub fn new(
        inner: Arc<dyn Catalog>,
        cache: Arc<dyn KeyValueCache>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        CachedCatalog {
            inner,
            documents: Documents { cache, clock },
            ttls: CacheTtls::default(),
        }
    }

    pub fn with_ttls(mut self, ttls: CacheTtls) -> Self {
        self.ttls = ttls;
        self
    }

    /// Stores one batch of entries, logging instead of failing: the data
    /// was fetched and should reach the caller either way.
    async fn remember(&self, entries: Vec<(String, String)>, ttl: Duration) {
        if entries.is_empty() {
            return;
        }
        if let Err(error) = self
            .documents
            .cache
            .put_many(APPS, &entries, ttl.as_secs())
            .await
        {
            tracing::warn!(namespace = APPS, %error, "cache write failed");
        }
    }
}

#[async_trait]
impl Catalog for CachedCatalog {
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<Vec<StoreApp>> {
        let locale = Locale::new(region)?;
        let key_of = |id: AppId| format!("{id}:{}:{}", locale.country, locale.language);
        let mut seen = HashSet::new();
        let ids: Vec<AppId> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let keys: HashMap<String, AppId> = ids.iter().map(|id| (key_of(*id), *id)).collect();

        // `None` is a remembered "does not exist".
        let mut fresh: HashMap<AppId, Option<StoreApp>> = HashMap::new();
        let mut stale: HashMap<AppId, Option<StoreApp>> = HashMap::new();
        let wanted: Vec<String> = keys.keys().cloned().collect();
        match self.documents.cache.get_many(APPS, &wanted).await {
            Ok(entries) => {
                let now = self.documents.clock.now();
                for (key, entry) in entries {
                    let (Some(id), Ok(app)) = (
                        keys.get(&key),
                        serde_json::from_str::<Option<StoreApp>>(&entry.value),
                    ) else {
                        continue;
                    };
                    if entry.is_fresh(now) {
                        fresh.insert(*id, app);
                    } else {
                        stale.insert(*id, app);
                    }
                }
            }
            Err(error) => tracing::warn!(namespace = APPS, %error, "cache read failed"),
        }

        let misses: Vec<AppId> = ids
            .iter()
            .copied()
            .filter(|id| !fresh.contains_key(id))
            .collect();
        let mut apps: Vec<StoreApp> = fresh.into_values().flatten().collect();
        if misses.is_empty() {
            return Ok(apps);
        }

        match self.inner.apps(&misses, region).await {
            Ok(fetched) => {
                let mut unknown: HashSet<AppId> = misses.iter().copied().collect();
                let mut known = Vec::with_capacity(fetched.len());
                for app in &fetched {
                    unknown.remove(&app.app_id);
                    match serde_json::to_string(&Some(app)) {
                        Ok(json) => known.push((key_of(app.app_id), json)),
                        Err(error) => {
                            tracing::warn!(namespace = APPS, %error, "cache write failed");
                        }
                    }
                }
                self.remember(known, self.ttls.app).await;
                self.remember(
                    unknown
                        .into_iter()
                        .map(|id| (key_of(id), "null".to_owned()))
                        .collect(),
                    self.ttls.unknown_app,
                )
                .await;
                apps.extend(fetched);
                Ok(apps)
            }
            Err(error) if may_serve_stale(&error) => {
                let recovered: Vec<StoreApp> = misses
                    .iter()
                    .filter_map(|id| stale.remove(id).flatten())
                    .collect();
                if apps.is_empty() && recovered.is_empty() {
                    return Err(error);
                }
                tracing::warn!(
                    %error,
                    wanted = misses.len(),
                    stale = recovered.len(),
                    "store lookup failed; serving cached data only"
                );
                apps.extend(recovered);
                Ok(apps)
            }
            Err(error) => Err(error),
        }
    }

    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        let locale = Locale::new(region)?;
        let key = format!(
            "{}:{}:{limit}:{}",
            locale.country,
            locale.language,
            term.trim().to_lowercase()
        );
        let ttl = self.ttls.search;
        self.documents
            .read_through(
                SEARCH,
                &key,
                |_| ttl,
                self.inner.search(term, region, limit),
            )
            .await
    }

    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        let locale = Locale::new(region)?;
        let key = format!("{}:{}", locale.country, locale.language);
        let ttl = self.ttls.featured;
        self.documents
            .read_through(FEATURED, &key, |_| ttl, self.inner.featured(region))
            .await
    }
}

/// A [`PriceHistoryProvider`] that remembers answers in the shared cache,
/// including "the tracker does not know this app".
pub struct CachedPriceHistory {
    inner: Arc<dyn PriceHistoryProvider>,
    documents: Documents,
    ttls: CacheTtls,
}

impl CachedPriceHistory {
    pub fn new(
        inner: Arc<dyn PriceHistoryProvider>,
        cache: Arc<dyn KeyValueCache>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        CachedPriceHistory {
            inner,
            documents: Documents { cache, clock },
            ttls: CacheTtls::default(),
        }
    }

    pub fn with_ttls(mut self, ttls: CacheTtls) -> Self {
        self.ttls = ttls;
        self
    }
}

#[async_trait]
impl PriceHistoryProvider for CachedPriceHistory {
    async fn price_history(&self, app: AppId, region: &Region) -> Result<Option<PriceHistory>> {
        // Prices depend on the country only; the language does not matter.
        let key = format!("{app}:{}", Locale::new(region)?.country);
        let ttls = self.ttls;
        self.documents
            .read_through(
                PRICE_HISTORY,
                &key,
                |history: &Option<PriceHistory>| match history {
                    Some(_) => ttls.price_history,
                    None => ttls.unknown_price_history,
                },
                self.inner.price_history(app, region),
            )
            .await
    }
}

struct Slot<V> {
    value: V,
    expires_at: UnixSeconds,
}

/// A small map whose entries expire and whose size is bounded.
struct TtlMap<K, V> {
    capacity: usize,
    slots: Mutex<HashMap<K, Slot<V>>>,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlMap<K, V> {
    fn new(capacity: usize) -> Self {
        TtlMap {
            capacity,
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &K, now: UnixSeconds) -> Option<V> {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots
            .get(key)
            .filter(|slot| slot.expires_at > now)
            .map(|slot| slot.value.clone())
    }

    fn insert(&self, key: K, value: V, now: UnixSeconds, ttl: Duration) {
        if self.capacity == 0 {
            return;
        }
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if !slots.contains_key(&key) && slots.len() >= self.capacity {
            slots.retain(|_, slot| slot.expires_at > now);
            // Still full of live entries: drop the one closest to expiry,
            // which with a single TTL is the oldest.
            if slots.len() >= self.capacity
                && let Some(oldest) = slots
                    .iter()
                    .min_by_key(|(_, slot)| slot.expires_at)
                    .map(|(key, _)| key.clone())
            {
                slots.remove(&oldest);
            }
        }
        slots.insert(
            key,
            Slot {
                value,
                expires_at: now.saturating_add_unsigned(ttl.as_secs()),
            },
        );
    }
}

/// A [`PlayerData`] that remembers answers briefly, in process memory only.
///
/// The data is personal, so it deliberately has no way to reach the shared
/// persistent cache: this type is never given one.
///
/// Errors are not remembered. In particular a [`Error::PrivateProfile`] is
/// asked again on the next call, so a user who has just made their game
/// details public does not have to wait for an entry to expire.
pub struct CachedPlayerData {
    inner: Arc<dyn PlayerData>,
    clock: Arc<dyn Clock>,
    ttl: Duration,
    summaries: TtlMap<SteamId, PlayerSummary>,
    libraries: TtlMap<SteamId, Vec<OwnedGame>>,
    recent: TtlMap<SteamId, Vec<OwnedGame>>,
    wishlists: TtlMap<SteamId, Vec<WishlistItem>>,
    achievements: TtlMap<(SteamId, AppId), Option<AchievementProgress>>,
    vanity: TtlMap<String, Option<SteamId>>,
}

impl CachedPlayerData {
    /// Entries kept per kind of data (libraries, wishlists, ...) by default.
    pub const DEFAULT_CAPACITY: usize = 256;

    pub fn new(inner: Arc<dyn PlayerData>, clock: Arc<dyn Clock>) -> Self {
        Self::with_limits(
            inner,
            clock,
            CacheTtls::default().player,
            Self::DEFAULT_CAPACITY,
        )
    }

    /// Like [`CachedPlayerData::new`] with an explicit lifetime and an
    /// explicit number of entries per kind of data.
    pub fn with_limits(
        inner: Arc<dyn PlayerData>,
        clock: Arc<dyn Clock>,
        ttl: Duration,
        capacity: usize,
    ) -> Self {
        CachedPlayerData {
            inner,
            clock,
            ttl,
            summaries: TtlMap::new(capacity),
            libraries: TtlMap::new(capacity),
            recent: TtlMap::new(capacity),
            wishlists: TtlMap::new(capacity),
            achievements: TtlMap::new(capacity),
            vanity: TtlMap::new(capacity),
        }
    }

    async fn through<K, V>(
        &self,
        map: &TtlMap<K, V>,
        key: K,
        fetch: impl Future<Output = Result<V>>,
    ) -> Result<V>
    where
        K: Eq + Hash + Clone,
        V: Clone,
    {
        if let Some(value) = map.get(&key, self.clock.now()) {
            return Ok(value);
        }
        let value = fetch.await?;
        map.insert(key, value.clone(), self.clock.now(), self.ttl);
        Ok(value)
    }
}

#[async_trait]
impl PlayerData for CachedPlayerData {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        self.through(&self.summaries, user, self.inner.player_summary(user))
            .await
    }

    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.through(&self.libraries, user, self.inner.owned_games(user))
            .await
    }

    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.through(&self.recent, user, self.inner.recently_played(user))
            .await
    }

    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
        self.through(&self.wishlists, user, self.inner.wishlist(user))
            .await
    }

    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        self.through(
            &self.achievements,
            (user, app),
            self.inner.achievements(user, app),
        )
        .await
    }

    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
        // Custom URL names are case-insensitive on Steam.
        self.through(
            &self.vanity,
            name.trim().to_lowercase(),
            self.inner.resolve_vanity(name),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_map_expires_entries() {
        let map = TtlMap::new(4);
        map.insert("a", 1, 100, Duration::from_secs(10));
        assert_eq!(map.get(&"a", 109), Some(1));
        assert_eq!(map.get(&"a", 110), None);
        assert_eq!(map.get(&"missing", 100), None);
    }

    #[test]
    fn ttl_map_never_grows_past_its_capacity() {
        let map = TtlMap::new(2);
        map.insert("a", 1, 100, Duration::from_secs(10));
        map.insert("b", 2, 101, Duration::from_secs(10));
        // Full of live entries: the oldest makes room.
        map.insert("c", 3, 102, Duration::from_secs(10));
        assert_eq!(map.get(&"a", 102), None);
        assert_eq!(map.get(&"b", 102), Some(2));
        assert_eq!(map.get(&"c", 102), Some(3));

        // Expired entries are dropped before any live one is evicted.
        map.insert("d", 4, 111, Duration::from_secs(10));
        assert_eq!(map.get(&"c", 111), Some(3));
        assert_eq!(map.get(&"d", 111), Some(4));
        assert_eq!(map.slots.lock().expect("lock").len(), 2);

        // Replacing an entry needs no room.
        map.insert("d", 5, 111, Duration::from_secs(10));
        assert_eq!(map.get(&"c", 111), Some(3));
        assert_eq!(map.get(&"d", 111), Some(5));
    }

    #[test]
    fn ttl_map_with_no_capacity_stores_nothing() {
        let map = TtlMap::new(0);
        map.insert("a", 1, 100, Duration::from_secs(10));
        assert_eq!(map.get(&"a", 100), None);
    }

    #[test]
    fn stale_data_never_papers_over_a_bad_request() {
        assert!(!may_serve_stale(&Error::InvalidInput("x".into())));
        assert!(!may_serve_stale(&Error::Cancelled));
        assert!(may_serve_stale(&Error::RateLimited {
            service: "x",
            retry_after: None
        }));
        assert!(may_serve_stale(&Error::Unauthorized("x".into())));
    }
}
