//! The composition root: where the server meets the outside world.
//!
//! Everything else in this crate works against [`Advisor`] and never learns
//! what is behind it. This module is the one place that builds the real
//! thing from a [`Config`]: Steam and price clients, storage under
//! `config.data_dir`, the advisor on top, and the configured account as a
//! [`SteamId`] (a vanity name costs one Steam Web API call, made here, once).

use std::sync::Arc;

use anyhow::Context;
use steam_mcp_client::SteamClients;
use steam_mcp_core::advisor::Advisor;
use steam_mcp_core::ports::{Clock, KeyValueCache, MemoryStore, PlayerData, SystemClock};
use steam_mcp_core::{AdvisorConfig, SteamAdvisor, SteamId};
use steam_mcp_storage::{AuthStore, Database, SqliteAuthStore, SqliteCache, SqliteMemoryStore};

use crate::config::{Config, UserRef};

/// File name of the SQLite database inside the data directory.
const DATABASE_FILE: &str = "steam.db";

/// What the outside world contributes to a running server.
pub struct Backend {
    /// The domain service, wired to Steam and to local storage.
    pub advisor: Arc<dyn Advisor>,
    /// The configured account, with a vanity name already resolved.
    pub user: SteamId,
    /// Account data straight from Steam, for the sign-in flow.
    pub players: Arc<dyn PlayerData>,
    /// OAuth clients, codes and tokens.
    pub auth_store: Arc<dyn AuthStore>,
    /// Kept so the maintenance task can purge expired rows.
    pub memory_store: Arc<SqliteMemoryStore>,
    /// Kept so the maintenance task can purge expired rows.
    pub cache: Arc<SqliteCache>,
    pub clock: Arc<dyn Clock>,
}

/// Builds the backend for `config`: opens (or creates) the database, wires
/// the Steam clients to its cache, and resolves the configured account.
pub async fn build_services(config: &Config) -> anyhow::Result<Backend> {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    let database_path = config.data_dir.join(DATABASE_FILE);
    let database = Database::open(&database_path, clock.clone())
        .await
        .with_context(|| format!("cannot open the database at {}", database_path.display()))?;
    let memory_store = Arc::new(SqliteMemoryStore::new(database.clone()));
    let cache = Arc::new(SqliteCache::new(database.clone()));
    let auth_store: Arc<dyn AuthStore> = Arc::new(SqliteAuthStore::new(database));

    let shared_cache: Arc<dyn KeyValueCache> = cache.clone();
    let clients = SteamClients::builder(shared_cache, clock.clone())
        .steam_api_key(config.steam_api_key.as_ref().map(|key| key.expose()))
        .itad_api_key(config.itad_api_key.as_ref().map(|key| key.expose()))
        .build()
        .context("cannot set up the Steam clients")?;

    let user = resolve_user(&config.user, clients.players.as_ref()).await?;

    let memories: Arc<dyn MemoryStore> = memory_store.clone();
    let advisor: Arc<dyn Advisor> = Arc::new(SteamAdvisor::new(
        clients.players.clone(),
        clients.catalog,
        clients.price_history,
        memories,
        clock.clone(),
        AdvisorConfig {
            default_region: config.region.clone(),
            ..AdvisorConfig::default()
        },
    ));

    Ok(Backend {
        advisor,
        user,
        players: clients.players,
        auth_store,
        memory_store,
        cache,
        clock,
    })
}

/// Turns the configured account reference into a steamid64. A vanity name
/// costs one Steam Web API call, made once at startup so that a typo fails
/// here with a clear message instead of on the first tool call.
async fn resolve_user(user: &UserRef, players: &dyn PlayerData) -> anyhow::Result<SteamId> {
    match user {
        UserRef::Id(id) => Ok(*id),
        UserRef::Vanity(name) => players
            .resolve_vanity(name)
            .await
            .with_context(|| format!("cannot resolve the Steam vanity name `{name}`"))?
            .with_context(|| {
                format!(
                    "no Steam profile is named `{name}`; set STEAM_ID to the 17-digit steamid64 \
                     instead"
                )
            }),
    }
}
