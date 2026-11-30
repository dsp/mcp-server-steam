//! Caching decorators over the Steam-facing ports.
//!
//! Two different caches are used on purpose:
//!
//! - Store pages, featured lists and price history are public and
//!   identical for every user, so they go into the shared, persistent
//!   [`KeyValueCache`]. Expired entries stay readable there, which lets
//!   these decorators answer from stale data, within limits, while Steam
//!   is down or throttling.
//! - Libraries, wishlists and achievements are personal, and search terms
//!   are typed by users. Both are kept in process memory only, briefly and
//!   in bounded number, so they are never written to disk and disappear
//!   with the process.
//!
//! # What is written to the persistent cache
//!
//! | Namespace | Key | Value |
//! |---|---|---|
//! | `steam.app.v3` | `{app id}:{COUNTRY}:{language}` | a store page with its availability, or "the store has no page" |
//! | `steam.featured.v2` | `{COUNTRY}:{language}` | the featured lists (app ids) |
//! | `itad.price_history.v2` | `{app id}:{COUNTRY}` | price history, or "not tracked" |
//! | `steam.tags.v2` | `{language}` | the tag dictionary |
//!
//! Every key is made of an app id, a two-letter country and one of Steam's
//! language names, which together are every dimension the answer depends
//! on. Nothing a user typed and nothing about a user is part of a key or
//! a value; the set of possible keys is finite.
//!
//! # What is known about each app
//!
//! For every app and region the catalog keeps one of three states, and
//! reports them as such, through the [`Catalog`] port
//! ([`steam_mcp_core::ports::CatalogAnswer`]) and through
//! [`CachedCatalog::lookup`], which adds the store's raw availability
//! flags:
//!
//! - **found**: a cache entry holding the page ([`AppPage`]: the store
//!   page plus the store's availability flags), with the time it was
//!   fetched (`stored_at` of the entry);
//! - **missing**: a cache entry holding "no page", written only when the
//!   store was asked and said so, with the time it said so;
//! - **not looked up**: no entry. An app whose lookup failed is never
//!   given an entry, so an outage or a skipped lookup cannot be
//!   remembered as "does not exist".
//!
//! # Stale data
//!
//! When the store cannot be reached, an expired page is served instead,
//! but only up to [`CacheTtls::max_stale_app`] after it was fetched, and
//! without its price once it is older than [`CacheTtls::max_stale_price`]:
//! an old description is still a description, an old price is a wrong
//! price. Expired "no page" entries are never used that way. A page served
//! like this is marked `stale` with the time it was fetched, so that
//! nothing above presents it as current.
//!
//! # Answering from the cache alone
//!
//! [`Catalog::cached_apps`] reads what is stored and asks nobody. It
//! returns pages of any age (marked `stale` once past their freshness,
//! and without a price once that is too old to quote): tags and genres of
//! a page from last month still say what kind of game it is, which is all
//! a caller needs to decide which pages are worth fetching again.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use steam_mcp_core::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, Region, SearchHit,
    UnixSeconds, WishlistItem,
};
use steam_mcp_core::ports::{
    Catalog, CatalogAnswer, CatalogApp, Clock, KeyValueCache, PlayerData, PriceHistoryProvider,
};
use steam_mcp_core::{AppId, Error, Result, SteamId};

use crate::region::Locale;
use crate::store::{AppLookup, AppPage, AppSource, Availability, DEFAULT_TAG_TTL, search_term};

// Cache namespaces. The suffix is bumped whenever the stored JSON changes
// incompatibly; entries that no longer parse are treated as missing, so a
// forgotten bump costs a refetch, not an error. `v2`: pages are stored
// with their availability, and every text in them has been cleaned and
// bounded, which `v1` entries were not. `v3`: the page itself says whether
// the app is sold in the country.
const APPS: &str = "steam.app.v3";
const FEATURED: &str = "steam.featured.v2";
const PRICE_HISTORY: &str = "itad.price_history.v2";

/// Search results remembered at once, in process memory.
const SEARCH_CAPACITY: usize = 512;
/// How long featured lists with a failed half are served before the fetch
/// is tried again.
const PARTIAL_FEATURED_TTL: Duration = Duration::from_secs(60);
const PARTIAL_FEATURED_CAPACITY: usize = 64;

/// How long each kind of data is considered fresh, and how long it may
/// stand in after that while the upstream is failing.
///
/// Build one from [`CacheTtls::default`] and change the fields that
/// matter; fields are added over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheTtls {
    /// A store page. Bounded by how stale a displayed price may be.
    pub app: Duration,
    /// "The store has no page for this app." As long as a page by
    /// default: libraries are full of delisted games, and each would
    /// otherwise be asked about again on every analysis.
    pub unknown_app: Duration,
    /// The tag dictionary, which changes a few times a year.
    pub tags: Duration,
    /// Search results, kept in process memory only.
    pub search: Duration,
    pub featured: Duration,
    /// Historic lows only move when a new low happens.
    pub price_history: Duration,
    /// "The tracker does not know this app."
    pub unknown_price_history: Duration,
    /// Per-account data, held in process memory only.
    pub player: Duration,
    /// How long "this profile is private" is remembered per account and
    /// kind of data, in process memory. Short, so that a user who has
    /// just made their game details public does not wait long, but long
    /// enough that a private profile is not asked about on every call.
    pub private_profile: Duration,
    /// Oldest store page or featured list, counted from when it was
    /// fetched, that may be served while the store is failing.
    pub max_stale_app: Duration,
    /// Oldest price, counted from when it was fetched, that may be served
    /// while its source is failing. A page older than this is served
    /// without its price; price history older than this is not served.
    pub max_stale_price: Duration,
}

impl Default for CacheTtls {
    fn default() -> Self {
        const MINUTE: u64 = 60;
        const HOUR: u64 = 60 * MINUTE;
        const DAY: u64 = 24 * HOUR;
        CacheTtls {
            app: Duration::from_secs(HOUR),
            unknown_app: Duration::from_secs(HOUR),
            tags: DEFAULT_TAG_TTL,
            search: Duration::from_secs(15 * MINUTE),
            featured: Duration::from_secs(15 * MINUTE),
            price_history: Duration::from_secs(6 * HOUR),
            unknown_price_history: Duration::from_secs(HOUR),
            player: Duration::from_secs(5 * MINUTE),
            private_profile: Duration::from_secs(MINUTE),
            max_stale_app: Duration::from_secs(7 * DAY),
            max_stale_price: Duration::from_secs(DAY),
        }
    }
}

/// Whether cached data may stand in for a failed call. Stale data cannot
/// fix a request that was wrong to begin with.
fn may_serve_stale(error: &Error) -> bool {
    !matches!(error, Error::InvalidInput(_) | Error::Cancelled)
}

/// Whether something stored at `stored_at` is at most `max_age` old.
fn within(stored_at: UnixSeconds, now: UnixSeconds, max_age: Duration) -> bool {
    now.saturating_sub(stored_at) <= i64::try_from(max_age.as_secs()).unwrap_or(i64::MAX)
}

/// Read-through access to single JSON documents in the shared cache.
struct Documents {
    cache: Arc<dyn KeyValueCache>,
    clock: Arc<dyn Clock>,
}

impl Documents {
    async fn write<T: Serialize>(
        &self,
        namespace: &'static str,
        key: &str,
        value: &T,
        ttl: Duration,
    ) {
        let stored = match serde_json::to_string(value) {
            Ok(json) => self.cache.put(namespace, key, &json, ttl.as_secs()).await,
            Err(error) => Err(Error::Storage(error.to_string())),
        };
        if let Err(error) = stored {
            tracing::warn!(namespace, %error, "cache write failed");
        }
    }

    /// Returns the cached document while fresh; otherwise runs `fetch`,
    /// stores its result for `ttl_for(result)`, and falls back to the
    /// expired document if `fetch` fails and the document was stored no
    /// longer than `max_stale` ago.
    ///
    /// The cache is an optimisation: when it cannot be read or written the
    /// call still succeeds from upstream, and the problem is logged.
    async fn read_through<T, F>(
        &self,
        namespace: &'static str,
        key: &str,
        ttl_for: impl FnOnce(&T) -> Duration,
        max_stale: Duration,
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
                    let now = self.clock.now();
                    if entry.is_fresh(now) {
                        return Ok(value);
                    }
                    if within(entry.stored_at, now, max_stale) {
                        stale = Some(value);
                    }
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(namespace, %error, "cache read failed"),
        }

        match fetch.await {
            Ok(value) => {
                self.write(namespace, key, &value, ttl_for(&value)).await;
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

/// What is stored per app and region: the page, or `None` for "the store
/// was asked and has no page".
#[derive(Serialize, Deserialize)]
struct StoredApp {
    page: Option<AppPage>,
}

/// A store page as the cache has it.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedApp {
    pub page: AppPage,
    /// When the page was fetched from the store.
    pub fetched_at: UnixSeconds,
    /// The page is past its freshness and is served only because the
    /// store could not be asked. Its price has been removed if it is
    /// older than [`CacheTtls::max_stale_price`].
    pub stale: bool,
}

/// What [`CachedCatalog::lookup`] knows about each requested app. Every id
/// is in exactly one of the three lists.
#[derive(Debug, Default)]
pub struct CatalogLookup {
    pub found: Vec<CachedApp>,
    /// The store was asked, now or within [`CacheTtls::unknown_app`], and
    /// has no page for the app in this country.
    pub missing: Vec<AppId>,
    /// Not looked up: the store could not be asked and nothing usable is
    /// cached. These apps may well exist.
    pub unresolved: Vec<AppId>,
    /// Why, when `unresolved` is not empty or stale pages were served.
    pub failure: Option<Error>,
}

impl From<CachedApp> for CatalogApp {
    fn from(cached: CachedApp) -> Self {
        CatalogApp {
            app: cached.page.app,
            fetched_at: cached.fetched_at,
            stale: cached.stale,
        }
    }
}

/// An [`AppSource`] over a plain [`Catalog`]. The port already tells the
/// three states apart; a call that fails as a whole leaves every app
/// unresolved.
struct PortSource(Arc<dyn Catalog>);

#[async_trait]
impl AppSource for PortSource {
    async fn lookup(&self, ids: &[AppId], region: &Region) -> Result<AppLookup> {
        Ok(match self.0.apps(ids, region).await {
            Ok(answer) => AppLookup {
                found: answer
                    .found
                    .into_iter()
                    .map(|page| AppPage {
                        availability: Availability::of(page.app.availability),
                        app: page.app,
                    })
                    .collect(),
                missing: answer.missing,
                unresolved: answer.unresolved,
                failure: answer.failure,
            },
            Err(error) => AppLookup {
                unresolved: ids.to_vec(),
                failure: Some(error),
                ..AppLookup::default()
            },
        })
    }
}

/// A [`Catalog`] that remembers store data in the shared cache.
///
/// # Degraded mode
///
/// When the store fails, [`Catalog::apps`] answers with whatever it has
/// cached: fresh pages, and expired ones (marked `stale`) within the
/// limits described in the module documentation. Apps it has nothing for
/// are reported as `unresolved`, with the failure next to them: they may
/// well exist. The call itself only fails for a request that could never
/// work and for cancellation.
pub struct CachedCatalog {
    inner: Arc<dyn Catalog>,
    source: Arc<dyn AppSource>,
    documents: Documents,
    ttls: CacheTtls,
    /// Search results by (country, language, term). In process memory only:
    /// a term is something a user typed.
    searches: TtlMap<(String, String, String), Vec<SearchHit>>,
    /// Featured lists of which one source failed, by `{COUNTRY}:{language}`.
    /// Held for [`PARTIAL_FEATURED_TTL`] so the failing source is retried
    /// soon, but not on every call.
    partial_featured: TtlMap<String, FeaturedLists>,
}

impl CachedCatalog {
    /// Caches a plain [`Catalog`]. What `inner` reports as having no page
    /// is remembered as such; what it could not look up is not. For a
    /// store that also reports raw availability flags, use
    /// [`CachedCatalog::over`].
    pub fn new(
        inner: Arc<dyn Catalog>,
        cache: Arc<dyn KeyValueCache>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let source = Arc::new(PortSource(inner.clone()));
        Self::assemble(inner, source, cache, clock)
    }

    /// Caches a store that reports per app whether it was found, has no
    /// page, or could not be looked up (such as [`crate::SteamStore`]).
    /// Only "has no page" is remembered as such.
    pub fn over<S>(store: Arc<S>, cache: Arc<dyn KeyValueCache>, clock: Arc<dyn Clock>) -> Self
    where
        S: Catalog + AppSource + 'static,
    {
        Self::assemble(store.clone(), store, cache, clock)
    }

    fn assemble(
        inner: Arc<dyn Catalog>,
        source: Arc<dyn AppSource>,
        cache: Arc<dyn KeyValueCache>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        CachedCatalog {
            inner,
            source,
            documents: Documents { cache, clock },
            ttls: CacheTtls::default(),
            searches: TtlMap::new(SEARCH_CAPACITY),
            partial_featured: TtlMap::new(PARTIAL_FEATURED_CAPACITY),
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

    /// What is known about each of `ids` in `region`, asking the store
    /// only for apps without a fresh cache entry.
    ///
    /// This is [`Catalog::apps`] with the store's raw availability flags
    /// next to each page: it keeps apps the store has no page for apart
    /// from apps that could not be looked up, and says how old each page
    /// is and whether it is served stale.
    pub async fn lookup(&self, ids: &[AppId], region: &Region) -> Result<CatalogLookup> {
        let locale = Locale::new(region)?;
        let key_of = |id: AppId| format!("{id}:{}:{}", locale.country, locale.language);
        let mut seen = HashSet::new();
        let ids: Vec<AppId> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let keys: HashMap<String, AppId> = ids.iter().map(|id| (key_of(*id), *id)).collect();
        let now = self.documents.clock.now();

        let mut result = CatalogLookup::default();
        let mut settled: HashSet<AppId> = HashSet::new();
        // Expired pages, for when the store cannot be asked.
        let mut stale: HashMap<AppId, CachedApp> = HashMap::new();
        let wanted: Vec<String> = ids.iter().map(|id| key_of(*id)).collect();
        match self.documents.cache.get_many(APPS, &wanted).await {
            Ok(entries) => {
                for (key, entry) in entries {
                    let (Some(id), Ok(stored)) = (
                        keys.get(&key),
                        serde_json::from_str::<StoredApp>(&entry.value),
                    ) else {
                        continue;
                    };
                    let fresh = entry.is_fresh(now);
                    match stored.page {
                        Some(page) if fresh => {
                            settled.insert(*id);
                            result.found.push(CachedApp {
                                page,
                                fetched_at: entry.stored_at,
                                stale: false,
                            });
                        }
                        None if fresh => {
                            settled.insert(*id);
                            result.missing.push(*id);
                        }
                        Some(mut page) if within(entry.stored_at, now, self.ttls.max_stale_app) => {
                            if !within(entry.stored_at, now, self.ttls.max_stale_price) {
                                page.app.price = None;
                            }
                            stale.insert(
                                *id,
                                CachedApp {
                                    page,
                                    fetched_at: entry.stored_at,
                                    stale: true,
                                },
                            );
                        }
                        // Too old to serve, or an expired "no page": as
                        // good as not cached.
                        _ => {}
                    }
                }
            }
            Err(error) => tracing::warn!(namespace = APPS, %error, "cache read failed"),
        }

        let misses: Vec<AppId> = ids
            .iter()
            .copied()
            .filter(|id| !settled.contains(id))
            .collect();
        if misses.is_empty() {
            return Ok(result);
        }

        let fetched = self.source.lookup(&misses, region).await?;
        let mut found = Vec::with_capacity(fetched.found.len());
        for page in fetched.found {
            match serde_json::to_string(&StoredApp {
                page: Some(page.clone()),
            }) {
                Ok(json) => found.push((key_of(page.app.app_id), json)),
                Err(error) => tracing::warn!(namespace = APPS, %error, "cache write failed"),
            }
            result.found.push(CachedApp {
                page,
                fetched_at: now,
                stale: false,
            });
        }
        self.remember(found, self.ttls.app).await;
        // Only what the store confirmed is remembered as "no page".
        self.remember(
            fetched
                .missing
                .iter()
                .map(|id| (key_of(*id), r#"{"page":null}"#.to_owned()))
                .collect(),
            self.ttls.unknown_app,
        )
        .await;
        result.missing.extend(fetched.missing);

        let recoverable = fetched.failure.as_ref().is_none_or(may_serve_stale);
        let mut recovered = 0usize;
        for id in fetched.unresolved {
            match stale.remove(&id).filter(|_| recoverable) {
                Some(page) => {
                    recovered += 1;
                    result.found.push(page);
                }
                None => result.unresolved.push(id),
            }
        }
        if let Some(error) = &fetched.failure {
            tracing::warn!(
                %error,
                unresolved = result.unresolved.len(),
                stale = recovered,
                "store lookup failed; serving cached data only"
            );
        }
        result.failure = fetched.failure;
        Ok(result)
    }

    /// What the cache holds about each of `ids`, without asking the store.
    async fn stored(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        let locale = Locale::new(region)?;
        let key_of = |id: AppId| format!("{id}:{}:{}", locale.country, locale.language);
        let mut seen = HashSet::new();
        let ids: Vec<AppId> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let keys: HashMap<String, AppId> = ids.iter().map(|id| (key_of(*id), *id)).collect();
        let wanted: Vec<String> = ids.iter().map(|id| key_of(*id)).collect();
        let now = self.documents.clock.now();

        let mut answer = CatalogAnswer::default();
        let mut known: HashSet<AppId> = HashSet::new();
        match self.documents.cache.get_many(APPS, &wanted).await {
            Ok(entries) => {
                for (key, entry) in entries {
                    let (Some(id), Ok(stored)) = (
                        keys.get(&key),
                        serde_json::from_str::<StoredApp>(&entry.value),
                    ) else {
                        continue;
                    };
                    let fresh = entry.is_fresh(now);
                    match stored.page {
                        Some(mut page) => {
                            // A price too old to quote is not handed out,
                            // whoever asks.
                            if !fresh && !within(entry.stored_at, now, self.ttls.max_stale_price) {
                                page.app.price = None;
                            }
                            known.insert(*id);
                            answer.found.push(CatalogApp {
                                app: page.app,
                                fetched_at: entry.stored_at,
                                stale: !fresh,
                            });
                        }
                        // "No page" is believed for as long as a page
                        // would be served; after that the store is asked
                        // again.
                        None if fresh || within(entry.stored_at, now, self.ttls.max_stale_app) => {
                            known.insert(*id);
                            answer.missing.push(*id);
                        }
                        None => {}
                    }
                }
            }
            Err(error) => tracing::warn!(namespace = APPS, %error, "cache read failed"),
        }
        answer.unresolved = ids.into_iter().filter(|id| !known.contains(id)).collect();
        Ok(answer)
    }
}

#[async_trait]
impl Catalog for CachedCatalog {
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        let lookup = self.lookup(ids, region).await?;
        match lookup.failure {
            // A request that was wrong is not papered over with what
            // happens to be cached.
            Some(error) if !may_serve_stale(&error) => Err(error),
            failure => Ok(CatalogAnswer {
                found: lookup.found.into_iter().map(CatalogApp::from).collect(),
                missing: lookup.missing,
                unresolved: lookup.unresolved,
                failure,
            }),
        }
    }

    async fn cached_apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        self.stored(ids, region).await
    }

    /// Search results are remembered in process memory only, never in the
    /// persistent cache: a search term is typed by a user. There is no
    /// stale fallback for searches.
    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        let locale = Locale::new(region)?;
        let clean = search_term(term)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let key = (locale.country, locale.language, clean.to_lowercase());
        let now = self.documents.clock.now();
        if let Some(mut hits) = self.searches.get(&key, now) {
            hits.truncate(limit);
            return Ok(hits);
        }
        // Fetch up to the maximum page size so subsequent calls with a larger
        // limit for the same term hit the cache instead of re-querying Steam.
        let mut hits = self
            .inner
            .search(term, region, crate::store::MAX_SEARCH_HITS)
            .await?;
        self.searches.insert(
            key,
            hits.clone(),
            self.documents.clock.now(),
            self.ttls.search,
        );
        hits.truncate(limit);
        Ok(hits)
    }

    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        let locale = Locale::new(region)?;
        let key = format!("{}:{}", locale.country, locale.language);
        let now = self.documents.clock.now();
        let mut stale: Option<FeaturedLists> = None;
        match self.documents.cache.get(FEATURED, &key).await {
            Ok(Some(entry)) => {
                if let Ok(value) = serde_json::from_str::<FeaturedLists>(&entry.value) {
                    if entry.is_fresh(now) {
                        return Ok(value);
                    }
                    if within(entry.stored_at, now, self.ttls.max_stale_app) {
                        stale = Some(value);
                    }
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(namespace = FEATURED, %error, "cache read failed"),
        }
        // A half-failed fetch from the last minute: do not ask again yet.
        if let Some(value) = self.partial_featured.get(&key, now) {
            return Ok(value);
        }
        match self.inner.featured(region).await {
            Ok(mut value) => {
                // `SteamStore::featured` combines two hosts, and one that
                // failed leaves its lists empty. Such an answer is partial
                // whether or not a stale copy can fill the gap.
                let categories_empty = value.specials.is_empty()
                    && value.top_sellers.is_empty()
                    && value.new_releases.is_empty()
                    && value.coming_soon.is_empty();
                let partial = categories_empty || value.most_played.is_empty();
                if let Some(prev) = stale {
                    if categories_empty {
                        value.specials = prev.specials;
                        value.top_sellers = prev.top_sellers;
                        value.new_releases = prev.new_releases;
                        value.coming_soon = prev.coming_soon;
                    }
                    if value.most_played.is_empty() {
                        value.most_played = prev.most_played;
                    }
                }
                if partial {
                    // Not written to the shared cache: that would hide the
                    // gap for the full TTL and restart the clock on the
                    // stale half. Remembered briefly in this process, so
                    // an outage of one host costs a retry a minute rather
                    // than two requests per call.
                    self.partial_featured.insert(
                        key,
                        value.clone(),
                        self.documents.clock.now(),
                        PARTIAL_FEATURED_TTL.min(self.ttls.featured),
                    );
                } else {
                    self.documents
                        .write(FEATURED, &key, &value, self.ttls.featured)
                        .await;
                }
                Ok(value)
            }
            Err(error) if may_serve_stale(&error) => match stale {
                Some(value) => Ok(value),
                None => Err(error),
            },
            Err(error) => Err(error),
        }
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
                ttls.max_stale_price,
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
/// Errors are not remembered, with one exception: "this profile is
/// private" is remembered per account and kind of data for
/// [`CacheTtls::private_profile`] (a minute by default). Finding out costs
/// Steam two or three requests, and a tool that is called again and again
/// for a private profile would otherwise spend them every time. A user who
/// has just made their game details public waits at most that long.
pub struct CachedPlayerData {
    inner: Arc<dyn PlayerData>,
    clock: Arc<dyn Clock>,
    ttl: Duration,
    private_ttl: Duration,
    /// Accounts whose data of one kind was private when last asked.
    private: TtlMap<(SteamId, Kind), ()>,
    summaries: TtlMap<SteamId, PlayerSummary>,
    libraries: TtlMap<SteamId, Vec<OwnedGame>>,
    recent: TtlMap<SteamId, Vec<OwnedGame>>,
    wishlists: TtlMap<SteamId, Vec<WishlistItem>>,
    achievements: TtlMap<(SteamId, AppId), Option<AchievementProgress>>,
    vanity: TtlMap<String, Option<SteamId>>,
}

/// The kinds of per-account data whose privacy is remembered separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Library,
    Recent,
    Wishlist,
    Achievements(AppId),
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
            private_ttl: CacheTtls::default().private_profile,
            private: TtlMap::new(capacity.saturating_mul(4)),
            summaries: TtlMap::new(capacity),
            libraries: TtlMap::new(capacity),
            recent: TtlMap::new(capacity),
            wishlists: TtlMap::new(capacity),
            achievements: TtlMap::new(capacity),
            vanity: TtlMap::new(capacity),
        }
    }

    /// Sets how long "this profile is private" is remembered; zero turns
    /// that off.
    pub fn with_private_profile_ttl(mut self, ttl: Duration) -> Self {
        self.private_ttl = ttl;
        self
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

    /// [`through`](Self::through) for data that a privacy setting can
    /// hide: a private answer is remembered briefly too.
    async fn through_private<K, V>(
        &self,
        map: &TtlMap<K, V>,
        key: K,
        whose: (SteamId, Kind),
        fetch: impl Future<Output = Result<V>>,
    ) -> Result<V>
    where
        K: Eq + Hash + Clone,
        V: Clone,
    {
        if self.private.get(&whose, self.clock.now()).is_some() {
            return Err(Error::PrivateProfile);
        }
        match self.through(map, key, fetch).await {
            Err(Error::PrivateProfile) => {
                if !self.private_ttl.is_zero() {
                    self.private
                        .insert(whose, (), self.clock.now(), self.private_ttl);
                }
                Err(Error::PrivateProfile)
            }
            other => other,
        }
    }
}

#[async_trait]
impl PlayerData for CachedPlayerData {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        self.through(&self.summaries, user, self.inner.player_summary(user))
            .await
    }

    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.through_private(
            &self.libraries,
            user,
            (user, Kind::Library),
            self.inner.owned_games(user),
        )
        .await
    }

    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        self.through_private(
            &self.recent,
            user,
            (user, Kind::Recent),
            self.inner.recently_played(user),
        )
        .await
    }

    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
        self.through_private(
            &self.wishlists,
            user,
            (user, Kind::Wishlist),
            self.inner.wishlist(user),
        )
        .await
    }

    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        self.through_private(
            &self.achievements,
            (user, app),
            (user, Kind::Achievements(app)),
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
