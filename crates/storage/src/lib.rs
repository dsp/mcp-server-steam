//! SQLite persistence for mcp-server-steam.
//!
//! One [`Database`] file holds everything the server keeps:
//!
//! - [`SqliteMemoryStore`]: the long-term memories of each user and the log
//!   of what was recommended to them (`steam_mcp_core::ports::MemoryStore`);
//! - [`SqliteCache`]: the shared cache of public store data
//!   (`steam_mcp_core::ports::KeyValueCache`);
//! - [`SqliteAuthStore`]: the state of the embedded OAuth authorization
//!   server used in HTTP mode ([`AuthStore`]).
//!
//! The stores are thin handles on a cloned [`Database`]:
//!
//! ```no_run
//! # async fn example() -> steam_mcp_core::Result<()> {
//! use std::sync::Arc;
//! use steam_mcp_core::ports::SystemClock;
//! use steam_mcp_storage::{Database, SqliteAuthStore, SqliteCache, SqliteMemoryStore};
//!
//! let db = Database::open("data/steam-mcp.db", Arc::new(SystemClock)).await?;
//! let memories = SqliteMemoryStore::new(db.clone());
//! let cache = SqliteCache::new(db.clone());
//! let auth = SqliteAuthStore::new(db.clone());
//! # Ok(())
//! # }
//! ```
//!
//! Time always comes from the clock given to [`Database::open`], so tests
//! can move it.
//!
//! # Maintenance
//!
//! Nothing here deletes lapsed rows on its own. The server is expected to
//! call [`Database::purge_all`] periodically (every few minutes is plenty);
//! it covers every table that has an expiry, is cheap, and deletes a
//! bounded number of rows per call. The per-store methods
//! ([`SqliteMemoryStore::purge`], [`AuthStore::purge_expired`],
//! `KeyValueCache::purge_expired`) remain for callers that want one store
//! only.

mod auth;
mod cache;
mod db;
mod id;
mod memory;
mod secret;

#[cfg(any(test, feature = "testing"))]
pub use auth::memory::InMemoryAuthStore;
pub use auth::sqlite::SqliteAuthStore;
pub use auth::{
    AuthPurge, AuthStore, AuthorizationCode, CLIENT_EVICTION_GRACE_SECONDS,
    CLIENT_IDLE_EVICTION_SECONDS, CLIENT_REGISTRATION_SERVICE, ClientRegistration, CodeRedemption,
    DEFAULT_MAX_OAUTH_CLIENTS, MAX_CLIENT_ID_BYTES, MAX_CLIENT_NAME_BYTES,
    MAX_CODE_CHALLENGE_BYTES, MAX_CSRF_SECRET_BYTES, MAX_ID_BYTES, MAX_REDIRECT_URI_BYTES,
    MAX_REDIRECT_URIS, MAX_RESOURCE_BYTES, MAX_SCOPE_BYTES, MAX_STATE_BYTES, NewAuthorizationCode,
    NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient, PURGE_BATCH_ROWS,
    PendingAuthorization, REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome,
    SuccessorToken, TokenIssue, TokenKind, TokenRecord,
};
pub use cache::{
    DEFAULT_CACHE_PURGE_GRACE_SECONDS, MAX_CACHE_KEY_BYTES, MAX_CACHE_VALUE_BYTES, SqliteCache,
};
pub use db::{Database, DeletedUser, PurgePolicy, PurgeReport, SCHEMA_VERSION};
pub use memory::{
    DEFAULT_EXPIRED_MEMORY_GRACE_SECONDS, DEFAULT_RECOMMENDATION_LOG_RETENTION_SECONDS,
    MAX_MEMORY_RULE_BYTES, MemoryPurge, MemoryRetention, SqliteMemoryStore,
};
pub use secret::SecretHash;
