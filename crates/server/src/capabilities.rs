//! What the client of one request can do beyond the core protocol.
//!
//! Protocol 2026-07-28 has no handshake: a client declares its capabilities
//! in the `_meta` of every request, and may declare different ones on
//! different requests. So this is answered per request and never cached.
//! Extensions are off unless the client opts in, and a server must fall
//! back to core behaviour for clients that do not.
//!
//! The third extension this server implements, Skills, has no entry here:
//! only the server declares it, so there is nothing to read from a request.

use rmcp::RoleServer;
use rmcp::model::{ClientCapabilities, ProtocolVersion};
use rmcp::service::RequestContext;

use crate::ui;

/// MCP Apps: the client can render `ui://` views linked from tool `_meta`.
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// Tasks: the client can accept a task handle instead of an inline result.
pub const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";

/// The extensions a client declared on one request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientExtensions {
    /// The client declared [`UI_EXTENSION`] and renders this server's kind
    /// of view.
    pub ui: bool,
    /// The client declared [`TASKS_EXTENSION`].
    pub tasks: bool,
}

impl ClientExtensions {
    /// Reads the extensions from a request. Uses the request's own
    /// capabilities rather than connection state, which does not exist on
    /// stateless transports.
    ///
    /// Tasks count only on 2026-07-28: the extension's wire format belongs
    /// to that revision, and the older revisions served under
    /// `--legacy-protocol` have a different, incompatible task feature.
    pub fn of(context: &RequestContext<RoleServer>) -> Self {
        let mut declared = Self::from_capabilities(context.client_capabilities().as_ref());
        declared.tasks &= context.protocol_version() == Some(ProtocolVersion::V_2026_07_28);
        declared
    }

    /// Reads the extensions from declared capabilities; `None` (a request
    /// without capabilities) declares nothing.
    pub fn from_capabilities(capabilities: Option<&ClientCapabilities>) -> Self {
        let settings = |id: &str| {
            capabilities
                .and_then(|caps| caps.extensions.as_ref())
                .and_then(|extensions| extensions.get(id))
        };
        // A host lists the view formats it renders. One that lists formats
        // but not ours cannot show these views; one that lists nothing is
        // taken at its word that it supports the extension.
        let ui = settings(UI_EXTENSION).is_some_and(|ui| match ui.get("mimeTypes") {
            Some(serde_json::Value::Array(types)) => types.iter().any(|mime| mime == ui::MIME_TYPE),
            _ => true,
        });
        ClientExtensions {
            ui,
            tasks: settings(TASKS_EXTENSION).is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(value: serde_json::Value) -> ClientExtensions {
        let capabilities: ClientCapabilities =
            serde_json::from_value(value).expect("client capabilities");
        ClientExtensions::from_capabilities(Some(&capabilities))
    }

    #[test]
    fn nothing_is_assumed() {
        assert_eq!(
            ClientExtensions::from_capabilities(None),
            ClientExtensions::default()
        );
        assert_eq!(
            declared(serde_json::json!({ "elicitation": {} })),
            ClientExtensions::default()
        );
    }

    #[test]
    fn declared_extensions_are_detected_independently() {
        let ui = declared(serde_json::json!({
            "extensions": { UI_EXTENSION: { "mimeTypes": ["text/html;profile=mcp-app"] } }
        }));
        assert_eq!(
            ui,
            ClientExtensions {
                ui: true,
                tasks: false
            }
        );
        let both = declared(serde_json::json!({
            "extensions": { UI_EXTENSION: {}, TASKS_EXTENSION: {} }
        }));
        assert_eq!(
            both,
            ClientExtensions {
                ui: true,
                tasks: true
            }
        );
        let other = declared(serde_json::json!({
            "extensions": { "com.example/other": {} }
        }));
        assert_eq!(other, ClientExtensions::default());
    }

    #[test]
    fn a_host_that_renders_only_other_formats_gets_no_view() {
        let other_format = declared(serde_json::json!({
            "extensions": { UI_EXTENSION: { "mimeTypes": ["text/html;profile=other"] } }
        }));
        assert!(!other_format.ui);
        let several = declared(serde_json::json!({
            "extensions": { UI_EXTENSION: {
                "mimeTypes": ["text/html;profile=other", "text/html;profile=mcp-app"]
            } }
        }));
        assert!(several.ui);
    }
}
