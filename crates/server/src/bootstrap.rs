//! The composition root: where the server meets the outside world.
//!
//! Everything else in this crate works against [`Advisor`] and never learns
//! what is behind it. This module is the one place that builds the real
//! thing from a [`Config`]: Steam and price clients, storage under
//! `config.data_dir`, the advisor on top, and the configured account as a
//! [`SteamId`] (a vanity name costs one Steam Web API call, made here, once).

use std::sync::Arc;

use steam_mcp_core::SteamId;
use steam_mcp_core::advisor::Advisor;

use crate::config::Config;

/// What the outside world contributes to a running server.
pub struct Backend {
    /// The domain service, wired to Steam and to local storage.
    pub advisor: Arc<dyn Advisor>,
    /// The configured account, with a vanity name already resolved.
    pub user: SteamId,
}

/// Builds the backend for `config`.
///
/// The client, storage and advisor crates are developed alongside this one
/// and are joined here when the workspace is integrated. Until then the
/// binary validates its configuration and stops with this explanation.
pub async fn build_services(config: &Config) -> anyhow::Result<Backend> {
    anyhow::bail!(
        "this build of mcp-server-steam is not connected to Steam yet: the Steam client, storage \
         and advisor are wired together in `bootstrap::build_services` when the workspace is \
         integrated. The configuration is valid (account {:?}, data directory {})",
        config.user,
        config.data_dir.display()
    )
}
