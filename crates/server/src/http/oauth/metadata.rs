//! The two discovery documents.
//!
//! A client that got a `401` from `/mcp` follows the challenge to the
//! protected resource metadata (RFC 9728), learns the authorization
//! server from it, and reads that server's metadata (RFC 8414). Both
//! documents are public, static for the life of the process, and built
//! from the configured public URL only.

use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use http::header;
use serde_json::{Value, json};

use super::urls::{AUTHORIZE_PATH, REGISTER_PATH, REVOKE_PATH, TOKEN_PATH};
use super::{OAuthServer, SCOPE_OFFLINE_ACCESS, SCOPE_STEAM};

/// Public and unchanging, so clients and proxies may keep it for a while.
fn document(body: &Value) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        body.to_string(),
    )
        .into_response()
}

impl OAuthServer {
    /// RFC 9728. `resource` is exactly the URL a user enters in a client,
    /// and exactly one authorization server is listed: hosted clients
    /// compare the first and use only the first of the second.
    pub(crate) fn protected_resource_metadata(&self) -> Value {
        json!({
            "resource": self.urls.resource(),
            "authorization_servers": [self.urls.issuer()],
            // `offline_access` is deliberately absent: it is not needed
            // to use the resource, and the MCP specification asks
            // resources not to advertise it.
            "scopes_supported": [SCOPE_STEAM],
            "bearer_methods_supported": ["header"],
            "resource_name": "Steam advisor (mcp-server-steam)",
        })
    }

    /// RFC 8414, with the additions MCP clients look for.
    pub(crate) fn authorization_server_metadata(&self) -> Value {
        json!({
            "issuer": self.urls.issuer(),
            "authorization_endpoint": self.urls.endpoint(AUTHORIZE_PATH),
            "token_endpoint": self.urls.endpoint(TOKEN_PATH),
            "registration_endpoint": self.urls.endpoint(REGISTER_PATH),
            "revocation_endpoint": self.urls.endpoint(REVOKE_PATH),
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "revocation_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": [SCOPE_STEAM, SCOPE_OFFLINE_ACCESS],
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        })
    }
}

pub(crate) async fn protected_resource(State(server): State<Arc<OAuthServer>>) -> Response {
    document(&server.protected_resource_metadata())
}

/// Also served as `/.well-known/openid-configuration`, for clients that
/// only probe that name. This server is not an OpenID provider: the
/// document is the same OAuth metadata under a second URL.
pub(crate) async fn authorization_server(State(server): State<Arc<OAuthServer>>) -> Response {
    document(&server.authorization_server_metadata())
}
