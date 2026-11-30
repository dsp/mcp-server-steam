//! The per-user budget of tool calls in flight, on a real socket.
//!
//! The budget is for deployments where requests are signed in: one user
//! (or whoever holds their token) must not be able to occupy the server
//! with parallel calls. A request without a signed-in user, stdio or an
//! open local port, belongs to the one account the operator configured
//! and is not budgeted.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{MODERN, request, server};
use mcp_server_steam::http::auth::{AuthMode, TokenSet};
use mcp_server_steam::http::{self, HttpConfig};
use mcp_server_steam::stdio::serve_transport;
use mcp_server_steam::testing::{self, StubAdvisor};
use mcp_server_steam::{Limits, Secret, Services, SteamMcpServer};
use reqwest::header;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";

fn tight() -> Limits {
    Limits {
        calls_per_user: 2,
        call_wait: Duration::from_millis(400),
        ..Limits::default()
    }
}

/// A server on loopback that signs requests in by bearer token.
async fn start(stub: &Arc<StubAdvisor>, limits: Limits) -> (SocketAddr, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    let auth = AuthMode::Token {
        tokens: TokenSet::new(&[Secret::new(TOKEN)]).expect("tokens"),
        user: testing::user(),
    };
    let server = SteamMcpServer::new(Services {
        identity: auth
            .identity(Some(testing::user()))
            .expect("a user is configured"),
        ..testing::services(stub.clone())
    })
    .with_limits(limits);
    let shutdown = CancellationToken::new();
    tokio::spawn(http::serve_on(
        listener,
        server,
        HttpConfig::new(address, auth),
        shutdown.clone(),
    ));
    (address, shutdown)
}

async fn call_tool(client: &reqwest::Client, address: SocketAddr, name: &str) -> Value {
    let params = json!({ "name": name, "arguments": {} });
    let response = client
        .post(format!("http://{address}/mcp"))
        .bearer_auth(TOKEN)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", MODERN)
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", name)
        .json(&request(1, "tools/call", params))
        .send()
        .await
        .expect("the server answers");
    let body = response.text().await.expect("a body");
    // A plain JSON body, or the one message of an event stream.
    let json = body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or(&body);
    let message: Value = serde_json::from_str(json).unwrap_or_else(|_| panic!("JSON: {body}"));
    message["result"].clone()
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn a_signed_in_user_has_a_bounded_number_of_calls_in_flight() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_for(Duration::from_millis(1_500));
    let (address, shutdown) = start(&stub, tight()).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client");

    let mut calls = JoinSet::new();
    for _ in 0..6 {
        let client = client.clone();
        calls.spawn(async move { call_tool(&client, address, "get_profile").await });
    }
    let (mut served, mut refused) = (0, 0);
    while let Some(result) = calls.join_next().await {
        let result = result.expect("the call does not panic");
        if result["isError"] == true {
            refused += 1;
            let message = text(&result);
            // An error the model can act on: what happened, what to do.
            assert!(
                message.contains("already has 2 tool calls running")
                    && message.contains("send fewer calls in parallel"),
                "{message}"
            );
            assert!(result.get("structuredContent").is_none(), "{result}");
        } else {
            served += 1;
            assert!(result["structuredContent"].is_object(), "{result}");
        }
    }
    assert_eq!((served, refused), (2, 4));
    assert_eq!(stub.calls().len(), 2, "refused calls never reached Steam");

    // The slots come back: the next call is served.
    stub.stall_for(Duration::ZERO);
    let after = call_tool(&client, address, "get_profile").await;
    assert_ne!(after["isError"], true, "{after}");

    // A call that only has to wait briefly is served, not refused.
    stub.stall_for(Duration::from_millis(100));
    let mut calls = JoinSet::new();
    for _ in 0..3 {
        let client = client.clone();
        calls.spawn(async move { call_tool(&client, address, "get_profile").await });
    }
    while let Some(result) = calls.join_next().await {
        let result = result.expect("the call does not panic");
        assert_ne!(result["isError"], true, "{result}");
    }
    shutdown.cancel();
}

/// Without a signed-in user there is one configured account and nobody to
/// protect it from: stdio is not budgeted.
#[tokio::test]
async fn the_configured_account_of_a_local_server_is_not_budgeted() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_for(Duration::from_millis(400));
    let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_transport(
        server(&stub).with_limits(tight()),
        server_io,
        CancellationToken::new(),
    ));
    let (reader, mut writer) = tokio::io::split(client_io);
    for id in 1..=6 {
        let params = json!({ "name": "get_profile", "arguments": {} });
        let mut line = request(id, "tools/call", params).to_string();
        line.push('\n');
        writer.write_all(line.as_bytes()).await.expect("write");
    }
    let mut lines = BufReader::new(reader).lines();
    for _ in 0..6 {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the server answers")
            .expect("read")
            .expect("still connected");
        let message: Value = serde_json::from_str(&line).expect("JSON");
        assert_ne!(message["result"]["isError"], true, "{message}");
    }
    assert_eq!(stub.calls().len(), 6);
}
