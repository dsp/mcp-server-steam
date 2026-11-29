//! The stdio transport: one client, newline-delimited JSON-RPC on
//! stdin/stdout.
//!
//! stdout belongs to the protocol. Everything else the process says goes to
//! stderr through `tracing`.

use anyhow::Context;
use rmcp::model::ErrorCode;
use rmcp::service::ServerInitializeError;
use rmcp::transport::IntoTransport;
use rmcp::{RoleServer, ServiceExt};
use tokio_util::sync::CancellationToken;

use crate::server::SteamMcpServer;

/// Serves `server` on stdin/stdout until the client closes the stream or
/// `shutdown` is cancelled.
pub async fn serve_stdio(
    server: SteamMcpServer,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    serve_transport(server, rmcp::transport::stdio(), shutdown).await
}

/// Serves `server` on any rmcp transport (stdio, or an in-memory pipe in
/// tests) with the lifecycle handling a command line server needs.
pub async fn serve_transport<T, E, A>(
    server: SteamMcpServer,
    transport: T,
    shutdown: CancellationToken,
) -> anyhow::Result<()>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let legacy = server.accepts_legacy_protocol();
    let started = tokio::select! {
        started = server.serve_with_ct(transport, shutdown.clone()) => started,
        () = shutdown.cancelled() => return Ok(()),
    };
    let running = match started {
        Ok(running) => running,
        // Clients probe with `server/discover` on a process of its own and
        // close it before sending anything else. That is a normal exit.
        Err(ServerInitializeError::ConnectionClosed(_) | ServerInitializeError::Cancelled) => {
            tracing::debug!("the client disconnected before its first request");
            return Ok(());
        }
        Err(ServerInitializeError::InitializeFailed(error))
            if error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION && !legacy =>
        {
            anyhow::bail!(
                "the client asked for an MCP revision this server does not speak by default \
                 ({}). Update the client to MCP 2026-07-28, or start the server with \
                 --legacy-protocol (MCP_LEGACY_PROTOCOL=1) to accept older revisions",
                error.message
            );
        }
        Err(error) => return Err(error).context("the MCP session could not be started"),
    };
    let reason = running
        .waiting()
        .await
        .context("the MCP session ended abnormally")?;
    tracing::debug!(?reason, "the MCP session ended");
    Ok(())
}
