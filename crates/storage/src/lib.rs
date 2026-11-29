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
//! can move it. Nothing here deletes lapsed rows on its own; a maintenance
//! task is expected to call [`SqliteMemoryStore::purge`],
//! [`AuthStore::purge_expired`] and
//! `KeyValueCache::purge_expired` periodically.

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
    AuthPurge, AuthStore, AuthorizationCode, CodeRedemption, DEFAULT_MAX_OAUTH_CLIENTS,
    NewAuthorizationCode, NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient,
    PendingAuthorization, REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome,
    SuccessorToken, TokenIssue, TokenKind, TokenRecord,
};
pub use cache::SqliteCache;
pub use db::{Database, DeletedUser, SCHEMA_VERSION};
pub use memory::{MemoryPurge, MemoryRetention, SqliteMemoryStore};
pub use secret::SecretHash;
