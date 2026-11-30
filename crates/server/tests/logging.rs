//! What the HTTP transport writes to the log, and what it never does.
//!
//! This is its own test binary with a single test: the log is captured
//! through the process-wide subscriber, which can be installed once, and
//! which would mix the lines of tests running side by side.

mod common;

use std::io;
use std::sync::{Arc, Mutex};

use common::{MODERN, PATIENCE, request};
use mcp_server_steam::http::auth::{AuthMode, TokenSet};
use mcp_server_steam::http::{self, HttpConfig};
use mcp_server_steam::testing::{self, StubAdvisor};
use mcp_server_steam::{Identity, Secret, Services, SteamMcpServer};
use reqwest::{RequestBuilder, StatusCode, header};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "log-test-token-0123456789abcdef0123456789abcdef";
const WRONG_TOKEN: &str = "wrong-token-0123456789abcdef0123456789abcdef";

/// Collects everything that is logged.
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl LogCapture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
    }
}

impl io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn requests_are_logged_once_each_and_without_anything_private() {
    let log = LogCapture::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("the only subscriber");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    let auth = AuthMode::Token {
        tokens: TokenSet::new(&[Secret::new(TOKEN)]).expect("tokens"),
        user: testing::user(),
    };
    let stub = Arc::new(StubAdvisor::new());
    let server = SteamMcpServer::new(Services {
        identity: Identity::authenticated_only(),
        ..testing::services(stub)
    });
    let shutdown = CancellationToken::new();
    let serving = tokio::spawn(http::serve_on(
        listener,
        server,
        HttpConfig::new(address, auth),
        shutdown.clone(),
    ));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(PATIENCE)
        .build()
        .expect("http client");
    let post = |method: &str, params: Value| -> RequestBuilder {
        let mut builder = client
            .post(format!("http://{address}/mcp"))
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MODERN)
            .header("Mcp-Method", method);
        if let Some(name) = params.get("name").and_then(Value::as_str) {
            builder = builder.header("Mcp-Name", name);
        }
        builder.json(&request(1, method, params))
    };
    let status = |builder: RequestBuilder| async move {
        builder.send().await.expect("the server answers").status()
    };

    let secret_argument = "a note nobody else should read";
    let save = json!({ "name": "save_memory", "arguments": { "text": secret_argument } });
    assert_eq!(
        status(post("tools/call", save).bearer_auth(TOKEN)).await,
        StatusCode::OK
    );
    assert_eq!(
        status(post("tools/list", json!({})).bearer_auth(TOKEN)).await,
        StatusCode::OK
    );
    let profile = json!({ "name": "get_profile", "arguments": {} });
    assert_eq!(
        status(post("tools/call", profile.clone()).bearer_auth(WRONG_TOKEN)).await,
        StatusCode::UNAUTHORIZED
    );
    // Not an MCP request: not in the request log at this level.
    assert_eq!(
        status(client.get(format!("http://{address}/healthz?probe=1"))).await,
        StatusCode::OK
    );
    // A request from an origin that is not allowed, with a header as long
    // as the transport lets through.
    let endless = format!("https://evil.example/{}", "a".repeat(6_000));
    let foreign = post("tools/call", profile)
        .bearer_auth(TOKEN)
        .header(header::ORIGIN, &endless);
    assert_eq!(status(foreign).await, StatusCode::FORBIDDEN);

    shutdown.cancel();
    serving
        .await
        .expect("no panic")
        .expect("a requested shutdown is not an error");

    let text = log.text();
    let requests: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("MCP request"))
        .collect();
    assert_eq!(requests.len(), 4, "one line per request:\n{text}");
    for needle in [
        "method=\"tools/call\"",
        "tool=\"save_memory\"",
        "status=200",
        "elapsed_ms=",
        "auth=\"token\"",
    ] {
        assert!(requests[0].contains(needle), "{needle}: {}", requests[0]);
    }
    assert!(
        requests[1].contains("method=\"tools/list\""),
        "{}",
        requests[1]
    );
    assert!(requests[1].contains("tool=\"-\""), "{}", requests[1]);
    assert!(
        requests[2].contains("tool=\"get_profile\""),
        "{}",
        requests[2]
    );
    assert!(requests[2].contains("status=401"), "{}", requests[2]);
    assert!(requests[3].contains("status=403"), "{}", requests[3]);

    // Never arguments, tokens, query strings or, at this level, SteamIDs.
    for private in [
        secret_argument,
        TOKEN,
        WRONG_TOKEN,
        "probe=1",
        &testing::user().to_string(),
    ] {
        assert!(!text.contains(private), "`{private}` was logged:\n{text}");
    }

    // A rejected Origin header is attacker-chosen: logged, but cut short.
    let rejection = text
        .lines()
        .find(|line| line.contains("origin that is not allowed"))
        .unwrap_or_else(|| panic!("the rejection is logged:\n{text}"));
    assert!(
        rejection.contains("https://evil.example/aaa"),
        "{rejection}"
    );
    assert!(
        rejection.len() < 600,
        "{} bytes: {rejection}",
        rejection.len()
    );
}
