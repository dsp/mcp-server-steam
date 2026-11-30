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
    // Everything down to `debug` is captured; what an operator sees at
    // the default level is the part that is not marked DEBUG.
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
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
    let foreign = post("tools/call", profile.clone())
        .bearer_auth(TOKEN)
        .header(header::ORIGIN, &endless);
    assert_eq!(status(foreign).await, StatusCode::FORBIDDEN);
    // A request addressed to a host name that is not this server's.
    let misaddressed = post("tools/call", profile.clone())
        .bearer_auth(TOKEN)
        .header(header::HOST, "mybox.lan:18097");
    assert_eq!(status(misaddressed).await, StatusCode::FORBIDDEN);
    // Anybody can send requests that are refused, as many as they like.
    for _ in 0..25 {
        assert_eq!(
            status(post("tools/call", profile.clone()).bearer_auth(WRONG_TOKEN)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    shutdown.cancel();
    serving
        .await
        .expect("no panic")
        .expect("a requested shutdown is not an error");

    let text = log.text();
    let own: Vec<&str> = text
        .lines()
        .filter(|line| line.contains(" mcp_server_steam"))
        .collect();
    let at_info: Vec<&str> = text
        .lines()
        .filter(|line| !line.contains("DEBUG"))
        .collect();
    let at_info_text = at_info.join("\n");
    let requests: Vec<&str> = at_info
        .iter()
        .copied()
        .filter(|line| line.contains("MCP request method="))
        .collect();
    assert_eq!(
        requests.len(),
        2,
        "one line per request that was served:\n{at_info_text}"
    );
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

    // Refused requests are in the log at debug, one line each ...
    let refused: Vec<&str> = own
        .iter()
        .copied()
        .filter(|line| line.contains("MCP request refused"))
        .collect();
    assert_eq!(refused.len(), 28, "{refused:#?}");
    assert!(refused.iter().all(|line| line.contains("DEBUG")));
    assert!(
        refused[0].contains("tool=\"get_profile\""),
        "{}",
        refused[0]
    );
    assert!(refused[0].contains("status=401"), "{}", refused[0]);
    assert!(refused[1].contains("status=403"), "{}", refused[1]);
    assert!(refused[2].contains("status=403"), "{}", refused[2]);
    // The host name that was refused is in the log at debug, once, and
    // not as a warning of the MCP library for every such request.
    let misaddressed: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("mybox.lan:18097"))
        .collect();
    assert_eq!(misaddressed.len(), 1, "{misaddressed:#?}");
    assert!(
        misaddressed[0].contains("DEBUG") && misaddressed[0].contains(" mcp_server_steam"),
        "{}",
        misaddressed[0]
    );
    assert!(!text.contains("DNS rebinding"), "{text}");
    // ... and at the default level there is one line for all of them,
    // however many there are: a caller cannot fill the log.
    let summaries: Vec<&str> = at_info
        .iter()
        .copied()
        .filter(|line| line.contains("MCP requests were refused"))
        .collect();
    assert_eq!(summaries.len(), 1, "{at_info_text}");
    assert!(summaries[0].contains("refused=1"), "{}", summaries[0]);
    for quiet in ["status=401", "status=403", "evil.example", "mybox.lan"] {
        assert!(
            !at_info_text.contains(quiet),
            "`{quiet}` at the default level:\n{at_info_text}"
        );
    }

    // Never arguments, tokens or query strings, at any level, and no
    // SteamIDs at the default level.
    let own_text = own.join("\n");
    for private in [secret_argument, TOKEN, WRONG_TOKEN, "probe=1"] {
        assert!(
            !own_text.contains(private) && !at_info_text.contains(private),
            "`{private}` was logged:\n{text}"
        );
    }
    let steam_id = testing::user().to_string();
    assert!(!at_info_text.contains(&steam_id), "{at_info_text}");

    // A rejected Origin header is attacker-chosen: logged at debug, and
    // cut short.
    let rejection = own
        .iter()
        .copied()
        .find(|line| line.contains("origin that is not allowed"))
        .unwrap_or_else(|| panic!("the rejection is logged:\n{text}"));
    assert!(rejection.contains("DEBUG"), "{rejection}");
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
