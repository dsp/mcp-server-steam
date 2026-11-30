//! The HTTP transport on a real socket: protocol handling, hardening, auth.
//!
//! Each test starts the server on an ephemeral loopback port, exactly as
//! the binary does after binding, and talks to it with plain `reqwest`
//! (to see status codes and headers) or with the rmcp HTTP client.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{MODERN, PATIENCE, TestClient, call, modern, request, text};
use mcp_server_steam::http::auth::{AuthMode, TokenSet};
use mcp_server_steam::http::oauth::{LoginPolicy, OAuthParts, OAuthServer};
use mcp_server_steam::http::{self, HttpConfig};
use mcp_server_steam::testing::{self, StubAdvisor, StubCall, fixtures};
use mcp_server_steam::{Secret, Services, SteamMcpServer, render};
use reqwest::{RequestBuilder, Response, StatusCode, header};
use rmcp::model::{ProtocolVersion, ReadResourceRequestParams};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientServiceExt, ServiceExt};
use serde_json::{Value, json};
use steam_mcp_core::ports::SystemClock;
use steam_mcp_core::testing::FakeSteam;
use steam_mcp_storage::InMemoryAuthStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";
const OTHER_TOKEN: &str = "other-token-0123456789abcdef0123456789abcdef";

/// A server listening on loopback, and a client that goes straight to it.
struct Running {
    address: SocketAddr,
    stub: Arc<StubAdvisor>,
    http: reqwest::Client,
    shutdown: CancellationToken,
    serving: JoinHandle<anyhow::Result<()>>,
}

fn token_auth() -> AuthMode {
    AuthMode::Token {
        tokens: TokenSet::new(&[Secret::new(TOKEN), Secret::new(OTHER_TOKEN)]).expect("tokens"),
        user: testing::user(),
    }
}

/// The oauth mode for a server reached at `address`, open to every Steam
/// account. Signing in is the subject of `tests/oauth.rs`; here the mode
/// only has to be in place.
fn oauth_auth(address: SocketAddr) -> AuthMode {
    let clock = Arc::new(SystemClock);
    let parts = OAuthParts::production(
        format!("http://{address}").parse().expect("public url"),
        LoginPolicy::public(),
        Arc::new(InMemoryAuthStore::new(clock.clone())),
        Arc::new(FakeSteam::new()),
        clock,
    )
    .expect("oauth parts");
    AuthMode::OAuth(OAuthServer::new(parts).expect("oauth server"))
}

/// Which protocol revisions a test server accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Revisions {
    /// What the binary does unless told otherwise: 2026-07-28 and the
    /// older revisions.
    Default,
    /// `--strict-protocol`: 2026-07-28 only.
    Strict,
}

/// Starts a server the way `run` does: identity policy from the auth mode.
async fn start_with(revisions: Revisions, configure: impl FnOnce(&mut HttpConfig)) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    let mut config = HttpConfig::new(address, AuthMode::None);
    configure(&mut config);
    start_on(listener, revisions, config).await
}

async fn start_on(listener: TcpListener, revisions: Revisions, config: HttpConfig) -> Running {
    let address = listener.local_addr().expect("local address");
    let stub = Arc::new(StubAdvisor::new());
    let server = SteamMcpServer::new(Services {
        identity: config
            .auth
            .identity(Some(testing::user()))
            .expect("a user is configured"),
        ..testing::services(stub.clone())
    });
    let server = match revisions {
        Revisions::Default => server,
        Revisions::Strict => server.accept_legacy_protocol(false),
    };
    let shutdown = CancellationToken::new();
    let serving = tokio::spawn(http::serve_on(listener, server, config, shutdown.clone()));
    Running {
        address,
        stub,
        http: reqwest::Client::builder()
            .no_proxy()
            .timeout(PATIENCE)
            .build()
            .expect("http client"),
        shutdown,
        serving,
    }
}

async fn start(configure: impl FnOnce(&mut HttpConfig)) -> Running {
    start_with(Revisions::Default, configure).await
}

impl Running {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// A well-formed 2026-07-28 request: body, and the headers that mirror it.
    fn post(&self, method: &str, params: Value) -> RequestBuilder {
        let name = params
            .get("name")
            .or_else(|| params.get("uri"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut builder = self
            .http
            .post(self.url("/mcp"))
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MODERN)
            .header("Mcp-Method", method)
            .json(&request(1, method, params));
        if let Some(name) = name {
            builder = builder.header("Mcp-Name", name);
        }
        builder
    }

    fn get_profile(&self) -> RequestBuilder {
        self.post(
            "tools/call",
            json!({ "name": "get_profile", "arguments": {} }),
        )
    }

    fn rmcp_transport(
        &self,
        token: Option<&str>,
    ) -> StreamableHttpClientTransport<reqwest::Client> {
        let mut config = StreamableHttpClientTransportConfig::with_uri(self.url("/mcp"));
        if let Some(token) = token {
            config = config.auth_header(token);
        }
        StreamableHttpClientTransport::with_client(self.http.clone(), config)
    }
}

async fn send(builder: RequestBuilder) -> Response {
    builder.send().await.expect("the server answers")
}

async fn json_body(response: Response) -> Value {
    let status = response.status();
    let body = response.text().await.expect("a body");
    serde_json::from_str(&body).unwrap_or_else(|_| panic!("JSON expected, got {status}: {body}"))
}

fn content_type(response: &Response) -> &str {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rmcp_client_runs_the_stateless_lifecycle() {
    let running = start(|_| {}).await;
    let client = TestClient::default()
        .serve_with_lifecycle(running.rmcp_transport(None), modern())
        .await
        .expect("discover over HTTP");
    let info = client.peer_info().expect("peer info");
    assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
    assert_eq!(
        info.server_info.as_ref().map(|server| server.name.as_str()),
        Some("mcp-server-steam")
    );

    assert_eq!(client.list_all_tools().await.expect("tools").len(), 15);
    assert_eq!(client.list_all_prompts().await.expect("prompts").len(), 5);
    assert_eq!(
        client.list_all_resources().await.expect("resources").len(),
        3
    );

    let profile = client
        .call_tool(call("get_profile", json!({})))
        .await
        .expect("tool call");
    assert_eq!(text(&profile), render::profile(&fixtures::profile()));
    // A call that reports progress is answered as an event stream.
    let taste = client
        .call_tool(call("get_taste_profile", json!({ "depth": "full" })))
        .await
        .expect("tool call with progress");
    assert_eq!(
        text(&taste),
        render::taste_profile(&fixtures::taste_profile())
    );
    let memories = client
        .read_resource(ReadResourceRequestParams::new("steam://memories"))
        .await
        .expect("resource read");
    assert_eq!(memories.contents.len(), 1);
    let failed = client
        .call_tool(call("delete_memory", json!({ "id": "m_404" })))
        .await
        .expect("an error result");
    assert_eq!(failed.is_error, Some(true));

    assert!(
        running
            .stub
            .calls()
            .iter()
            .all(|(user, _)| *user == testing::user())
    );
    client.cancel().await.expect("client stops");
}

#[tokio::test]
async fn plain_requests_get_plain_json() {
    let running = start(|_| {}).await;

    let response = send(running.get_profile()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(content_type(&response).starts_with("application/json"));
    assert!(
        response.headers().get("mcp-session-id").is_none(),
        "no sessions"
    );
    let body = json_body(response).await;
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["resultType"], "complete", "{body}");
    assert_eq!(
        body["result"]["structuredContent"]["player"]["persona_name"],
        "gabe"
    );
    assert_eq!(body["result"]["content"][0]["type"], "text");

    let discover = json_body(send(running.post("server/discover", json!({}))).await).await;
    let versions = discover["result"]["supportedVersions"]
        .as_array()
        .expect("supported versions");
    assert_eq!(versions.last(), Some(&json!(MODERN)), "{discover}");
    assert!(versions.contains(&json!("2025-06-18")), "{discover}");
    assert_eq!(discover["result"]["cacheScope"], "public");

    let tools = json_body(send(running.post("tools/list", json!({}))).await).await;
    assert_eq!(tools["result"]["tools"].as_array().map(Vec::len), Some(15));
    assert_eq!(tools["result"]["ttlMs"], 300_000);

    let read = running.post("resources/read", json!({ "uri": "steam://profile" }));
    let read = json_body(send(read).await).await;
    assert_eq!(read["result"]["cacheScope"], "private", "{read}");

    // Tool failures are results (200); protocol errors carry JSON-RPC codes.
    let failed = running.post(
        "tools/call",
        json!({ "name": "delete_memory", "arguments": { "id": "m_404" } }),
    );
    let failed = send(failed).await;
    assert_eq!(failed.status(), StatusCode::OK);
    assert_eq!(json_body(failed).await["result"]["isError"], true);
    let missing = running.post("resources/read", json!({ "uri": "steam://game/620" }));
    let missing = json_body(send(missing).await).await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    let unknown = send(running.post("tools/destroy", json!({}))).await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(unknown).await["error"]["code"], -32601);
}

#[tokio::test]
async fn progress_turns_the_response_into_an_event_stream() {
    let running = start(|_| {}).await;
    let params = json!({
        "name": "get_taste_profile",
        "arguments": { "depth": "full" },
        "_meta": { "progressToken": "p-1" }
    });
    let response = send(running.post("tools/call", params)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(content_type(&response).starts_with("text/event-stream"));
    let body = response.text().await.expect("the stream ends");
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter(|data| !data.trim().is_empty())
        .map(|data| serde_json::from_str(data.trim()).expect("JSON event"))
        .collect();
    let (result, progress) = events.split_last().expect("at least the result");
    assert!(!progress.is_empty(), "progress precedes the result: {body}");
    for update in progress {
        assert_eq!(update["method"], "notifications/progress", "{update}");
        assert_eq!(update["params"]["progressToken"], "p-1");
    }
    assert_eq!(
        progress.last().map(|last| &last["params"]["progress"]),
        Some(&json!(3.0))
    );
    assert_eq!(result["id"], 1);
    assert_eq!(
        result["result"]["structuredContent"],
        serde_json::to_value(fixtures::taste_profile()).expect("json")
    );
}

#[tokio::test]
async fn protocol_version_is_required_and_must_agree() {
    for revisions in [Revisions::Default, Revisions::Strict] {
        protocol_version_rules(revisions).await;
    }
}

async fn protocol_version_rules(revisions: Revisions) {
    let running = start_with(revisions, |_| {}).await;
    let body = || request(1, "tools/list", json!({}));
    let bare = || {
        running
            .http
            .post(running.url("/mcp"))
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("Mcp-Method", "tools/list")
    };
    let rejected = |response: Response, code: i64, why: &'static str| async move {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{why}");
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], code, "{why}: {body}");
    };

    // No version header at all.
    let response = send(bare().json(&body())).await;
    rejected(response, -32020, "missing MCP-Protocol-Version").await;

    // An older revision, consistently in header and body: served unless
    // the server is strict.
    let old = request(
        1,
        "tools/list",
        json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-06-18" } }),
    );
    let response = send(
        bare()
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&old),
    )
    .await;
    match revisions {
        Revisions::Strict => {
            rejected(response, -32022, "unsupported revision").await;
            let discover = json_body(send(running.post("server/discover", json!({}))).await).await;
            assert_eq!(
                discover["result"]["supportedVersions"],
                json!([MODERN]),
                "a strict server lists one revision"
            );
        }
        Revisions::Default => {
            assert_eq!(response.status(), StatusCode::OK, "an older revision");
            let served = json_body(response).await;
            assert_eq!(
                served["result"]["tools"].as_array().map(Vec::len),
                Some(15),
                "{served}"
            );
        }
    }
    // A revision nobody ever published is refused by both.
    let unknown = request(
        1,
        "tools/list",
        json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "1999-01-01" } }),
    );
    let response = send(
        bare()
            .header("MCP-Protocol-Version", "1999-01-01")
            .json(&unknown),
    )
    .await;
    rejected(response, -32022, "unknown revision").await;

    // Header and `_meta` disagree.
    let response = send(
        bare()
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&body()),
    )
    .await;
    rejected(response, -32020, "header and _meta differ").await;

    // The body carries no `_meta`.
    let no_meta = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let response = send(bare().header("MCP-Protocol-Version", MODERN).json(&no_meta)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "missing _meta");
    assert!(json_body(response).await["error"]["code"].is_i64());

    // The routing headers must mirror the body.
    let wrong_method = running
        .post("tools/list", json!({}))
        .header("Mcp-Method", "tools/call");
    rejected(send(wrong_method).await, -32020, "Mcp-Method differs").await;
    let wrong_name = running
        .get_profile()
        .header("Mcp-Name", "delete_all_memories");
    rejected(send(wrong_name).await, -32020, "Mcp-Name differs").await;
    let no_method = running
        .http
        .post(running.url("/mcp"))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", MODERN)
        .json(&body());
    rejected(send(no_method).await, -32020, "missing Mcp-Method").await;

    // Not JSON at all.
    let garbage = bare()
        .header("MCP-Protocol-Version", MODERN)
        .header(header::CONTENT_TYPE, "application/json")
        .body("{not json");
    assert!(send(garbage).await.status().is_client_error());

    assert!(running.stub.calls().is_empty(), "nothing reached a tool");
}

#[tokio::test]
async fn older_revisions_are_served_unless_the_server_is_strict() {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "legacy-client", "version": "1.0" }
        }
    });
    let post_initialize = |running: &Running| {
        running
            .http
            .post(running.url("/mcp"))
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&initialize)
    };

    let strict = start_with(Revisions::Strict, |_| {}).await;
    let refused = json_body(send(post_initialize(&strict)).await).await;
    assert_eq!(refused["error"]["code"], -32022, "{refused}");
    assert_eq!(
        refused["error"]["data"]["supported"],
        json!([MODERN]),
        "{refused}"
    );
    let legacy_client = TestClient::default()
        .serve(strict.rmcp_transport(None))
        .await;
    assert!(
        legacy_client.is_err(),
        "a strict server refuses legacy clients"
    );

    // Nothing was asked for: this is what the binary does by default.
    let lenient = start(|_| {}).await;
    let response = send(post_initialize(&lenient)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers().get("mcp-session-id").is_none(),
        "legacy peers are served without sessions too"
    );
    let accepted = json_body(response).await;
    assert_eq!(
        accepted["result"]["protocolVersion"], "2025-06-18",
        "{accepted}"
    );

    let client = TestClient::default()
        .serve(lenient.rmcp_transport(None))
        .await
        .expect("the legacy handshake is accepted");
    assert_eq!(client.list_all_tools().await.expect("tools").len(), 15);
    let profile = client
        .call_tool(call("get_profile", json!({})))
        .await
        .expect("tool call");
    assert_eq!(text(&profile), render::profile(&fixtures::profile()));
    client.cancel().await.expect("client stops");

    // The current revision is unaffected by the switch.
    let modern_client = TestClient::default()
        .serve_with_lifecycle(lenient.rmcp_transport(None), modern())
        .await
        .expect("discover");
    assert_eq!(
        modern_client.list_all_tools().await.expect("tools").len(),
        15
    );
    modern_client.cancel().await.expect("client stops");
}

// ---------------------------------------------------------------------------
// Hardening
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_post_reaches_the_mcp_endpoint() {
    let running = start(|_| {}).await;
    let get = send(running.http.get(running.url("/mcp"))).await;
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
    let delete = send(running.http.delete(running.url("/mcp"))).await;
    assert_eq!(delete.status(), StatusCode::METHOD_NOT_ALLOWED);
    for elsewhere in ["/", "/mcp/extra", "/sse", "/messages"] {
        let response = send(running.http.post(running.url(elsewhere)).body("{}")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{elsewhere}");
    }
}

#[tokio::test]
async fn health_check_answers_without_touching_anything() {
    let running = start(|config| config.auth = token_auth()).await;
    let response = send(running.http.get(running.url("/healthz"))).await;
    assert_eq!(response.status(), StatusCode::OK, "no token needed");
    assert!(content_type(&response).starts_with("application/json"));
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = response.text().await.expect("body");
    // Nothing an unauthenticated caller could use to pick an exploit: no
    // version, no name, no user.
    assert_eq!(body, r#"{"status":"ok"}"#);
    assert!(!body.contains(env!("CARGO_PKG_VERSION")));
    let post = send(running.http.post(running.url("/healthz"))).await;
    assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(running.stub.calls().is_empty());
}

#[tokio::test]
async fn the_root_says_what_is_served_and_where() {
    // Somebody who opens the address in a browser, or asks with curl
    // whether anything is there, used to get an empty 404.
    let running = start(|config| config.auth = token_auth()).await;
    let response = send(running.http.get(running.url("/"))).await;
    assert_eq!(response.status(), StatusCode::OK, "no token needed");
    assert_eq!(content_type(&response), "text/plain; charset=utf-8");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = response.text().await.expect("body");
    // The name, the version, the path, and nothing else: it answers
    // anybody, so no configuration, no user and no secret.
    assert_eq!(
        body,
        format!(
            "mcp-server-steam {}\nMCP is served at /mcp\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    let head = send(running.http.head(running.url("/"))).await;
    assert_eq!(head.status(), StatusCode::OK);
    // It is a page to read, not an endpoint.
    for method in [reqwest::Method::POST, reqwest::Method::DELETE] {
        let response = send(running.http.request(method.clone(), running.url("/"))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
    }
    assert!(running.stub.calls().is_empty());
}

#[tokio::test]
async fn unknown_hosts_are_rejected() {
    let running = start(|config| {
        config.public_url = Some("https://steam.example.com".parse().expect("url"));
        config.allow_unauthenticated_remote = true;
    })
    .await;
    let with_host = |host: &str| running.get_profile().header(header::HOST, host);

    for allowed in [
        format!("127.0.0.1:{}", running.address.port()),
        format!("localhost:{}", running.address.port()),
        "steam.example.com".to_owned(),
        "STEAM.example.com:443".to_owned(),
    ] {
        let response = send(with_host(&allowed)).await;
        assert_eq!(response.status(), StatusCode::OK, "{allowed}");
    }
    let answered = running.stub.calls().len();
    for rebinding in [
        "evil.example",
        "steam.example.com.evil.example",
        "192.168.1.20:8080",
    ] {
        let response = send(with_host(rebinding)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{rebinding}");
        assert_eq!(
            response.text().await.expect("body"),
            "Forbidden: Host header is not allowed",
            "{rebinding}"
        );
    }
    assert_eq!(
        running.stub.calls().len(),
        answered,
        "rejected before any tool"
    );
}

#[tokio::test]
async fn foreign_origins_are_rejected() {
    let running = start(|config| {
        config.public_url = Some("https://steam.example.com".parse().expect("url"));
        config.allowed_origins = vec!["https://claude.ai".parse().expect("origin")];
        config.allow_unauthenticated_remote = true;
    })
    .await;
    let with_origin = |origin: &str| running.get_profile().header(header::ORIGIN, origin);

    // Non-browser clients send no Origin.
    assert_eq!(send(running.get_profile()).await.status(), StatusCode::OK);
    for allowed in [
        "https://claude.ai",
        "https://claude.ai:443",
        "https://steam.example.com",
    ] {
        assert_eq!(
            send(with_origin(allowed)).await.status(),
            StatusCode::OK,
            "{allowed}"
        );
    }
    let answered = running.stub.calls().len();
    let own_address = format!("http://{}", running.address);
    for foreign in [
        "https://evil.example",
        "http://claude.ai",
        "https://claude.ai.evil.example",
        "null",
        own_address.as_str(),
    ] {
        let response = send(with_origin(foreign)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{foreign}");
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "a refused origin is told nothing: {foreign}"
        );
        assert!(
            response
                .text()
                .await
                .expect("body")
                .contains("--allowed-origin"),
            "the response says how to allow it"
        );
    }
    // The check guards every route, not only the MCP endpoint.
    let health = running
        .http
        .get(running.url("/healthz"))
        .header(header::ORIGIN, "https://evil.example");
    assert_eq!(send(health).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(running.stub.calls().len(), answered);
}

#[tokio::test]
async fn oversized_bodies_are_rejected() {
    assert_eq!(http::DEFAULT_MAX_BODY_BYTES, 1024 * 1024);
    let running = start(|_| {}).await;
    let fits = "x".repeat(400);
    let params = |text: &str| json!({ "name": "save_memory", "arguments": { "text": text } });
    assert_eq!(
        send(running.post("tools/call", params(&fits)))
            .await
            .status(),
        StatusCode::OK
    );
    let too_big = "x".repeat(http::DEFAULT_MAX_BODY_BYTES + 1);
    let response = send(running.post("tools/call", params(&too_big))).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(running.stub.calls().len(), 1);

    // The limit is the configured one.
    let strict = start(|config| config.max_body_bytes = 512).await;
    let response = send(strict.post("tools/call", params(&fits))).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn slow_requests_time_out_and_are_cancelled() {
    let running = start(|config| config.request_timeout = Duration::from_millis(150)).await;
    running.stub.stall_for(Duration::from_millis(600));
    let started = tokio::time::Instant::now();
    let response = send(running.get_profile()).await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "answered at the deadline"
    );
    // An MCP client parses every answer of this endpoint as JSON-RPC.
    assert!(content_type(&response).starts_with("application/json"));
    let body = json_body(response).await;
    assert_eq!(body["jsonrpc"], "2.0", "{body}");
    assert_eq!(body["id"], Value::Null, "{body}");
    assert_eq!(body["error"]["code"], -32001, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("timed out")),
        "{body}"
    );

    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(running.stub.calls().len(), 1);
    assert_eq!(
        running.stub.answered(),
        0,
        "the tool call was cancelled, not left running"
    );

    // The server is fine afterwards.
    running.stub.stall_for(Duration::ZERO);
    assert_eq!(send(running.get_profile()).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn shutdown_is_graceful() {
    let running = start(|_| {}).await;
    assert_eq!(send(running.get_profile()).await.status(), StatusCode::OK);

    // A request in flight when the signal arrives still gets its answer.
    running.stub.stall_for(Duration::from_millis(300));
    let in_flight = tokio::spawn(running.get_profile().send());
    while running.stub.calls().len() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    running.shutdown.cancel();
    let response = in_flight.await.expect("no panic").expect("answered");
    assert_eq!(response.status(), StatusCode::OK);

    tokio::time::timeout(PATIENCE, running.serving)
        .await
        .expect("the server stops promptly")
        .expect("no panic")
        .expect("a requested shutdown is not an error");
    let refused = running
        .http
        .get(format!("http://{}/healthz", running.address))
        .send()
        .await;
    assert!(refused.is_err(), "the listener is closed");
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[tokio::test]
async fn token_mode_requires_a_valid_bearer_token() {
    let running = start(|config| config.auth = token_auth()).await;
    let challenge = |response: &Response| {
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };

    let missing = send(running.get_profile()).await;
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        challenge(&missing).as_deref(),
        Some("Bearer realm=\"mcp-server-steam\"")
    );

    let wrong = send(
        running
            .get_profile()
            .bearer_auth("wrong-token-0123456789abcdef0123456789abcdef"),
    )
    .await;
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        challenge(&wrong).as_deref(),
        Some("Bearer realm=\"mcp-server-steam\", error=\"invalid_token\"")
    );
    let body = wrong.text().await.expect("body");
    assert!(
        !body.contains("wrong-token"),
        "tokens are never echoed: {body}"
    );

    for not_bearer in [
        format!("Basic {TOKEN}"),
        TOKEN.to_owned(),
        "Bearer".to_owned(),
    ] {
        let response = send(
            running
                .get_profile()
                .header(header::AUTHORIZATION, &not_bearer),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{not_bearer}");
    }
    // Discovery is behind the token as well.
    let discover = send(running.post("server/discover", json!({}))).await;
    assert_eq!(discover.status(), StatusCode::UNAUTHORIZED);
    assert!(running.stub.calls().is_empty(), "nothing reached a tool");

    // Either configured token works, and acts as the configured user.
    for token in [TOKEN, OTHER_TOKEN] {
        let response = send(running.get_profile().bearer_auth(token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(
            body["result"]["structuredContent"]["player"]["steam_id"],
            testing::user().to_string()
        );
    }
    assert_eq!(
        running.stub.calls(),
        [
            (testing::user(), StubCall::Profile),
            (testing::user(), StubCall::Profile)
        ]
    );

    // The rmcp client sends its token the same way.
    let client = TestClient::default()
        .serve_with_lifecycle(running.rmcp_transport(Some(TOKEN)), modern())
        .await
        .expect("discover with a token");
    let profile = client
        .call_tool(call("get_profile", json!({})))
        .await
        .expect("tool call");
    assert_eq!(text(&profile), render::profile(&fixtures::profile()));
    client.cancel().await.expect("client stops");
    let unauthenticated = TestClient::default()
        .serve_with_lifecycle(running.rmcp_transport(None), modern())
        .await;
    assert!(unauthenticated.is_err(), "no token, no discovery");
}

#[tokio::test]
async fn a_request_that_slips_past_authentication_has_no_user() {
    // A server that expects authenticated requests, behind a router that
    // authenticates nothing: the misconfiguration must fail closed.
    let stub = Arc::new(StubAdvisor::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    let router = http::router(
        common::server_requiring_auth(&stub),
        HttpConfig::new(address, AuthMode::None),
    );
    tokio::spawn(async move { axum::serve(listener, router).await });
    let running = Running {
        address,
        stub: stub.clone(),
        http: reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client"),
        shutdown: CancellationToken::new(),
        serving: tokio::spawn(async { Ok(()) }),
    };
    let body = json_body(send(running.get_profile()).await).await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    let message = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("No Steam user is bound"), "{message}");
    assert!(stub.calls().is_empty());
}

#[tokio::test]
async fn serving_without_auth_is_refused_off_loopback() {
    let stub = Arc::new(StubAdvisor::new());
    let exposed: SocketAddr = "0.0.0.0:0".parse().expect("address");
    let refuse = |config: HttpConfig| {
        let server = common::server(&stub);
        async move { http::serve(server, config, CancellationToken::new()).await }
    };

    let error = refuse(HttpConfig::new(exposed, AuthMode::None))
        .await
        .expect_err("refused before binding");
    let message = error.to_string();
    assert!(message.contains("without authentication"), "{message}");
    assert!(message.contains("--i-understand-no-auth"), "{message}");
    assert!(message.contains("--auth token"), "{message}");

    // The check looks at the socket, so it cannot be bypassed by handing
    // over a listener that is already bound.
    let listener = TcpListener::bind("0.0.0.0:0").await.expect("bind");
    let lying_config = HttpConfig::new("127.0.0.1:8080".parse().expect("address"), AuthMode::None);
    let error = http::serve_on(
        listener,
        common::server(&stub),
        lying_config,
        CancellationToken::new(),
    )
    .await
    .expect_err("refused");
    assert!(error.to_string().contains("--i-understand-no-auth"));

    // A public URL exposes a loopback listener: a tunnel or proxy forwards
    // outside traffic to it.
    let tunnelled = |auth: AuthMode| HttpConfig {
        public_url: Some("https://steam.example.com".parse().expect("url")),
        ..HttpConfig::new("127.0.0.1:0".parse().expect("address"), auth)
    };
    let error = refuse(tunnelled(AuthMode::None))
        .await
        .expect_err("refused before binding");
    let message = error.to_string();
    assert!(
        message.contains("--public-url https://steam.example.com"),
        "{message}"
    );
    assert!(message.contains("--i-understand-no-auth"), "{message}");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let error = http::serve_on(
        listener,
        common::server(&stub),
        tunnelled(AuthMode::None),
        CancellationToken::new(),
    )
    .await
    .expect_err("refused on a bound listener too");
    assert!(error.to_string().contains("--public-url"));

    // With a token, or with the explicit acknowledgement, it starts.
    for config in [
        HttpConfig::new(exposed, token_auth()),
        HttpConfig {
            allow_unauthenticated_remote: true,
            ..HttpConfig::new(exposed, AuthMode::None)
        },
        tunnelled(token_auth()),
        HttpConfig {
            allow_unauthenticated_remote: true,
            ..tunnelled(AuthMode::None)
        },
    ] {
        let shutdown = CancellationToken::new();
        let serving = tokio::spawn(http::serve(common::server(&stub), config, shutdown.clone()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!serving.is_finished(), "the server is running");
        shutdown.cancel();
        tokio::time::timeout(PATIENCE, serving)
            .await
            .expect("stops")
            .expect("no panic")
            .expect("clean shutdown");
    }
}

// ---------------------------------------------------------------------------
// Browsers: CORS
// ---------------------------------------------------------------------------

const BROWSER_ORIGIN: &str = "https://app.example";

fn header_text<'r>(response: &'r Response, name: &str) -> Option<&'r str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// Every value of a header that may be sent more than once.
fn header_values(response: &Response, name: &str) -> String {
    response
        .headers()
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ")
}

#[tokio::test]
async fn allowed_origins_get_cors_answers_in_every_auth_mode() {
    for mode in ["none", "token", "oauth"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        let auth = match mode {
            "none" => AuthMode::None,
            "token" => token_auth(),
            _ => oauth_auth(address),
        };
        let config = HttpConfig {
            public_url: Some(format!("http://{address}").parse().expect("url")),
            allowed_origins: vec![BROWSER_ORIGIN.parse().expect("origin")],
            ..HttpConfig::new(address, auth)
        };
        let running = start_on(listener, Revisions::Default, config).await;
        let own_origin = format!("http://{address}");

        for origin in [BROWSER_ORIGIN, own_origin.as_str()] {
            // The preflight carries no credentials, and needs none.
            let preflight = running
                .http
                .request(reqwest::Method::OPTIONS, running.url("/mcp"))
                .header(header::ORIGIN, origin)
                .header("Access-Control-Request-Method", "POST")
                .header(
                    "Access-Control-Request-Headers",
                    "authorization, content-type, mcp-protocol-version, mcp-method, mcp-name",
                );
            let response = send(preflight).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{mode} {origin}");
            assert_eq!(
                header_text(&response, "access-control-allow-origin"),
                Some(origin),
                "{mode}: the origin itself, never a wildcard"
            );
            assert_eq!(header_text(&response, "vary"), Some("origin"), "{mode}");
            assert_eq!(
                header_text(&response, "access-control-allow-methods"),
                Some("POST, OPTIONS"),
                "{mode}"
            );
            let allowed_headers = header_text(&response, "access-control-allow-headers")
                .unwrap_or_default()
                .to_owned();
            for needed in [
                "content-type",
                "authorization",
                "mcp-protocol-version",
                "mcp-method",
                "mcp-name",
            ] {
                assert!(
                    allowed_headers.contains(needed),
                    "{mode}: {allowed_headers}"
                );
            }
            assert!(
                header_text(&response, "access-control-max-age").is_some(),
                "{mode}"
            );
            assert!(
                header_text(&response, "access-control-allow-credentials").is_none(),
                "{mode}: cookies play no part"
            );

            // The request itself: answered with the same headers, whether it
            // succeeds or is refused for lack of a token.
            let response = send(running.get_profile().header(header::ORIGIN, origin)).await;
            let expected = if mode == "none" {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            };
            assert_eq!(response.status(), expected, "{mode} {origin}");
            assert_eq!(
                header_text(&response, "access-control-allow-origin"),
                Some(origin),
                "{mode}: errors are readable too"
            );
            assert!(
                header_values(&response, "vary").contains("origin"),
                "{mode}"
            );
            assert_eq!(
                header_text(&response, "access-control-expose-headers"),
                Some("www-authenticate"),
                "{mode}: a script must be able to read the challenge"
            );
            if mode != "none" {
                assert!(
                    header_text(&response, "www-authenticate").is_some(),
                    "{mode}"
                );
            }
        }
        if mode == "token" {
            let authorized = running
                .get_profile()
                .header(header::ORIGIN, BROWSER_ORIGIN)
                .bearer_auth(TOKEN);
            let response = send(authorized).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                header_text(&response, "access-control-allow-origin"),
                Some(BROWSER_ORIGIN)
            );
        }

        // Any other origin: refused, preflight or not, and told nothing.
        let calls_before = running.stub.calls().len();
        let preflight = running
            .http
            .request(reqwest::Method::OPTIONS, running.url("/mcp"))
            .header(header::ORIGIN, "https://evil.example")
            .header("Access-Control-Request-Method", "POST");
        let request = running
            .get_profile()
            .header(header::ORIGIN, "https://evil.example")
            .bearer_auth(TOKEN);
        for refused in [preflight, request] {
            let response = send(refused).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{mode}");
            for name in [
                "access-control-allow-origin",
                "access-control-allow-methods",
                "access-control-allow-headers",
                "access-control-expose-headers",
            ] {
                assert!(header_text(&response, name).is_none(), "{mode}: {name}");
            }
        }
        assert_eq!(running.stub.calls().len(), calls_before, "{mode}");

        // Without an Origin header nothing about CORS is said.
        let plain = send(running.get_profile().bearer_auth(TOKEN)).await;
        assert!(
            header_text(&plain, "access-control-allow-origin").is_none(),
            "{mode}"
        );
        // An OPTIONS request that is not a preflight is not answered as one.
        let bare_options = running
            .http
            .request(reqwest::Method::OPTIONS, running.url("/mcp"))
            .bearer_auth(TOKEN);
        assert_ne!(
            send(bare_options).await.status(),
            StatusCode::NO_CONTENT,
            "{mode}"
        );
    }
}

// ---------------------------------------------------------------------------
// Compression
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_responses_are_compressed_on_request_and_streams_never() {
    let mut running = start(|_| {}).await;
    // A client that neither asks for compression by itself nor undoes it,
    // so the test sees what is on the wire.
    running.http = reqwest::Client::builder()
        .no_proxy()
        .no_gzip()
        .timeout(PATIENCE)
        .build()
        .expect("http client");

    // The tool list is the largest answer and compresses well.
    let plain = send(running.post("tools/list", json!({}))).await;
    assert!(header_text(&plain, "content-encoding").is_none());
    let plain_bytes = plain.bytes().await.expect("body");
    assert_eq!(plain_bytes[0], b'{');

    let gzip = running
        .post("tools/list", json!({}))
        .header(header::ACCEPT_ENCODING, "gzip");
    let compressed = send(gzip).await;
    assert_eq!(compressed.status(), StatusCode::OK);
    assert_eq!(header_text(&compressed, "content-encoding"), Some("gzip"));
    assert!(content_type(&compressed).starts_with("application/json"));
    assert!(
        header_values(&compressed, "vary").contains("accept-encoding"),
        "caches must keep the variants apart"
    );
    let compressed_bytes = compressed.bytes().await.expect("body");
    assert_eq!(&compressed_bytes[..2], &[0x1f, 0x8b], "a gzip stream");
    assert!(
        compressed_bytes.len() * 2 < plain_bytes.len(),
        "{} bytes instead of {}",
        compressed_bytes.len(),
        plain_bytes.len()
    );

    // An encoding the server does not have is not an error.
    let other = running
        .post("tools/list", json!({}))
        .header(header::ACCEPT_ENCODING, "br, zstd");
    let other = send(other).await;
    assert_eq!(other.status(), StatusCode::OK);
    assert!(header_text(&other, "content-encoding").is_none());

    // Progress is delivered as it happens: an event stream is never held
    // back by a compressor.
    let params = json!({
        "name": "get_taste_profile",
        "arguments": { "depth": "full" },
        "_meta": { "progressToken": "p-1" }
    });
    let stream = running
        .post("tools/call", params)
        .header(header::ACCEPT_ENCODING, "gzip");
    let stream = send(stream).await;
    assert!(content_type(&stream).starts_with("text/event-stream"));
    assert!(header_text(&stream, "content-encoding").is_none());
    let body = stream.text().await.expect("readable as text");
    assert!(body.contains("notifications/progress"), "{body}");
}

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

/// Reads until the peer closes the connection, or gives up after `limit`.
/// `None` means the connection was still open.
async fn read_to_close(stream: &mut TcpStream, limit: Duration) -> Option<String> {
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(limit, stream.read_to_end(&mut received)).await;
    match outcome {
        Ok(_) => Some(String::from_utf8_lossy(&received).into_owned()),
        Err(_) => None,
    }
}

#[tokio::test]
async fn a_connection_that_sends_no_complete_request_is_dropped() {
    let running = start(|config| config.header_read_timeout = Duration::from_millis(200)).await;

    // Nothing at all, and a request head that never ends (slowloris).
    for opening in ["", "POST /mcp HTTP/1.1\r\nHost: localhost\r\nX-Slow: 1"] {
        let mut stream = TcpStream::connect(running.address).await.expect("connect");
        stream.write_all(opening.as_bytes()).await.expect("write");
        let answer = read_to_close(&mut stream, Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("the connection stayed open after {opening:?}"));
        assert!(
            answer.is_empty() || answer.starts_with("HTTP/1.1 408"),
            "{answer}"
        );
    }

    // A connection that has been served is not kept for ever either.
    let mut stream = TcpStream::connect(running.address).await.expect("connect");
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write");
    let answer = read_to_close(&mut stream, Duration::from_secs(5))
        .await
        .expect("an idle kept-alive connection is closed");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    // Honest clients are unaffected.
    assert_eq!(send(running.get_profile()).await.status(), StatusCode::OK);
    assert!(running.stub.calls().len() == 1);
}

#[tokio::test]
async fn request_heads_have_a_size_limit() {
    let running = start(|_| {}).await;
    let mut stream = TcpStream::connect(running.address).await.expect("connect");
    let head = format!(
        "GET /healthz HTTP/1.1\r\nHost: localhost\r\nX-Padding: {}\r\n\r\n",
        "x".repeat(64 * 1024)
    );
    // The server may close while this is still being written.
    let _ = stream.write_all(head.as_bytes()).await;
    let answer = read_to_close(&mut stream, Duration::from_secs(5))
        .await
        .expect("the connection is closed");
    assert!(!answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(
        answer.is_empty() || answer.starts_with("HTTP/1.1 431"),
        "{answer}"
    );

    // A head of ordinary size passes.
    let ordinary = running
        .http
        .get(running.url("/healthz"))
        .header("X-Padding", "x".repeat(4 * 1024));
    assert_eq!(send(ordinary).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn connections_are_capped() {
    let running = start(|config| {
        config.max_connections = 2;
        config.header_read_timeout = Duration::from_secs(30);
    })
    .await;

    // Two peers that connect and say nothing hold both slots.
    let idle_a = TcpStream::connect(running.address).await.expect("connect");
    let idle_b = TcpStream::connect(running.address).await.expect("connect");
    tokio::time::sleep(Duration::from_millis(100)).await;

    // A third is not served while they do: it waits in the backlog.
    let mut third = TcpStream::connect(running.address).await.expect("connect");
    third
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write");
    let mut first_byte = [0u8; 1];
    let waiting = tokio::time::timeout(Duration::from_millis(300), third.peek(&mut first_byte));
    assert!(waiting.await.is_err(), "served beyond the cap");

    // As soon as a slot is free it is.
    drop(idle_a);
    let answer = read_to_close(&mut third, Duration::from_secs(5))
        .await
        .expect("served once a slot is free");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    drop(idle_b);
}
