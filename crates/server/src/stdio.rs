//! The stdio transport: one client, newline-delimited JSON-RPC on
//! stdin/stdout.
//!
//! stdout belongs to the protocol. Everything else the process says goes to
//! stderr through `tracing`.

use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::Context;
use rmcp::model::ErrorCode;
use rmcp::service::ServerInitializeError;
use rmcp::transport::IntoTransport;
use rmcp::{RoleServer, ServiceExt};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, BufReader, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::server::SteamMcpServer;

/// How long a call in flight may still finish after the client closed its
/// end. Long enough for `echo request | server` to print its answer, short
/// enough that a closed client does not leave a process working for
/// minutes on a result nobody will read.
pub const EOF_GRACE: Duration = Duration::from_secs(2);

/// Serves `server` on stdin/stdout until the client closes the stream or
/// `shutdown` is cancelled.
pub async fn serve_stdio(
    server: SteamMcpServer,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    serve_io(server, tokio::io::stdin(), tokio::io::stdout(), shutdown).await
}

/// Serves `server` on a pair of byte streams carrying newline-delimited
/// JSON-RPC, with the two things a process on stdio owes its client beyond
/// what the SDK does:
///
/// - whatever arrives before the first request and is not a request
///   (a stray notification, a response to nothing) is skipped. The SDK
///   treats it as a failed handshake and ends the process;
/// - when the client closes its end, work in flight gets [`EOF_GRACE`] to
///   finish and is then cancelled. The SDK waits for it, however long.
pub async fn serve_io<R, W>(
    server: SteamMcpServer,
    reader: R,
    writer: W,
    shutdown: CancellationToken,
) -> anyhow::Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let mut reader = BufReader::new(reader);
    let first = tokio::select! {
        first = first_request(&mut reader) => first.context("reading from the client failed")?,
        () = shutdown.cancelled() => return Ok(()),
    };
    let Some(first) = first else {
        // Not an error, but worth a line: a container started without
        // `-i`, or one that was meant to serve HTTP, ends here at once and
        // would otherwise say nothing about why.
        tracing::info!(
            "stdin was closed before a request arrived, so there is nothing to serve and the \
             server stops. The stdio transport needs a client on stdin (docker: `run -i`). To \
             serve HTTP instead, start `mcp-server-steam http`"
        );
        return Ok(());
    };

    let session = shutdown.child_token();
    let closed = CancellationToken::new();
    let input = EofSignal {
        inner: std::io::Cursor::new(first.into_bytes()).chain(reader),
        closed: closed.clone(),
    };
    let watchdog = tokio::spawn({
        let session = session.clone();
        async move {
            closed.cancelled().await;
            tokio::time::sleep(EOF_GRACE).await;
            tracing::debug!("the client closed its end; cancelling work in flight");
            session.cancel();
        }
    });
    let outcome = serve_transport(server, (input, writer), session).await;
    watchdog.abort();
    outcome
}

/// Reads lines until one is a request, and returns it with its line break.
/// `None` when the stream ends first. A line that is a notification or a
/// response is dropped; anything else (a request, or something the SDK
/// should answer with a parse error) is handed on.
async fn first_request<R>(reader: &mut BufReader<R>) -> std::io::Result<Option<String>>
where
    R: AsyncRead + Unpin,
{
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(serde_json::Value::Object(message))
                if !(message.contains_key("method") && message.contains_key("id")) =>
            {
                tracing::debug!("skipping a message that came before the first request");
            }
            _ => return Ok(Some(line)),
        }
    }
}

/// A reader that says when its stream has ended.
struct EofSignal<R> {
    inner: R,
    closed: CancellationToken,
}

impl<R: AsyncRead + Unpin> AsyncRead for EofSignal<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        let ended = match &poll {
            Poll::Ready(Ok(())) => buf.filled().len() == before && buf.remaining() > 0,
            Poll::Ready(Err(_)) => true,
            Poll::Pending => false,
        };
        if ended {
            self.closed.cancel();
        }
        poll
    }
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
                "the client asked for an MCP revision this server was told not to accept \
                 ({}). The server runs with --strict-protocol (MCP_STRICT_PROTOCOL), which \
                 accepts MCP 2026-07-28 only. Remove that option to accept older revisions, \
                 or update the client",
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
