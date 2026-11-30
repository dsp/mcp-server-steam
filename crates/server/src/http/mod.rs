//! The HTTP transport: one stateless JSON endpoint behind layered checks.
//!
//! ```text
//! connection ─▶ cap on connections, header timeout, header size limit
//! request ─▶ deadline ─▶ caller address ─▶ cap per caller ─┬─▶ origin check ─┬─▶ GET  /healthz, GET /
//!                                                          │                 └─▶ gzip ─▶ auth ─▶ body deadline ─▶ Host check ─▶ rmcp ─▶ SteamMcpServer
//!                                                          │                     (Host allow-list again, body
//!                                                          │                      limit, protocol headers, POST only)
//!                                                          └─▶ OAuth endpoints (`--auth oauth` only, see `oauth`)
//! ```
//!
//! The cap per caller exists only when a proxy reports who the caller is
//! (see [`admission`]).
//!
//! Every request stands alone: no sessions, no `GET` stream, no server
//! state between requests. That is what lets the server run behind a load
//! balancer or scale to zero, and it is all protocol 2026-07-28 needs.
//! A plain JSON body answers each request; rmcp switches to an event
//! stream by itself only when a handler sends progress before its result.
//!
//! The server speaks plain HTTP. On the internet it belongs behind a
//! reverse proxy that terminates TLS.

pub mod admission;
pub mod auth;
pub mod client_ip;
pub mod host;
pub mod oauth;
pub mod origin;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use http::{HeaderMap, Method, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_http::compression::CompressionLayer;

use self::admission::{InFlight, RefusalSummary};
use self::auth::AuthMode;
use self::client_ip::ClientIpSource;
use self::origin::{Origin, OriginPolicy, PublicUrl};
use crate::server::SteamMcpServer;

/// Path of the MCP endpoint.
pub const MCP_PATH: &str = "/mcp";
/// Path of the liveness probe.
pub const HEALTH_PATH: &str = "/healthz";
/// Path that says what this server is, for somebody who opens its address
/// in a browser.
pub const ABOUT_PATH: &str = "/";

/// Largest accepted request body. Tool calls are a few hundred bytes; a
/// megabyte leaves room for any honest client and none for abuse.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;

/// How long one request may take. A full taste analysis of a large library
/// is the slowest thing the server does and stays well under this.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Connections served at once. Each costs a task and a small buffer; the
/// cap keeps what an unauthenticated peer can hold open bounded.
pub const DEFAULT_MAX_CONNECTIONS: usize = 1_024;

/// How long a client has to send a complete request head, and how long a
/// kept-alive connection may sit idle before its next one. Without this a
/// peer can hold a connection open for ever by sending nothing, or one
/// byte at a time.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest request head (request line and headers) that is read. Far more
/// than any client sends, far less than hyper's default of about 400 KiB,
/// all of which arrives before authentication.
const MAX_HEADER_BYTES: usize = 32 * 1024;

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
    /// The operator accepted serving without authentication where other
    /// machines can reach the server.
    pub allow_unauthenticated_remote: bool,
    /// Upper bound for one request, including a streamed response.
    pub request_timeout: Duration,
    /// Largest accepted request body, in bytes.
    pub max_body_bytes: usize,
    /// Which address a request is counted under by the rate limits.
    pub client_ip: ClientIpSource,
    /// Connections served at once.
    pub max_connections: usize,
    /// Requests one caller address may have in progress at once. Applied
    /// only when `client_ip` tells callers apart.
    pub max_requests_per_caller: usize,
    /// Time allowed for a request head, and for idling between requests.
    pub header_read_timeout: Duration,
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
            client_ip: ClientIpSource::default(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_requests_per_caller: admission::DEFAULT_MAX_REQUESTS_PER_CALLER,
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
        }
    }

    /// Checks that this configuration is safe to serve.
    pub fn validate(&self) -> Result<(), UnauthenticatedExposure> {
        check_exposure(
            self.listen,
            self.public_url.as_ref(),
            self.auth.authenticates(),
            self.allow_unauthenticated_remote,
        )
    }
}

/// The server would hand one user's data to anyone who can reach it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnauthenticatedExposure {
    #[error(
        "refusing to serve without authentication on {listen}: anyone who can reach that address \
         could read the configured user's library and memories. Listen on a loopback address \
         (127.0.0.1), use --auth token or --auth oauth, or pass --i-understand-no-auth if \
         something in front of this server authenticates"
    )]
    Listen { listen: SocketAddr },
    #[error(
        "refusing to serve without authentication behind --public-url {public_url}: a public URL \
         means a proxy or tunnel forwards outside traffic to this server, and anyone who can \
         reach that URL could read the configured user's library and memories. Use --auth token \
         or --auth oauth, or pass --i-understand-no-auth if the proxy itself authenticates"
    )]
    PublicUrl { public_url: String },
}

/// Unauthenticated serving is allowed only where nobody else can reach
/// the server, unless the operator explicitly accepts the risk.
///
/// Two things can expose it: listening on an address other machines can
/// connect to, and a public URL, which says that a reverse proxy or tunnel
/// forwards outside traffic to it even when it listens on loopback.
pub fn check_exposure(
    listen: SocketAddr,
    public_url: Option<&PublicUrl>,
    authenticated: bool,
    acknowledged: bool,
) -> Result<(), UnauthenticatedExposure> {
    if authenticated || acknowledged {
        return Ok(());
    }
    if !listen.ip().is_loopback() {
        return Err(UnauthenticatedExposure::Listen { listen });
    }
    match public_url {
        Some(url) if !url.origin().is_loopback() => Err(UnauthenticatedExposure::PublicUrl {
            public_url: url.to_string(),
        }),
        _ => Ok(()),
    }
}

/// Whether sign-ins happen behind a proxy that does not say who the
/// callers are. The limits per address on starting a sign-in and on
/// registering a client are then limits for everybody, which the operator
/// should know. Only the oauth mode has such limits: with static tokens or
/// without authentication there is no sign-in to slow down.
fn shares_one_caller_address(config: &HttpConfig) -> bool {
    sign_ins_share_one_address(
        matches!(config.auth, AuthMode::OAuth(_)),
        &config.client_ip,
        config.public_url.as_ref(),
    )
}

fn sign_ins_share_one_address(
    has_sign_ins: bool,
    client_ip: &ClientIpSource,
    public_url: Option<&PublicUrl>,
) -> bool {
    has_sign_ins
        && !client_ip.tells_callers_apart()
        && public_url.is_some_and(|url| !url.origin().is_loopback())
}

/// What to tell the operator of a server that other machines can connect
/// to and that has no `--public-url`: which `Host` values are accepted, and
/// the option that accepts the one their clients send.
fn host_advice(address: SocketAddr) -> String {
    let port = address.port();
    if address.ip().is_unspecified() {
        format!(
            "no --public-url is set, so only requests addressed to localhost are accepted. \
             Clients that use this machine's address or name get \"403 Forbidden: Host header \
             is not allowed\". Add --public-url http://<address>:{port} with the address or \
             host name those clients use"
        )
    } else {
        format!(
            "no --public-url is set, so only requests addressed to {} or localhost are \
             accepted. Clients that use a host name get \"403 Forbidden: Host header is not \
             allowed\". For a host name, add --public-url http://<name>:{port}",
            address.ip()
        )
    }
}

/// The `Host` values that are accepted: loopback names always (health
/// checks, local clients), the public URL's host, and the specific address
/// the server listens on. Anything else is treated as DNS rebinding.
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

/// The server as an axum router: `POST /mcp`, `GET /healthz` and, in
/// `oauth` mode, the authorization server's endpoints.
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
    let hosts = allowed_hosts(config);
    let host_rules = Arc::new(host::HostRules::new(&hosts));
    let mcp_config = StreamableHttpServerConfig::default()
        // No sessions for anyone: legacy peers are served statelessly too.
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // Legacy clients never send protocol version metadata, so a request
        // without it is refused up front only when they are not welcome
        // (`--strict-protocol`).
        .with_stateless_protocol_metadata_required(!server.accepts_legacy_protocol())
        .with_allowed_hosts(hosts)
        .with_max_request_body_bytes(config.max_body_bytes)
        .with_cancellation_token(shutdown);
    let mcp = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        mcp_config,
    );
    // Layers added later run earlier. Compression sits outside the auth
    // check and only ever sees its responses; by default it leaves event
    // streams (progress) and tiny bodies alone. A request that is refused
    // by the auth check never has its body read; one that passes (or, with
    // `--auth none`, any) has a deadline for it. The Host check is the
    // innermost: the library would make it at this point too, and louder
    // (see `host`).
    let protected = Router::new()
        .route_service(MCP_PATH, mcp)
        .layer(middleware::from_fn_with_state(host_rules, host::check_host))
        .layer(middleware::from_fn_with_state(
            admission::BODY_READ_TIMEOUT,
            admission::bound_body,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::new(config.auth.clone()),
            auth::authenticate,
        ))
        .layer(CompressionLayer::new());
    let origins = OriginPolicy::new(config.public_url.as_ref(), &config.allowed_origins);
    let mut app = Router::new()
        .route(HEALTH_PATH, get(health))
        // Anything but a GET finds nothing there, as before.
        .route(
            ABOUT_PATH,
            get(about).fallback(|| async { StatusCode::NOT_FOUND }),
        )
        .merge(protected)
        .layer(middleware::from_fn_with_state(
            Arc::new(origins),
            origin::check_origin,
        ));
    // The authorization server has its own rules about origins: its
    // metadata and token endpoints are open to scripts anywhere, and its
    // browser pages check where a form came from themselves.
    if let AuthMode::OAuth(oauth) = &config.auth {
        app = app.merge(oauth.routes());
    }
    // Per caller only when callers can be told apart: otherwise every
    // request counts as the proxy, and the cap would be one for everybody.
    if config.client_ip.tells_callers_apart() {
        app = app.layer(middleware::from_fn_with_state(
            InFlight::new(config.max_requests_per_caller),
            admission::limit_in_flight,
        ));
    }
    app.layer(middleware::from_fn_with_state(
        Arc::new(config.client_ip.clone()),
        client_ip::attribute,
    ))
    .layer(middleware::from_fn_with_state(
        RequestRules {
            time_limit: config.request_timeout,
            auth: config.auth.name(),
            refusals: Arc::new(RefusalSummary::default()),
        },
        enforce_deadline,
    ))
}

/// Liveness probe. Says nothing about Steam, any user or the build: it
/// answers unauthenticated callers.
async fn health() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "{\"status\":\"ok\"}",
    )
        .into_response()
}

/// What somebody sees who opens the server's address in a browser, or
/// asks it with curl whether anything is there: what this is and where MCP
/// is served. Nothing about the configuration, Steam or any user: it
/// answers unauthenticated callers.
async fn about() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        format!(
            "{} {}\nMCP is served at {MCP_PATH}\n",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION")
        ),
    )
        .into_response()
}

/// JSON-RPC error code for a request the server gave up on.
const REQUEST_TIMEOUT_CODE: i32 = -32001;

/// The answer to a request that ran out of time: a JSON-RPC error, so an
/// MCP client can show it like any other. The request id is unknown at
/// this layer (the body belongs to the handler that was cancelled), which
/// JSON-RPC expresses as `null`.
fn timed_out() -> Response {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": REQUEST_TIMEOUT_CODE,
            "message": "Request timed out: the server cancelled it after its time limit.",
        },
    });
    (
        StatusCode::GATEWAY_TIMEOUT,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// What the outermost middleware needs to know.
#[derive(Debug, Clone)]
struct RequestRules {
    time_limit: Duration,
    /// The authentication mode, for the request log.
    auth: &'static str,
    /// Keeps refused requests from filling the log.
    refusals: Arc<RefusalSummary>,
}

/// Longest method or tool name that is logged.
const MAX_LOGGED_NAME_CHARS: usize = 64;

/// Header naming the JSON-RPC method of a request (protocol 2026-07-28).
const MCP_METHOD_HEADER: &str = "mcp-method";
/// Header naming what the method is applied to: for `tools/call`, the tool.
const MCP_NAME_HEADER: &str = "mcp-name";

/// What an MCP request asks for, as far as its headers say and as far as
/// it may be logged.
#[derive(Debug, Clone, PartialEq, Eq)]
struct McpCall {
    /// The JSON-RPC method; `-` when the client did not name it (clients
    /// of older protocol revisions) or sent something that is not one.
    method: String,
    /// The tool, for `tools/call`; `-` otherwise.
    tool: String,
}

impl McpCall {
    /// Reads the routing headers. The body is never looked at: arguments
    /// stay out of the log by construction. The headers come from the
    /// caller, before authentication, so only short values made of
    /// characters that method and tool names use are taken over.
    fn from_headers(headers: &HeaderMap) -> Self {
        let name = |header: &str| {
            headers
                .get(header)
                .and_then(|value| value.to_str().ok())
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= MAX_LOGGED_NAME_CHARS
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-./".contains(&b))
                })
                .map(str::to_owned)
        };
        let method = name(MCP_METHOD_HEADER);
        // For other methods the name is a resource URI or a prompt name,
        // which is nobody's business in a log.
        let tool = (method.as_deref() == Some("tools/call"))
            .then(|| name(MCP_NAME_HEADER))
            .flatten();
        let or_dash = |value: Option<String>| value.unwrap_or_else(|| "-".to_owned());
        McpCall {
            method: or_dash(method),
            tool: or_dash(tool),
        }
    }
}

/// Middleware: bounds how long a request may take, and logs its outcome.
///
/// The deadline covers the whole exchange. Until the response starts, an
/// expired deadline answers `504` and drops the handler, which rmcp turns
/// into a cancellation of the tool call. A response that streams (progress
/// notifications) is cut off at the same deadline, so a stalled handler
/// cannot hold a connection open indefinitely.
///
/// Every MCP request that was let in is logged with one line at `info`:
/// method, tool, status, duration and authentication mode. One that was
/// refused (`401`, `403`, `429`) is logged at `debug`, because anybody can
/// send such requests at any rate; a summary at `info` says at most once a
/// minute how many there were. Other requests are logged at `debug` with
/// their path. Never logged: headers, bodies, the query string (it
/// carries sign-in parameters), tool arguments, tokens and the acting
/// user (the auth middleware logs the SteamID at `debug`).
async fn enforce_deadline(
    State(rules): State<RequestRules>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let deadline = started + rules.time_limit;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let call = (method == Method::POST && path == MCP_PATH)
        .then(|| McpCall::from_headers(request.headers()));
    let response = match tokio::time::timeout_at(deadline, next.run(request)).await {
        Ok(response) => end_stream_at(response, deadline),
        Err(_) => {
            tracing::warn!(%method, path, "request exceeded the time limit");
            timed_out()
        }
    };
    let status = response.status().as_u16();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match call {
        Some(call) if matches!(status, 401 | 403 | 429) => {
            tracing::debug!(
                method = call.method,
                tool = call.tool,
                status,
                elapsed_ms,
                auth = rules.auth,
                "MCP request refused"
            );
            if let Some(refused) = rules.refusals.record(Instant::now()) {
                tracing::info!(
                    refused,
                    "MCP requests were refused (401, 403 or 429). Each is logged at debug level; \
                     this line appears at most once a minute"
                );
            }
        }
        Some(call) => tracing::info!(
            method = call.method,
            tool = call.tool,
            status,
            elapsed_ms,
            auth = rules.auth,
            "MCP request"
        ),
        None => tracing::debug!(%method, path, status, elapsed_ms, "request served"),
    }
    response
}

/// Ends an event-stream body at `deadline`. Other bodies are complete in
/// memory already and pass through untouched (keeping `Content-Length`).
fn end_stream_at(response: Response, deadline: Instant) -> Response {
    if !admission::is_event_stream(&response) {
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
///
/// Connections are served by hyper directly rather than through
/// `axum::serve`, which offers no limits: here at most
/// `config.max_connections` are open at once, a request head has to
/// arrive within `config.header_read_timeout` (which also ends idle
/// kept-alive connections), and a head larger than 32 KiB is refused.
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
        config.public_url.as_ref(),
        config.auth.authenticates(),
        config.allow_unauthenticated_remote,
    )?;
    let remote = !address.ip().is_loopback();
    if !config.auth.authenticates() && (remote || config.public_url.is_some()) {
        tracing::warn!(%address, "serving WITHOUT authentication where other machines can reach it");
    }
    if remote && config.public_url.is_none() {
        tracing::warn!("{}", host_advice(address));
    }
    if shares_one_caller_address(&config) {
        tracing::warn!(
            "NO --client-ip-header IS SET BEHIND A PUBLIC URL. Every request reaches this server \
             from the proxy's address, so all callers share one rate limit budget: anybody can \
             use up what is allowed per minute for starting sign-ins and registering clients, \
             for everybody. Requests with a valid token and sign-ins that are under way are \
             never refused for that. Name the header your proxy reports the client address in \
             with --client-ip-header (see docs/HOSTING.md)"
        );
    }
    tracing::info!(
        auth = config.auth.name(),
        public_url = config.public_url.as_ref().map(tracing::field::display),
        strict_protocol = !server.accepts_legacy_protocol(),
        "MCP endpoint ready at http://{address}{MCP_PATH}"
    );

    // rmcp aborts in-flight requests when its token is cancelled, so it does
    // not get the shutdown signal itself: requests may finish during the
    // grace period, and whatever is left is cut off when this function ends.
    let hard_stop = CancellationToken::new();
    let _cut_off_on_return = hard_stop.clone().drop_guard();
    let app = build_router(server, &config, hard_stop);

    let mut http1 = hyper::server::conn::http1::Builder::new();
    http1
        .timer(TokioTimer::new())
        .header_read_timeout(config.header_read_timeout)
        .max_buf_size(MAX_HEADER_BYTES);
    let slots = Arc::new(Semaphore::new(config.max_connections.max(1)));
    let connections = GracefulShutdown::new();

    loop {
        // A free slot first, then a connection: at the cap nothing more is
        // accepted, and the kernel's backlog makes further peers wait.
        let slot = tokio::select! {
            slot = slots.clone().acquire_owned() => slot.context("the connection limiter closed")?,
            () = shutdown.cancelled() => break,
        };
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Out of file descriptors, or the peer vanished while
                    // it was queued. Neither is a reason to stop serving.
                    tracing::warn!(%error, "could not accept a connection");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            () = shutdown.cancelled() => break,
        };
        // Small JSON exchanges: do not wait to coalesce packets.
        let _ = stream.set_nodelay(true);
        let app = app.clone();
        let service = hyper::service::service_fn(move |mut request: http::Request<_>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            app.clone().oneshot(request)
        });
        let connection = connections.watch(http1.serve_connection(TokioIo::new(stream), service));
        tokio::spawn(async move {
            // Errors here are the peer's: it went away, timed out or sent
            // something that is not HTTP.
            if let Err(error) = connection.await {
                tracing::debug!(%error, "a connection ended with an error");
            }
            drop(slot);
        });
    }
    drop(listener);

    tokio::select! {
        () = connections.shutdown() => {}
        () = tokio::time::sleep(SHUTDOWN_GRACE) => {
            tracing::warn!("shutting down with requests still in flight");
        }
    }
    Ok(())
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
        assert!(
            check_exposure("0.0.0.0:8080".parse().expect("address"), None, true, false).is_ok()
        );
    }

    #[test]
    fn a_public_url_exposes_a_loopback_listener() {
        // Listening on loopback is not private when a tunnel or proxy
        // forwards a public name to it.
        let mut tunnelled = config("127.0.0.1:8080");
        tunnelled.public_url = Some("https://steam.example.com".parse().expect("url"));
        let error = tunnelled.validate().expect_err("refused");
        assert_eq!(
            error,
            UnauthenticatedExposure::PublicUrl {
                public_url: "https://steam.example.com".to_owned()
            }
        );
        let message = error.to_string();
        assert!(
            message.contains("--public-url https://steam.example.com"),
            "{message}"
        );
        assert!(message.contains("--i-understand-no-auth"), "{message}");
        assert!(message.contains("--auth oauth"), "{message}");

        // A public URL that is this machine exposes nothing.
        for local in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            let mut local_only = config("127.0.0.1:8080");
            local_only.public_url = Some(local.parse().expect("url"));
            assert!(local_only.validate().is_ok(), "{local}");
        }
        // Acknowledged, or authenticated, it starts.
        tunnelled.allow_unauthenticated_remote = true;
        assert!(tunnelled.validate().is_ok());
        let public: PublicUrl = "https://steam.example.com".parse().expect("url");
        let listen = "127.0.0.1:8080".parse().expect("address");
        assert!(check_exposure(listen, Some(&public), true, false).is_ok());
        assert!(check_exposure(listen, Some(&public), false, false).is_err());
    }

    #[test]
    fn a_public_url_without_a_client_address_header_is_worth_a_warning() {
        let secret = crate::secret::Secret::new("a-token-of-sufficient-length-0000001");
        let token = AuthMode::Token {
            tokens: auth::TokenSet::new(&[secret]).expect("token"),
            user: steam_mcp_core::SteamId::new(76_561_197_960_287_930).expect("valid id"),
        };
        // Where users sign in, the limits on sign-ins are what is shared.
        let local: PublicUrl = "http://localhost:8080".parse().expect("url");
        let public: PublicUrl = "https://steam.example.com".parse().expect("url");
        let unnamed = ClientIpSource::default();
        let named = ClientIpSource {
            header: Some(http::HeaderName::from_static("x-forwarded-for")),
            ..ClientIpSource::default()
        };
        assert!(
            !sign_ins_share_one_address(true, &unnamed, None),
            "nothing in front"
        );
        assert!(
            !sign_ins_share_one_address(true, &unnamed, Some(&local)),
            "this machine only"
        );
        assert!(sign_ins_share_one_address(true, &unnamed, Some(&public)));
        assert!(
            !sign_ins_share_one_address(true, &named, Some(&public)),
            "the proxy says who calls"
        );
        assert!(
            !sign_ins_share_one_address(false, &unnamed, Some(&public)),
            "no sign-ins"
        );

        // Static tokens and no authentication have no sign-in, so there is
        // nothing to warn about, whatever is in front.
        let mut config = HttpConfig::new("127.0.0.1:8080".parse().expect("address"), token);
        config.public_url = Some(public.clone());
        assert!(!shares_one_caller_address(&config), "token mode");
        let mut open = self::config("127.0.0.1:8080");
        open.public_url = Some(public);
        assert!(!shares_one_caller_address(&open), "no authentication");
    }

    #[test]
    fn without_a_public_url_the_start_names_the_option_that_lets_other_machines_in() {
        // Every address: nothing but localhost is accepted as Host.
        let any = host_advice("0.0.0.0:18097".parse().expect("address"));
        for needle in [
            "no --public-url is set",
            "only requests addressed to localhost are accepted",
            "403 Forbidden: Host header is not allowed",
            "Add --public-url http://<address>:18097",
        ] {
            assert!(any.contains(needle), "{any}");
        }
        assert!(
            host_advice("[::]:8080".parse().expect("address"))
                .contains("--public-url http://<address>:8080")
        );
        // One address: that address is accepted too, a name for it is not.
        let one = host_advice("192.168.1.20:8080".parse().expect("address"));
        for needle in [
            "only requests addressed to 192.168.1.20 or localhost are accepted",
            "add --public-url http://<name>:8080",
        ] {
            assert!(one.contains(needle), "{one}");
        }
        // The advice and the allow-list agree.
        assert!(allowed_hosts(&config("192.168.1.20:8080")).contains(&"192.168.1.20".to_owned()));
        assert!(!allowed_hosts(&config("0.0.0.0:18097")).contains(&"0.0.0.0".to_owned()));
    }

    #[test]
    fn the_request_log_takes_only_names_from_the_headers() {
        let call = |pairs: &[(&'static str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, value.parse().expect("header value"));
            }
            McpCall::from_headers(&headers)
        };
        let logged = |method: &str, tool: &str| McpCall {
            method: method.to_owned(),
            tool: tool.to_owned(),
        };
        assert_eq!(
            call(&[("mcp-method", "tools/call"), ("mcp-name", "save_memory")]),
            logged("tools/call", "save_memory")
        );
        assert_eq!(
            call(&[("mcp-method", "tools/list")]),
            logged("tools/list", "-")
        );
        // Older clients name nothing.
        assert_eq!(call(&[]), logged("-", "-"));
        // A resource URI or prompt name is not a tool and is not logged.
        assert_eq!(
            call(&[
                ("mcp-method", "resources/read"),
                ("mcp-name", "steam://library")
            ]),
            logged("resources/read", "-")
        );
        // Nothing an unauthenticated caller sends can forge or flood a log
        // line: no spaces, quotes, control characters or long values.
        for forged in [
            "tools/call status=200 auth=oauth",
            "tools/call\"",
            "x\ty",
            "tools/call\u{1b}[2J",
            &"a".repeat(MAX_LOGGED_NAME_CHARS + 1),
            "",
        ] {
            let Ok(value) = http::HeaderValue::from_str(forged) else {
                continue;
            };
            let mut headers = HeaderMap::new();
            headers.insert("mcp-method", value.clone());
            headers.insert("mcp-name", value);
            assert_eq!(
                McpCall::from_headers(&headers),
                logged("-", "-"),
                "{forged:?}"
            );
        }
        let long_tool = "t".repeat(MAX_LOGGED_NAME_CHARS + 1);
        assert_eq!(
            call(&[("mcp-method", "tools/call"), ("mcp-name", &long_tool)]),
            logged("tools/call", "-")
        );
    }

    #[test]
    fn timeouts_are_json_rpc_errors() {
        let response = timed_out();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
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
