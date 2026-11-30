//! Ports: the traits through which the domain reaches the outside world.
//!
//! `steam-mcp-client` implements the Steam-facing ports over HTTP,
//! `steam-mcp-storage` implements the persistence ports on SQLite, and
//! tests implement them with in-memory fakes.
//!
//! All ports are object safe and are passed around as `Arc<dyn Port>`.

use async_trait::async_trait;

use crate::Result;
use crate::ids::{AppId, SteamId};
use crate::memory::{
    Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory, RecommendationLogEntry, SavedMemory,
};
use crate::model::{
    AchievementProgress, FeaturedLists, OwnedGame, PlayerSummary, PriceHistory, Region, SearchHit,
    StoreApp, UnixSeconds, WishlistItem,
};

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

/// Public store data.
#[async_trait]
pub trait Catalog: Send + Sync {
    /// Details for many apps at once. Unknown or delisted ids are simply
    /// absent from the result; order is not guaranteed.
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<Vec<StoreApp>>;

    /// Details for one app, `Ok(None)` when it does not exist.
    async fn app(&self, id: AppId, region: &Region) -> Result<Option<StoreApp>> {
        Ok(self.apps(&[id], region).await?.into_iter().next())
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
