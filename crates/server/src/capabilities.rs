//! What the client of one request can do beyond the core protocol.
//!
//! Protocol 2026-07-28 has no handshake: a client declares its capabilities
//! in the `_meta` of every request, and may declare different ones on
//! different requests. So this is answered per request and never cached.
//! Extensions are off unless the client opts in, and a server must fall
//! back to core behaviour for clients that do not.

use rmcp::RoleServer;
use rmcp::model::ClientCapabilities;
use rmcp::service::RequestContext;

/// MCP Apps: the client can render `ui://` views linked from tool `_meta`.
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// Tasks: the client can accept a task handle instead of an inline result.
pub const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";

/// The extensions a client declared on one request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientExtensions {
    /// The client declared [`UI_EXTENSION`].
    pub ui: bool,
    /// The client declared [`TASKS_EXTENSION`].
    pub tasks: bool,
}

impl ClientExtensions {
    /// Reads the extensions from a request. Uses the request's own
    /// capabilities rather than connection state, which does not exist on
    /// stateless transports.
    pub fn of(context: &RequestContext<RoleServer>) -> Self {
        Self::from_capabilities(context.client_capabilities().as_ref())
    }

    /// Reads the extensions from declared capabilities; `None` (a request
    /// without capabilities) declares nothing.
    pub fn from_capabilities(capabilities: Option<&ClientCapabilities>) -> Self {
        let declared = |id: &str| {
            capabilities
                .and_then(|caps| caps.extensions.as_ref())
                .is_some_and(|extensions| extensions.contains_key(id))
        };
        ClientExtensions {
            ui: declared(UI_EXTENSION),
            tasks: declared(TASKS_EXTENSION),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities(value: serde_json::Value) -> ClientCapabilities {
        serde_json::from_value(value).expect("client capabilities")
    }

    #[test]
    fn nothing_is_assumed() {
        assert_eq!(
            ClientExtensions::from_capabilities(None),
            ClientExtensions::default()
        );
        let plain = capabilities(serde_json::json!({ "elicitation": {} }));
        assert_eq!(
            ClientExtensions::from_capabilities(Some(&plain)),
            ClientExtensions::default()
        );
    }

    #[test]
    fn declared_extensions_are_detected_independently() {
        let ui = capabilities(serde_json::json!({
            "extensions": { UI_EXTENSION: { "mimeTypes": ["text/html;profile=mcp-app"] } }
        }));
        assert_eq!(
            ClientExtensions::from_capabilities(Some(&ui)),
            ClientExtensions {
                ui: true,
                tasks: false
            }
        );
        let both = capabilities(serde_json::json!({
            "extensions": { UI_EXTENSION: {}, TASKS_EXTENSION: {} }
        }));
        assert_eq!(
            ClientExtensions::from_capabilities(Some(&both)),
            ClientExtensions {
                ui: true,
                tasks: true
            }
        );
        let other = capabilities(serde_json::json!({
            "extensions": { "com.example/other": {} }
        }));
        assert_eq!(
            ClientExtensions::from_capabilities(Some(&other)),
            ClientExtensions::default()
        );
    }
}
