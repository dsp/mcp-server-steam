//! Shared helpers for the integration tests.
#![allow(dead_code)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mcp_server_steam::testing::{self, StubAdvisor};
use mcp_server_steam::{Identity, Services, SteamMcpServer};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    JsonObject, ProgressNotificationParam, ProtocolVersion,
};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::{ClientHandler, ClientLifecycleMode, RoleClient};
use serde_json::{Value, json};

/// The protocol revision the server is written for.
pub const MODERN: &str = "2026-07-28";

/// Nothing in these tests should take anywhere near this long.
pub const PATIENCE: Duration = Duration::from_secs(10);

pub type Client = RunningService<RoleClient, TestClient>;

/// An rmcp client that remembers the progress notifications it received.
#[derive(Clone, Default)]
pub struct TestClient {
    progress: Arc<Mutex<Vec<ProgressNotificationParam>>>,
}

impl TestClient {
    pub fn progress(&self) -> Vec<ProgressNotificationParam> {
        self.progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ClientHandler for TestClient {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("steam-test-client", "0.0.1"),
        )
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params);
    }
}

/// The stateless lifecycle, pinned to the one revision the server speaks.
pub fn modern() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

/// A server around `stub` in which every request acts as the fixture user.
pub fn server(stub: &Arc<StubAdvisor>) -> SteamMcpServer {
    SteamMcpServer::new(testing::services(stub.clone()))
}

/// A server that only serves authenticated requests.
pub fn server_requiring_auth(stub: &Arc<StubAdvisor>) -> SteamMcpServer {
    SteamMcpServer::new(Services {
        identity: Identity::authenticated_only(),
        ..testing::services(stub.clone())
    })
}

pub fn args(value: Value) -> JsonObject {
    match value {
        Value::Object(object) => object,
        other => panic!("tool arguments must be an object, got {other}"),
    }
}

pub fn call(name: &'static str, arguments: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(name).with_arguments(args(arguments))
}

/// The single text block every tool result carries.
pub fn text(result: &CallToolResult) -> &str {
    assert_eq!(result.content.len(), 1, "one content block: {result:?}");
    &result.content[0]
        .as_text()
        .expect("the content block is text")
        .text
}

/// The `_meta` every 2026-07-28 request carries.
pub fn request_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": { "name": "wire-test", "version": "0.0.1" },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

/// A JSON-RPC request carrying the modern `_meta`. Keys the caller put in
/// `params._meta` win, so a test can send a progress token or a wrong version.
pub fn request(id: u64, method: &str, params: Value) -> Value {
    let mut params = args(params);
    let mut meta = args(request_meta());
    if let Some(Value::Object(own)) = params.remove("_meta") {
        meta.extend(own);
    }
    params.insert("_meta".to_owned(), Value::Object(meta));
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}
