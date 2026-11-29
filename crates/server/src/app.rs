//! The process: logging, signals, and running the configured transport.

use std::sync::Arc;

use anyhow::Context;
use steam_mcp_core::ports::SystemClock;
use tokio_util::sync::CancellationToken;

use crate::bootstrap::{self, Backend};
use crate::config::{Config, LogLevel, Transport};
use crate::identity::Identity;
use crate::server::{Services, SteamMcpServer};
use crate::{http, stdio};

/// Sends logs to stderr. stdout is never written to: on the stdio
/// transport it carries the protocol.
///
/// Returns an error when a global subscriber is already installed.
pub fn init_logging(level: LogLevel) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::from(level))
        .try_init()
        .map_err(|error| anyhow::anyhow!("cannot install the logger: {error}"))
}

/// A token that is cancelled on SIGINT (Ctrl-C) or SIGTERM, which is what
/// `docker stop` and process managers send.
///
/// Must be called inside a Tokio runtime.
pub fn shutdown_on_signals() -> anyhow::Result<CancellationToken> {
    let token = CancellationToken::new();
    let trigger = token.clone();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?;
        let mut interrupt = signal(SignalKind::interrupt()).context("cannot listen for SIGINT")?;
        tokio::spawn(async move {
            tokio::select! {
                _ = terminate.recv() => tracing::info!("received SIGTERM, shutting down"),
                _ = interrupt.recv() => tracing::info!("received SIGINT, shutting down"),
            }
            trigger.cancel();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::info!("received Ctrl-C, shutting down");
        }
        trigger.cancel();
    });
    Ok(token)
}

/// Builds the backend and serves the configured transport until the client
/// leaves (stdio) or a shutdown signal arrives.
pub async fn run(config: Config) -> anyhow::Result<()> {
    if config.steam_api_key.is_none() {
        tracing::warn!(
            "STEAM_API_KEY is not set: library, play history and wishlist tools will report \
             that they are not configured"
        );
    }
    let Backend { advisor, user, .. } = bootstrap::build_services(&config).await?;
    let shutdown = shutdown_on_signals()?;
    let server = |identity: Identity| {
        SteamMcpServer::new(Services {
            advisor,
            identity,
            clock: Arc::new(SystemClock),
        })
        .accept_legacy_protocol(config.legacy_protocol)
    };
    match config.transport {
        Transport::Stdio => {
            // Nothing to authenticate on a pipe: the configured account acts.
            stdio::serve_stdio(server(Identity::single_user(user)), shutdown).await
        }
        Transport::Http(settings) => {
            let http_config = settings.into_http_config(user);
            let server = server(http_config.auth.identity(user));
            http::serve(server, http_config, shutdown).await
        }
    }
}
