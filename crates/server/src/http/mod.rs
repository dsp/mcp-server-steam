//! The HTTP transport: one stateless JSON endpoint behind layered checks.
//!
//! ```text
//! request ─▶ deadline ─▶ origin check ─┬─▶ GET  /healthz
//!                                      └─▶ auth ─▶ rmcp ─▶ SteamMcpServer
//!                                                  (Host allow-list, body limit,
//!                                                   protocol headers, POST only)
//! ```
//!
//! Every request stands alone: no sessions, no `GET` stream, no server
//! state between requests. That is what lets the server run behind a load
//! balancer or scale to zero, and it is all protocol 2026-07-28 needs.
//! A plain JSON body answers each request; rmcp switches to an event
//! stream by itself only when a handler sends progress before its result.

pub mod auth;
pub mod origin;

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use http::{StatusCode, header};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::auth::AuthMode;
use self::origin::{Origin, OriginPolicy, PublicUrl};
use crate::server::SteamMcpServer;

/// Path of the MCP endpoint.
pub const MCP_PATH: &str = "/mcp";
/// Path of the liveness probe.
pub const HEALTH_PATH: &str = "/healthz";

/// Largest accepted request body. Tool calls are a few hundred bytes; a
/// megabyte leaves room for any honest client and none for abuse.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;

/// How long one request may take. A full taste analysis of a large library
/// is the slowest thing the server does and stays well under this.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long in-flight requests get to finish after a shutdown signal.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Everything the HTTP transport needs to know.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Address to listen on.
    pub listen: SocketAddr,
    /// The URL clients use to reach the server, when it differs from the
    /// listen address (reverse proxy, tunnel). Its host is accepted in
    /// `Host`, its origin in `Origin`.
    pub public_url: Option<PublicUrl>,
    /// How requests are authenticated.
    pub auth: AuthMode,
    /// Browser origins allowed to call the server, besides `public_url`.
    pub allowed_origins: Vec<Origin>,
    /// The operator accepted serving without authentication on an address
    /// other machines can reach.
    pub allow_unauthenticated_remote: bool,
    /// Upper bound for one request, including a streamed response.
    pub request_timeout: Duration,
    /// Largest accepted request body, in bytes.
    pub max_body_bytes: usize,
}

impl HttpConfig {
    /// A configuration with the default limits, no public URL and no extra
    /// origins.
    pub fn new(listen: SocketAddr, auth: AuthMode) -> Self {
        HttpConfig {
            listen,
            public_url: None,
            auth,
            allowed_origins: Vec::new(),
            allow_unauthenticated_remote: false,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Checks that this configuration is safe to serve.
    pub fn validate(&self) -> Result<(), UnauthenticatedExposure> {
        check_exposure(
            self.listen,
            self.auth.authenticates(),
            self.allow_unauthenticated_remote,
        )
    }
}

/// The server would hand one user's data to anyone who can reach it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "refusing to serve without authentication on {listen}: anyone who can reach that address \
     could read the configured user's library and memories. Listen on a loopback address \
     (127.0.0.1), use --auth token, or pass --i-understand-no-auth if something in front of \
     this server authenticates"
)]
pub struct UnauthenticatedExposure {
    pub listen: SocketAddr,
}

/// Unauthenticated serving is allowed on loopback only, unless the
/// operator explicitly accepts the risk.
pub fn check_exposure(
    listen: SocketAddr,
    authenticated: bool,
    acknowledged: bool,
) -> Result<(), UnauthenticatedExposure> {
    if authenticated || acknowledged || listen.ip().is_loopback() {
        Ok(())
    } else {
        Err(UnauthenticatedExposure { listen })
    }
}

/// The `Host` values rmcp accepts: loopback names always (health checks,
/// local clients), the public URL's host, and the specific address the
/// server listens on. Anything else is treated as DNS rebinding.
fn allowed_hosts(config: &HttpConfig) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    if let Some(url) = &config.public_url {
        hosts.push(url.host_header());
    }
    let ip = config.listen.ip();
    if !ip.is_loopback() && !ip.is_unspecified() {
        hosts.push(ip.to_string());
    }
    hosts
}

/// The server as an axum router: `POST /mcp` and `GET /healthz`.
///
/// `server` should be built with the [`crate::Identity`] that
/// [`AuthMode::identity`] gives for `config.auth`. The router does not
/// check [`HttpConfig::validate`]; [`serve`] does.
pub fn router(server: SteamMcpServer, config: HttpConfig) -> Router {
    build_router(server, &config, CancellationToken::new())
}

fn build_router(
    server: SteamMcpServer,
    config: &HttpConfig,
    shutdown: CancellationToken,
) -> Router {
    let mcp_config = StreamableHttpServerConfig::default()
        // No sessions for anyone: legacy peers are served statelessly too.
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // Reject requests without protocol version metadata up front. Legacy
        // clients never send it, so the check is off when they are welcome.
        .with_stateless_protocol_metadata_required(!server.accepts_legacy_protocol())
        .with_allowed_hosts(allowed_hosts(config))
        .with_max_request_body_bytes(config.max_body_bytes)
        .with_cancellation_token(shutdown);
    let mcp = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        mcp_config,
    );
    let protected =
        Router::new()
            .route_service(MCP_PATH, mcp)
            .layer(middleware::from_fn_with_state(
                Arc::new(config.auth.clone()),
                auth::authenticate,
            ));
    let origins = OriginPolicy::new(config.public_url.as_ref(), &config.allowed_origins);
    // Layers added later run earlier: deadline first, then the origin check.
    Router::new()
        .route(HEALTH_PATH, get(health))
        .merge(protected)
        .layer(middleware::from_fn_with_state(
            Arc::new(origins),
            origin::check_origin,
        ))
        .layer(middleware::from_fn_with_state(
            config.request_timeout,
            enforce_deadline,
        ))
}

/// Liveness probe. Says nothing about Steam or any user: it answers
/// unauthenticated callers.
async fn health() -> Response {
    const BODY: &str = concat!(
        "{\"status\":\"ok\",\"name\":\"mcp-server-steam\",\"version\":\"",
        env!("CARGO_PKG_VERSION"),
        "\"}"
    );
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        BODY,
    )
        .into_response()
}

/// Middleware: bounds how long a request may take, and logs its outcome.
///
/// The deadline covers the whole exchange. Until the response starts, an
/// expired deadline answers `504` and drops the handler, which rmcp turns
/// into a cancellation of the tool call. A response that streams (progress
/// notifications) is cut off at the same deadline, so a stalled handler
/// cannot hold a connection open indefinitely.
///
/// Only method, path, status and duration are logged; never headers.
async fn enforce_deadline(State(limit): State<Duration>, request: Request, next: Next) -> Response {
    let started = Instant::now();
    let deadline = started + limit;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = match tokio::time::timeout_at(deadline, next.run(request)).await {
        Ok(response) => end_stream_at(response, deadline),
        Err(_) => {
            tracing::warn!(%method, path, "request exceeded the time limit");
            (
                StatusCode::GATEWAY_TIMEOUT,
                "Gateway Timeout: the request took too long and was cancelled.",
            )
                .into_response()
        }
    };
    tracing::debug!(
        %method,
        path,
        status = response.status().as_u16(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "request served"
    );
    response
}

/// Ends an event-stream body at `deadline`. Other bodies are complete in
/// memory already and pass through untouched (keeping `Content-Length`).
fn end_stream_at(response: Response, deadline: Instant) -> Response {
    let streams = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    if !streams {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bounded = body
        .into_data_stream()
        .take_until(tokio::time::sleep_until(deadline));
    Response::from_parts(parts, Body::from_stream(bounded))
}

/// Binds `config.listen` and serves until `shutdown` is cancelled.
///
/// Refuses to start when the configuration would expose a user's data
/// without authentication (see [`check_exposure`]).
pub async fn serve(
    server: SteamMcpServer,
    config: HttpConfig,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    config.validate()?;
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen))?;
    serve_on(listener, server, config, shutdown).await
}

/// Serves on an already bound listener until `shutdown` is cancelled, then
/// lets in-flight requests finish for a short grace period.
pub async fn serve_on(
    listener: TcpListener,
    server: SteamMcpServer,
    config: HttpConfig,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let address = listener
        .local_addr()
        .context("cannot read the listen address")?;
    // The socket that is actually open decides, not what the config claims.
    check_exposure(
        address,
        config.auth.authenticates(),
        config.allow_unauthenticated_remote,
    )?;
    let remote = !address.ip().is_loopback();
    if remote && !config.auth.authenticates() {
        tracing::warn!(%address, "serving WITHOUT authentication on a non-loopback address");
    }
    if remote && config.public_url.is_none() {
        tracing::warn!(
            "no --public-url set: clients must use the listen address or localhost as host name, \
             other Host headers are rejected"
        );
    }
    tracing::info!(
        auth = config.auth.name(),
        public_url = config.public_url.as_ref().map(tracing::field::display),
        legacy_protocol = server.accepts_legacy_protocol(),
        "MCP endpoint ready at http://{address}{MCP_PATH}"
    );

    // rmcp aborts in-flight requests when its token is cancelled, so it does
    // not get the shutdown signal itself: requests may finish during the
    // grace period, and whatever is left is cut off when this function ends.
    let hard_stop = CancellationToken::new();
    let _cut_off_on_return = hard_stop.clone().drop_guard();
    let app = build_router(server, &config, hard_stop);
    let serving = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .into_future();
    let grace_expired = async {
        shutdown.cancelled().await;
        tokio::time::sleep(SHUTDOWN_GRACE).await;
    };
    tokio::select! {
        result = serving => result.context("the HTTP server failed"),
        () = grace_expired => {
            tracing::warn!("shutting down with requests still in flight");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(listen: &str) -> HttpConfig {
        HttpConfig::new(listen.parse().expect("address"), AuthMode::None)
    }

    #[test]
    fn unauthenticated_serving_is_loopback_only() {
        assert!(config("127.0.0.1:8080").validate().is_ok());
        assert!(config("[::1]:8080").validate().is_ok());
        for exposed in ["0.0.0.0:8080", "192.168.1.20:8080", "[::]:8080"] {
            let error = config(exposed).validate().expect_err("refused");
            let message = error.to_string();
            assert!(message.contains(exposed), "{message}");
            assert!(message.contains("--i-understand-no-auth"), "{message}");
            assert!(message.contains("--auth token"), "{message}");
        }
        let mut acknowledged = config("0.0.0.0:8080");
        acknowledged.allow_unauthenticated_remote = true;
        assert!(acknowledged.validate().is_ok());
        assert!(check_exposure("0.0.0.0:8080".parse().expect("address"), true, false).is_ok());
    }

    #[test]
    fn host_allow_list_follows_public_url_and_listen_address() {
        assert_eq!(
            allowed_hosts(&config("127.0.0.1:8080")),
            ["localhost", "127.0.0.1", "::1"]
        );
        // A wildcard address is not a name anyone can send as Host.
        assert_eq!(
            allowed_hosts(&config("0.0.0.0:8080")),
            ["localhost", "127.0.0.1", "::1"]
        );
        let mut public = config("192.168.1.20:8080");
        public.public_url = Some("https://steam.example.com".parse().expect("url"));
        assert_eq!(
            allowed_hosts(&public),
            [
                "localhost",
                "127.0.0.1",
                "::1",
                "steam.example.com",
                "192.168.1.20"
            ]
        );
        public.public_url = Some("http://steam.example.com:8443".parse().expect("url"));
        assert!(allowed_hosts(&public).contains(&"steam.example.com:8443".to_owned()));
    }
}
