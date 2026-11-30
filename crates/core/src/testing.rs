//! In-memory fakes of every port, plus terse builders for test data.
//!
//! Enabled by the `testing` feature so other crates can use the same fakes
//! in their tests. Nothing here is compiled into release builds.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use async_trait::async_trait;

use crate::ids::{AppId, SteamId};
use crate::memory::{
    MAX_MEMORIES_PER_USER, Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory,
    RecommendationLogEntry, SavedMemory, validate_text,
};
use crate::model::{
    AchievementProgress, AppKind, Availability, FeaturedLists, OwnedGame, Platforms, PlayerSummary,
    Price, PriceHistory, ProfileVisibility, Region, Release, ReviewSummary, SearchHit, StoreApp,
    UnixSeconds, WishlistItem,
};
use crate::ports::{
    CacheEntry, Catalog, CatalogAnswer, CatalogApp, Clock, KeyValueCache, MemoryStore, PlayerData,
    PriceHistoryProvider,
};
use crate::{Error, Result};

/// A valid steamid64 for tests.
pub fn test_user() -> SteamId {
    SteamId::new(76_561_197_960_287_930).expect("valid test id")
}

/// A second valid steamid64, for isolation tests.
pub fn other_user() -> SteamId {
    SteamId::new(76_561_197_960_287_931).expect("valid test id")
}

/// A clock that only moves when told to.
#[derive(Debug)]
pub struct FixedClock(AtomicI64);

impl FixedClock {
    pub fn new(now: UnixSeconds) -> Self {
        FixedClock(AtomicI64::new(now))
    }

    pub fn advance(&self, seconds: i64) {
        self.0.fetch_add(seconds, Ordering::SeqCst);
    }

    pub fn set(&self, now: UnixSeconds) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> UnixSeconds {
        self.0.load(Ordering::SeqCst)
    }
}

impl<C: Clock + ?Sized> Clock for std::sync::Arc<C> {
    fn now(&self) -> UnixSeconds {
        (**self).now()
    }
}

/// Builds an [`OwnedGame`] with the given playtime in minutes.
pub fn owned(app_id: u32, name: &str, playtime_minutes: u32) -> OwnedGame {
    OwnedGame {
        app_id: AppId(app_id),
        name: name.to_owned(),
        playtime_minutes,
        playtime_2weeks_minutes: 0,
        last_played: None,
        playtime_deck_minutes: 0,
    }
}

/// Builds a released, paid, well-reviewed [`StoreApp`] with the given tags.
/// Adjust fields on the result for other cases.
pub fn store_app(app_id: u32, name: &str, tags: &[&str]) -> StoreApp {
    StoreApp {
        app_id: AppId(app_id),
        name: name.to_owned(),
        kind: AppKind::Game,
        short_description: None,
        is_free: false,
        price: Some(price("USD", 1999, 0)),
        availability: Availability::Available,
        release: Release {
            date: Some("2020-01-01".to_owned()),
            coming_soon: false,
            early_access: false,
        },
        developers: Vec::new(),
        publishers: Vec::new(),
        genres: Vec::new(),
        features: Vec::new(),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        platforms: Platforms {
            windows: true,
            mac: false,
            linux: false,
        },
        deck: None,
        reviews: Some(ReviewSummary {
            positive: 9_000,
            negative: 1_000,
            label: Some("Very Positive".to_owned()),
        }),
        recent_reviews: None,
        metacritic: None,
        header_image: None,
        parent_app: None,
    }
}

/// Builds a [`Price`] from a regular price and a discount percentage.
pub fn price(currency: &str, initial_cents: u64, discount_percent: u8) -> Price {
    let final_cents = initial_cents * u64::from(100 - discount_percent.min(100)) / 100;
    Price {
        currency: currency.to_owned(),
        initial_cents,
        final_cents,
        discount_percent,
        discount_ends_at: None,
    }
}

/// The same app as the store reports it in a country it is not sold in:
/// the page exists, there is no price, and the store says why.
pub fn region_locked(mut app: StoreApp) -> StoreApp {
    app.availability = Availability::NotSoldInCountry;
    app.price = None;
    app
}

/// The same app after it was removed from sale: the page is still there
/// for those who own the game, without a price.
pub fn delisted(mut app: StoreApp) -> StoreApp {
    app.availability = Availability::Delisted;
    app.price = None;
    app
}

/// The failure the fake store reports for apps it could not look up.
pub fn store_unreachable() -> Error {
    Error::Upstream {
        service: "Steam store",
        status: Some(503),
        message: "the store did not answer".to_owned(),
    }
}

/// How old a price may be and still be quoted from a stale page; the
/// fake drops older ones like the real cache does.
pub const FAKE_MAX_STALE_PRICE_SECONDS: i64 = 24 * 60 * 60;

/// A scriptable fake of all Steam-facing ports.
///
/// # The store, state by state
///
/// For every app id the fake store answers in one of these ways:
///
/// - **found**: the id was given to [`FakeSteam::with_apps`];
/// - **missing** (the store has no page): any id that was not;
/// - **unresolved** (could not be looked up right now): ids named by
///   [`FakeSteam::fail_lookups_of`], or every id after
///   [`FakeSteam::take_store_down`];
/// - **stale**: ids named by [`FakeSteam::serve_stale`] are found, as an
///   older copy fetched at the given time, whether the store is up or not;
/// - **region-locked** or **delisted**: pages built with
///   [`region_locked`] and [`delisted`].
///
/// The fake also remembers which apps were looked up, and answers
/// [`Catalog::cached_apps`] from that memory like a cache that never
/// expires.
#[derive(Default)]
pub struct FakeSteam {
    pub players: Mutex<HashMap<SteamId, PlayerSummary>>,
    pub libraries: Mutex<HashMap<SteamId, Vec<OwnedGame>>>,
    pub wishlists: Mutex<HashMap<SteamId, Vec<WishlistItem>>>,
    pub achievements: Mutex<HashMap<(SteamId, AppId), AchievementProgress>>,
    pub vanity: Mutex<HashMap<String, SteamId>>,
    /// Users whose library and wishlist calls fail with `PrivateProfile`.
    pub private: Mutex<Vec<SteamId>>,
    pub apps: Mutex<BTreeMap<AppId, StoreApp>>,
    pub featured: Mutex<FeaturedLists>,
    pub price_history: Mutex<HashMap<AppId, PriceHistory>>,
    /// Number of `Catalog::apps` calls made, to assert on batching and caching.
    pub catalog_calls: AtomicU64,
    /// Number of apps asked for through `Catalog::apps` that were not in
    /// the fake's memory: what a real catalog would have fetched upstream.
    pub upstream_lookups: AtomicU64,
    /// Apps whose lookup fails: they are reported as unresolved.
    pub failing: Mutex<BTreeSet<AppId>>,
    /// When set, no app can be looked up.
    pub store_down: AtomicBool,
    /// Apps served as an older copy, with the time that copy was fetched.
    pub stale: Mutex<BTreeMap<AppId, UnixSeconds>>,
    /// What "now" is for the fake: the fetch time of pages it serves
    /// fresh, and what stale prices are measured against.
    pub now: AtomicI64,
    /// Apps looked up so far (found or missing), as a cache would hold them.
    pub remembered: Mutex<BTreeSet<AppId>>,
}

impl FakeSteam {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a public player with the given library.
    pub fn with_library(self, user: SteamId, games: Vec<OwnedGame>) -> Self {
        self.players.lock().expect("lock").insert(
            user,
            PlayerSummary {
                steam_id: user,
                persona_name: "tester".to_owned(),
                profile_url: format!("https://steamcommunity.com/profiles/{user}/"),
                avatar_url: None,
                visibility: ProfileVisibility::Public,
                created_at: Some(1_100_000_000),
                country: Some("US".to_owned()),
            },
        );
        self.libraries.lock().expect("lock").insert(user, games);
        self
    }

    pub fn with_apps(self, apps: Vec<StoreApp>) -> Self {
        {
            let mut map = self.apps.lock().expect("lock");
            for app in apps {
                map.insert(app.app_id, app);
            }
        }
        self
    }

    pub fn with_wishlist(self, user: SteamId, app_ids: &[u32]) -> Self {
        let items = app_ids
            .iter()
            .enumerate()
            .map(|(i, id)| WishlistItem {
                app_id: AppId(*id),
                priority: i as u32 + 1,
                added_at: None,
            })
            .collect();
        self.wishlists.lock().expect("lock").insert(user, items);
        self
    }

    pub fn with_featured(self, featured: FeaturedLists) -> Self {
        *self.featured.lock().expect("lock") = featured;
        self
    }

    pub fn make_private(&self, user: SteamId) {
        self.private.lock().expect("lock").push(user);
    }

    /// Lookups of these apps fail from now on: they come back unresolved.
    pub fn fail_lookups_of(&self, app_ids: &[u32]) {
        let mut failing = self.failing.lock().expect("lock");
        failing.extend(app_ids.iter().copied().map(AppId));
    }

    /// The store stops answering lookups (search and the featured lists
    /// are not affected). Stale pages are still served.
    pub fn take_store_down(&self) {
        self.store_down.store(true, Ordering::SeqCst);
    }

    pub fn bring_store_up(&self) {
        self.store_down.store(false, Ordering::SeqCst);
        self.failing.lock().expect("lock").clear();
    }

    /// Serves this app as an older copy fetched at `fetched_at`, the way
    /// a cache does while the store cannot be reached. Its price is
    /// dropped when the copy is more than a day older than
    /// [`FakeSteam::set_now`].
    pub fn serve_stale(&self, app_id: u32, fetched_at: UnixSeconds) {
        self.stale
            .lock()
            .expect("lock")
            .insert(AppId(app_id), fetched_at);
    }

    /// Tells the fake what time it is.
    pub fn set_now(&self, now: UnixSeconds) {
        self.now.store(now, Ordering::SeqCst);
    }

    /// Marks apps as looked up before, so [`Catalog::cached_apps`]
    /// knows them without a call to [`Catalog::apps`].
    pub fn remember(&self, app_ids: impl IntoIterator<Item = AppId>) {
        self.remembered.lock().expect("lock").extend(app_ids);
    }

    /// The page of one app as the fake serves it now.
    fn page(&self, app: &StoreApp) -> CatalogApp {
        let now = self.now.load(Ordering::SeqCst);
        match self.stale.lock().expect("lock").get(&app.app_id) {
            Some(fetched_at) => {
                let mut app = app.clone();
                if now.saturating_sub(*fetched_at) > FAKE_MAX_STALE_PRICE_SECONDS {
                    app.price = None;
                }
                CatalogApp {
                    app,
                    fetched_at: *fetched_at,
                    stale: true,
                }
            }
            None => CatalogApp {
                app: app.clone(),
                fetched_at: now,
                stale: false,
            },
        }
    }

    fn check_public(&self, user: SteamId) -> Result<()> {
        if self.private.lock().expect("lock").contains(&user) {
            Err(Error::PrivateProfile)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl PlayerData for FakeSteam {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        self.players
            .lock()
            .expect("lock")
            .get(&user)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("player {user}")))
    }

    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.check_public(user)?;
        Ok(self
            .libraries
            .lock()
            .expect("lock")
            .get(&user)
            .cloned()
            .unwrap_or_default())
    }

    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        let mut games: Vec<_> = self
            .owned_games(user)
            .await?
            .into_iter()
            .filter(|g| g.playtime_2weeks_minutes > 0)
            .collect();
        games.sort_by_key(|g| std::cmp::Reverse(g.playtime_2weeks_minutes));
        Ok(games)
    }

    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
        self.check_public(user)?;
        Ok(self
            .wishlists
            .lock()
            .expect("lock")
            .get(&user)
            .cloned()
            .unwrap_or_default())
    }

    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        self.check_public(user)?;
        Ok(self
            .achievements
            .lock()
            .expect("lock")
            .get(&(user, app))
            .cloned())
    }

    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
        Ok(self.vanity.lock().expect("lock").get(name).copied())
    }
}

#[async_trait]
impl Catalog for FakeSteam {
    async fn apps(&self, ids: &[AppId], _region: &Region) -> Result<CatalogAnswer> {
        self.catalog_calls.fetch_add(1, Ordering::SeqCst);
        let apps = self.apps.lock().expect("lock");
        let down = self.store_down.load(Ordering::SeqCst);
        let failing = self.failing.lock().expect("lock").clone();
        let stale = self.stale.lock().expect("lock").clone();
        let mut answer = CatalogAnswer::default();
        let mut seen = BTreeSet::new();
        for id in ids.iter().filter(|id| seen.insert(**id)) {
            let known = self.remembered.lock().expect("lock").contains(id);
            match apps.get(id) {
                Some(app) if stale.contains_key(id) => answer.found.push(self.page(app)),
                _ if down || failing.contains(id) => answer.unresolved.push(*id),
                found => {
                    if !known {
                        self.upstream_lookups.fetch_add(1, Ordering::SeqCst);
                    }
                    self.remembered.lock().expect("lock").insert(*id);
                    match found {
                        Some(app) => answer.found.push(self.page(app)),
                        None => answer.missing.push(*id),
                    }
                }
            }
        }
        let degraded = !answer.unresolved.is_empty() || answer.found.iter().any(|p| p.stale);
        answer.failure = degraded.then(store_unreachable);
        Ok(answer)
    }

    async fn cached_apps(&self, ids: &[AppId], _region: &Region) -> Result<CatalogAnswer> {
        let apps = self.apps.lock().expect("lock");
        let remembered = self.remembered.lock().expect("lock");
        let mut answer = CatalogAnswer::default();
        let mut seen = BTreeSet::new();
        for id in ids.iter().filter(|id| seen.insert(**id)) {
            match apps.get(id) {
                _ if !remembered.contains(id) => answer.unresolved.push(*id),
                Some(app) => answer.found.push(self.page(app)),
                None => answer.missing.push(*id),
            }
        }
        Ok(answer)
    }

    async fn search(&self, term: &str, _region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        let needle = term.to_lowercase();
        Ok(self
            .apps
            .lock()
            .expect("lock")
            .values()
            .filter(|app| app.name.to_lowercase().contains(&needle))
            .take(limit)
            .map(|app| SearchHit {
                app_id: app.app_id,
                name: app.name.clone(),
                price: app.price.clone(),
            })
            .collect())
    }

    async fn featured(&self, _region: &Region) -> Result<FeaturedLists> {
        Ok(self.featured.lock().expect("lock").clone())
    }
}

#[async_trait]
impl PriceHistoryProvider for FakeSteam {
    async fn price_history(&self, app: AppId, _region: &Region) -> Result<Option<PriceHistory>> {
        Ok(self.price_history.lock().expect("lock").get(&app).cloned())
    }
}

/// A [`MemoryStore`] kept in process memory. It implements the same
/// replacement and limit rules as the SQLite store, so it doubles as the
/// reference behaviour for that store's tests.
///
/// # What saving replaces
///
/// Memories with the same key (the rule's dedup key, or the same text
/// for a note) are about the same thing:
///
/// - a **lasting** memory (no expiry) replaces every older memory with
///   its key, lasting or temporary;
/// - a **temporary** memory (with an expiry) never replaces a lasting
///   one: it is stored alongside and shadows it while it lives, because
///   the engine lets the most recently updated live memory win. It
///   replaces older temporary memories with its key, except one that
///   expires later than it does, which also stays.
///
/// [`SavedMemory::replaced`] names a memory that was really removed: the
/// lasting one when a lasting memory removed several, otherwise the most
/// recently updated.
pub struct InMemoryMemoryStore<C = FixedClock> {
    clock: C,
    next_id: AtomicU64,
    memories: Mutex<HashMap<SteamId, Vec<Memory>>>,
    log: Mutex<HashMap<SteamId, Vec<RecommendationLogEntry>>>,
}

impl<C: Clock> InMemoryMemoryStore<C> {
    pub fn new(clock: C) -> Self {
        InMemoryMemoryStore {
            clock,
            next_id: AtomicU64::new(1),
            memories: Mutex::new(HashMap::new()),
            log: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for InMemoryMemoryStore<FixedClock> {
    fn default() -> Self {
        Self::new(FixedClock::new(1_800_000_000))
    }
}

#[async_trait]
impl<C: Clock> MemoryStore for InMemoryMemoryStore<C> {
    async fn list(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        let now = self.clock.now();
        let query = filter.query.as_ref().map(|q| q.to_lowercase());
        let mut out: Vec<Memory> = self
            .memories
            .lock()
            .expect("lock")
            .get(&user)
            .map(|v| v.as_slice())
            .unwrap_or_default()
            .iter()
            .filter(|m| filter.include_expired || m.is_active(now))
            .filter(|m| filter.kind.is_none_or(|k| m.kind() == k))
            .filter(|m| {
                query
                    .as_ref()
                    .is_none_or(|q| m.text.to_lowercase().contains(q))
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(out)
    }

    async fn get(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        Ok(self
            .memories
            .lock()
            .expect("lock")
            .get(&user)
            .and_then(|v| v.iter().find(|m| &m.id == id).cloned()))
    }

    async fn save(&self, user: SteamId, new: NewMemory) -> Result<SavedMemory> {
        let text = validate_text(&new.text)?;
        let now = self.clock.now();
        let mut all = self.memories.lock().expect("lock");
        let list = all.entry(user).or_default();

        let key = new.rule.as_ref().map(|r| r.dedup_key());
        let same_key = |m: &Memory| match (&key, &m.rule) {
            (Some(key), Some(rule)) => &rule.dedup_key() == key,
            (None, None) => m.text.eq_ignore_ascii_case(&text),
            _ => false,
        };
        // A lasting memory supersedes every memory on its subject. A
        // temporary one supersedes only temporary ones that expire no
        // later than it does; the others stay and count again once it
        // has expired.
        let superseded: Vec<usize> = list
            .iter()
            .enumerate()
            .filter(|(_, m)| same_key(m))
            .filter(|(_, m)| match new.expires_at {
                None => true,
                Some(expires_at) => m.expires_at.is_some_and(|old| old <= expires_at),
            })
            .map(|(index, _)| index)
            .collect();
        // Reported as replaced: the lasting one if there was one,
        // otherwise the temporary one that would have counted longest
        // (the later save among equals).
        let replaced = superseded
            .iter()
            .max_by_key(|index| {
                let expires_at = list[**index].expires_at;
                (expires_at.is_none(), expires_at, **index)
            })
            .map(|index| list[*index].clone());
        for index in superseded.iter().rev() {
            list.remove(*index);
        }
        if replaced.is_none() {
            // Only memories that still count are held against the limit;
            // lapsed ones make room when they fill it.
            let live = list.iter().filter(|m| m.is_active(now)).count();
            if live >= MAX_MEMORIES_PER_USER {
                return Err(Error::InvalidInput(format!(
                    "memory limit of {MAX_MEMORIES_PER_USER} reached; forget some first"
                )));
            }
            if list.len() >= MAX_MEMORIES_PER_USER {
                list.retain(|m| m.is_active(now));
            }
        }

        let memory = Memory {
            id: MemoryId(format!(
                "mem_{:06}",
                self.next_id.fetch_add(1, Ordering::SeqCst)
            )),
            text,
            rule: new.rule,
            source: new.source,
            created_at: replaced.as_ref().map_or(now, |m| m.created_at),
            updated_at: now,
            expires_at: new.expires_at,
        };
        list.push(memory.clone());
        Ok(SavedMemory { memory, replaced })
    }

    async fn update(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>> {
        let now = self.clock.now();
        let mut all = self.memories.lock().expect("lock");
        let Some(list) = all.get_mut(&user) else {
            return Ok(None);
        };
        let Some(index) = list.iter().position(|m| &m.id == id) else {
            return Ok(None);
        };
        let mut updated = list[index].clone();
        if let Some(text) = patch.text {
            updated.text = validate_text(&text)?;
        }
        if let Some(rule) = patch.rule {
            updated.rule = rule;
        }
        if let Some(expires_at) = patch.expires_at {
            updated.expires_at = expires_at;
        }
        // Only one lasting memory may exist per subject; temporary ones
        // may sit next to it.
        if let Some(key) = updated
            .rule
            .as_ref()
            .filter(|_| updated.expires_at.is_none())
            .map(|r| r.dedup_key())
        {
            let clash = list.iter().enumerate().any(|(i, m)| {
                i != index
                    && m.expires_at.is_none()
                    && m.rule.as_ref().is_some_and(|r| r.dedup_key() == key)
            });
            if clash {
                return Err(Error::InvalidInput(
                    "another memory already covers this subject; update or forget that one".into(),
                ));
            }
        }
        updated.updated_at = now;
        list[index] = updated.clone();
        Ok(Some(updated))
    }

    async fn delete(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        let mut all = self.memories.lock().expect("lock");
        let Some(list) = all.get_mut(&user) else {
            return Ok(None);
        };
        Ok(list
            .iter()
            .position(|m| &m.id == id)
            .map(|index| list.remove(index)))
    }

    async fn delete_all(&self, user: SteamId) -> Result<u64> {
        self.log.lock().expect("lock").remove(&user);
        Ok(self
            .memories
            .lock()
            .expect("lock")
            .remove(&user)
            .map_or(0, |v| v.len() as u64))
    }

    async fn log_recommendations(
        &self,
        user: SteamId,
        entries: &[RecommendationLogEntry],
    ) -> Result<()> {
        self.log
            .lock()
            .expect("lock")
            .entry(user)
            .or_default()
            .extend_from_slice(entries);
        Ok(())
    }

    async fn recommendations_since(
        &self,
        user: SteamId,
        since: UnixSeconds,
    ) -> Result<Vec<RecommendationLogEntry>> {
        let mut out: Vec<_> = self
            .log
            .lock()
            .expect("lock")
            .get(&user)
            .map(|v| v.as_slice())
            .unwrap_or_default()
            .iter()
            .filter(|e| e.at >= since)
            .cloned()
            .collect();
        out.sort_by_key(|e| std::cmp::Reverse(e.at));
        Ok(out)
    }
}

/// A [`KeyValueCache`] kept in process memory.
pub struct InMemoryCache<C = FixedClock> {
    clock: C,
    entries: Mutex<HashMap<(String, String), CacheEntry>>,
}

impl<C: Clock> InMemoryCache<C> {
    pub fn new(clock: C) -> Self {
        InMemoryCache {
            clock,
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for InMemoryCache<FixedClock> {
    fn default() -> Self {
        Self::new(FixedClock::new(1_800_000_000))
    }
}

#[async_trait]
impl<C: Clock> KeyValueCache for InMemoryCache<C> {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<CacheEntry>> {
        Ok(self
            .entries
            .lock()
            .expect("lock")
            .get(&(namespace.to_owned(), key.to_owned()))
            .cloned())
    }

    async fn get_many(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<Vec<(String, CacheEntry)>> {
        let entries = self.entries.lock().expect("lock");
        Ok(keys
            .iter()
            .filter_map(|key| {
                entries
                    .get(&(namespace.to_owned(), key.clone()))
                    .map(|entry| (key.clone(), entry.clone()))
            })
            .collect())
    }

    async fn put(&self, namespace: &str, key: &str, value: &str, ttl_seconds: u64) -> Result<()> {
        let now = self.clock.now();
        self.entries.lock().expect("lock").insert(
            (namespace.to_owned(), key.to_owned()),
            CacheEntry {
                value: value.to_owned(),
                stored_at: now,
                expires_at: now.saturating_add_unsigned(ttl_seconds),
            },
        );
        Ok(())
    }

    async fn put_many(
        &self,
        namespace: &str,
        entries: &[(String, String)],
        ttl_seconds: u64,
    ) -> Result<()> {
        for (key, value) in entries {
            self.put(namespace, key, value, ttl_seconds).await?;
        }
        Ok(())
    }

    async fn purge_expired(&self, grace_seconds: u64) -> Result<u64> {
        let cutoff = self.clock.now().saturating_sub_unsigned(grace_seconds);
        let mut entries = self.entries.lock().expect("lock");
        let before = entries.len();
        entries.retain(|_, entry| entry.expires_at > cutoff);
        Ok((before - entries.len()) as u64)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::memory::{MemorySource, Rule, Sentiment};

    fn note(text: &str) -> NewMemory {
        NewMemory {
            text: text.to_owned(),
            rule: None,
            source: MemorySource::Conversation,
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn memories_are_isolated_per_user() {
        let store = InMemoryMemoryStore::default();
        store.save(test_user(), note("mine")).await.expect("save");
        let theirs = store
            .list(other_user(), &MemoryFilter::default())
            .await
            .expect("list");
        assert!(theirs.is_empty());
    }

    #[tokio::test]
    async fn same_subject_replaces() {
        let store = InMemoryMemoryStore::default();
        let taste = |sentiment| NewMemory {
            text: "about roguelikes".to_owned(),
            rule: Some(Rule::Taste {
                subject: "Roguelike".to_owned(),
                sentiment,
            }),
            source: MemorySource::Conversation,
            expires_at: None,
        };
        let first = store
            .save(test_user(), taste(Sentiment::Like))
            .await
            .expect("save");
        let second = store
            .save(test_user(), taste(Sentiment::Avoid))
            .await
            .expect("save");
        assert_eq!(second.replaced.map(|m| m.id), Some(first.memory.id));
        let all = store
            .list(test_user(), &MemoryFilter::default())
            .await
            .expect("list");
        assert_eq!(all.len(), 1);
    }

    fn taste(subject: &str, sentiment: Sentiment, expires_at: Option<UnixSeconds>) -> NewMemory {
        NewMemory {
            text: format!("{sentiment:?} {subject}"),
            rule: Some(Rule::Taste {
                subject: subject.to_owned(),
                sentiment,
            }),
            source: MemorySource::Conversation,
            expires_at,
        }
    }

    #[tokio::test]
    async fn a_temporary_memory_shadows_a_lasting_one_instead_of_replacing_it() {
        let store = InMemoryMemoryStore::default();
        let user = test_user();
        let now = 1_800_000_000;
        let lasting = store
            .save(user, taste("horror", Sentiment::Love, None))
            .await
            .unwrap();
        let temporary = store
            .save(user, taste("Horror", Sentiment::Avoid, Some(now + 100)))
            .await
            .unwrap();
        assert_eq!(temporary.replaced, None, "nothing was removed");
        let all = store.list(user, &MemoryFilter::default()).await.unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|m| m.id == lasting.memory.id));

        // A newer temporary one replaces the older temporary one only.
        let newer = store
            .save(user, taste("horror", Sentiment::Dislike, Some(now + 200)))
            .await
            .unwrap();
        assert_eq!(
            newer.replaced.map(|m| m.id),
            Some(temporary.memory.id.clone())
        );
        // One that would expire earlier leaves the later-expiring one be.
        let shorter = store
            .save(user, taste("horror", Sentiment::Like, Some(now + 50)))
            .await
            .unwrap();
        assert_eq!(shorter.replaced, None);
        assert_eq!(
            store
                .list(user, &MemoryFilter::default())
                .await
                .unwrap()
                .len(),
            3
        );
        // Either of a pair can still be edited.
        let patch = MemoryPatch {
            text: Some("edited".to_owned()),
            rule: None,
            expires_at: None,
        };
        assert!(
            store
                .update(user, &lasting.memory.id, patch)
                .await
                .unwrap()
                .is_some()
        );

        // A new lasting memory replaces them all, and reports one that
        // was really removed.
        let fresh = store
            .save(user, taste("horror", Sentiment::Like, None))
            .await
            .unwrap();
        assert_eq!(
            fresh.replaced.map(|m| m.id),
            Some(lasting.memory.id),
            "the lasting predecessor"
        );
        let all = store.list(user, &MemoryFilter::default()).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, fresh.memory.id);
    }

    #[tokio::test]
    async fn expired_memories_are_hidden_by_default() {
        let clock = std::sync::Arc::new(FixedClock::new(1_000));
        let store = InMemoryMemoryStore::new(clock.clone());
        let mut temporary = note("only have my Deck this month");
        temporary.expires_at = Some(2_000);
        store.save(test_user(), temporary).await.expect("save");
        clock.set(3_000);
        let active = store
            .list(test_user(), &MemoryFilter::default())
            .await
            .expect("list");
        assert!(active.is_empty());
        let all = store
            .list(
                test_user(),
                &MemoryFilter {
                    include_expired: true,
                    ..MemoryFilter::default()
                },
            )
            .await
            .expect("list");
        assert_eq!(all.len(), 1);
    }
}
