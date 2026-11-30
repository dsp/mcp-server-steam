//! Ports: the traits through which the domain reaches the outside world.
//!
//! `steam-mcp-client` implements the Steam-facing ports over HTTP,
//! `steam-mcp-storage` implements the persistence ports on SQLite, and
//! tests implement them with in-memory fakes.
//!
//! All ports are object safe and are passed around as `Arc<dyn Port>`.

use async_trait::async_trait;

use crate::ids::{AppId, SteamId};
use crate::memory::{
    Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory, RecommendationLogEntry, SavedMemory,
};
use crate::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, Region, SearchHit,
    StoreApp, UnixSeconds, WishlistItem,
};
use crate::{Error, Result};

/// Per-account data from the Steam Web API.
///
/// Implementations return [`crate::Error::PrivateProfile`] when Steam hides
/// the data, rather than an empty list, so callers can tell "owns nothing"
/// from "we may not look".
#[async_trait]
pub trait PlayerData: Send + Sync {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary>;

    /// Every game the account owns, including free games it has played.
    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>>;

    /// Games played in the trailing two weeks, most played first.
    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>>;

    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>>;

    /// `Ok(None)` when the game has no achievements.
    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>>;

    /// Resolves a custom profile URL name (`steamcommunity.com/id/<name>`).
    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>>;
}

/// The store pages of an answer that are older copies, served because the
/// store could not be reached: when each was fetched.
pub type StalePages = std::collections::BTreeMap<AppId, UnixSeconds>;

/// A store page as a [`Catalog`] has it: the page, how old it is, and
/// whether it is an older copy standing in for one that could not be
/// fetched.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogApp {
    pub app: StoreApp,
    /// When the page was fetched from the store.
    pub fetched_at: UnixSeconds,
    /// The page is past its freshness. From [`Catalog::apps`] that means
    /// the store could not be asked and this older copy is all there is;
    /// its price has been removed when it is too old to quote. Whoever
    /// shows such a page says how old it is and never presents its price
    /// as current.
    pub stale: bool,
}

/// What a [`Catalog`] knows about each app of a batch. Every requested id
/// is in exactly one of the three lists; order is not guaranteed.
#[derive(Debug, Default)]
pub struct CatalogAnswer {
    /// The store has a page.
    pub found: Vec<CatalogApp>,
    /// The store was asked and has no page for the app in this region: a
    /// wrong id, or a game that was removed from the store.
    pub missing: Vec<AppId>,
    /// Not looked up: the store could not be asked and nothing usable is
    /// cached. These apps may well exist; they are unknown, not absent.
    pub unresolved: Vec<AppId>,
    /// Why, when `unresolved` is not empty or stale pages were served.
    pub failure: Option<Error>,
}

impl CatalogAnswer {
    /// An answer in which nothing could be looked up, because of `failure`.
    pub fn unresolved(ids: &[AppId], failure: Error) -> Self {
        CatalogAnswer {
            unresolved: ids.to_vec(),
            failure: Some(failure),
            ..CatalogAnswer::default()
        }
    }

    /// The pages alone, for callers that have dealt with the rest.
    pub fn into_apps(self) -> Vec<StoreApp> {
        self.found.into_iter().map(|page| page.app).collect()
    }
}

/// What a [`Catalog`] knows about one app.
#[derive(Debug)]
pub enum AppAnswer {
    Found(Box<CatalogApp>),
    /// The store has no page for this id.
    Missing,
    /// The store could not be asked; the app may exist.
    Unresolved(Error),
}

impl AppAnswer {
    /// The page, when the catalog has one. Use it where only a page is
    /// of interest; to tell "no page" from "could not be looked up",
    /// match on the answer.
    pub fn found(self) -> Option<StoreApp> {
        match self {
            AppAnswer::Found(page) => Some(page.app),
            AppAnswer::Missing | AppAnswer::Unresolved(_) => None,
        }
    }

    /// True when the store was asked and has no page for the app.
    pub fn is_missing(&self) -> bool {
        matches!(self, AppAnswer::Missing)
    }
}

/// Public store data.
///
/// The three things that can be true of an app are kept apart everywhere:
/// it has a page, the store has no page for it, or it could not be looked
/// up right now. Missing data is unknown, never negative.
#[async_trait]
pub trait Catalog: Send + Sync {
    /// Details for many apps at once.
    ///
    /// An upstream failure is not an error of this call: the apps it hit
    /// are reported in [`CatalogAnswer::unresolved`] with the reason in
    /// [`CatalogAnswer::failure`], next to whatever could be answered.
    /// `Err` is for requests that can never work (a malformed region) and
    /// for cancellation.
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer>;

    /// Details for one app.
    async fn app(&self, id: AppId, region: &Region) -> Result<AppAnswer> {
        let mut answer = self.apps(&[id], region).await?;
        Ok(match answer.found.pop() {
            Some(page) => AppAnswer::Found(Box::new(page)),
            None if answer.unresolved.is_empty() => AppAnswer::Missing,
            None => AppAnswer::Unresolved(answer.failure.unwrap_or(Error::Upstream {
                service: "Steam store",
                status: None,
                message: "the store could not be reached".to_owned(),
            })),
        })
    }

    /// What is already known about these apps, without any upstream
    /// request: cheap enough to ask about a whole library.
    ///
    /// `found` holds every page in the cache, however old (`stale` says
    /// which are past their freshness; prices too old to quote are
    /// removed); `missing` the apps the store was asked about and had no
    /// page for; `unresolved` the apps nothing is known about yet, with no
    /// `failure`. A catalog without a cache knows nothing: that is the
    /// default.
    async fn cached_apps(&self, ids: &[AppId], _region: &Region) -> Result<CatalogAnswer> {
        Ok(CatalogAnswer {
            unresolved: ids.to_vec(),
            ..CatalogAnswer::default()
        })
    }

    /// Free-text store search, best match first.
    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>>;

    /// What the store front is featuring right now.
    async fn featured(&self, region: &Region) -> Result<FeaturedLists>;
}

/// Optional price history from an external tracker.
#[async_trait]
pub trait PriceHistoryProvider: Send + Sync {
    /// `Ok(None)` when the tracker does not know the app.
    async fn price_history(&self, app: AppId, region: &Region) -> Result<Option<PriceHistory>>;
}

/// Persistence of user memories and of what we recommended to them.
///
/// Every method is scoped to one user; implementations must never return
/// or modify another user's rows.
#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// Lists memories, newest first.
    async fn list(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>>;

    async fn get(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>>;

    /// Saves a memory. Memories are "on the same subject" when their
    /// rules have the same [`crate::memory::Rule::dedup_key`] (for notes:
    /// the same text, ignoring ASCII case).
    ///
    /// - A lasting memory (no `expires_at`) replaces every existing memory
    ///   on its subject.
    /// - A temporary memory never replaces a lasting one, nor a temporary
    ///   one that expires later: it is stored alongside and, being newer,
    ///   takes precedence while it is live. It replaces temporary memories
    ///   that expire no later than it does.
    ///
    /// [`SavedMemory::replaced`] names a memory that was really removed
    /// (the lasting one if several were), or `None`.
    ///
    /// Memories past their expiry do not count toward the limit.
    ///
    /// Fails with [`crate::Error::InvalidInput`] when the text is invalid
    /// or the user is at [`crate::memory::MAX_MEMORIES_PER_USER`].
    async fn save(&self, user: SteamId, memory: NewMemory) -> Result<SavedMemory>;

    /// Applies a patch; `Ok(None)` when the id does not exist.
    async fn update(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>>;

    /// Deletes one memory; returns the deleted memory if it existed.
    async fn delete(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>>;

    /// Deletes every memory and the recommendation log of a user.
    /// Returns how many memories were removed.
    async fn delete_all(&self, user: SteamId) -> Result<u64>;

    async fn log_recommendations(
        &self,
        user: SteamId,
        entries: &[RecommendationLogEntry],
    ) -> Result<()>;

    /// Log entries at or after `since`, newest first.
    async fn recommendations_since(
        &self,
        user: SteamId,
        since: UnixSeconds,
    ) -> Result<Vec<RecommendationLogEntry>>;
}

/// A value read from a [`KeyValueCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    /// The cached JSON document.
    pub value: String,
    pub stored_at: UnixSeconds,
    pub expires_at: UnixSeconds,
}

impl CacheEntry {
    pub fn is_fresh(&self, now: UnixSeconds) -> bool {
        self.expires_at > now
    }
}

/// A persistent cache of JSON documents, shared by all users.
///
/// Only public, non-personal data may be stored here (store pages, tags,
/// price history). Entries past their expiry are still returned, so callers
/// can serve stale data when the upstream is down; check
/// [`CacheEntry::is_fresh`].
#[async_trait]
pub trait KeyValueCache: Send + Sync {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<CacheEntry>>;

    /// Reads many keys of one namespace; missing keys are absent from the result.
    async fn get_many(&self, namespace: &str, keys: &[String])
    -> Result<Vec<(String, CacheEntry)>>;

    async fn put(&self, namespace: &str, key: &str, value: &str, ttl_seconds: u64) -> Result<()>;

    /// Writes many `(key, value)` pairs of one namespace with one TTL.
    async fn put_many(
        &self,
        namespace: &str,
        entries: &[(String, String)],
        ttl_seconds: u64,
    ) -> Result<()>;

    /// Removes entries that expired more than `grace_seconds` ago.
    async fn purge_expired(&self, grace_seconds: u64) -> Result<u64>;
}

/// Source of the current time, injectable for tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> UnixSeconds;
}

/// The wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> UnixSeconds {
        jiff::Timestamp::now().as_second()
    }
}
