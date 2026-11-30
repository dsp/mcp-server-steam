//! Dynamic Client Registration (RFC 7591), for clients that cannot use a
//! Client ID Metadata Document.
//!
//! The endpoint is open to anyone by design, so everything about it is
//! bounded: the request size, the number and length of redirect URIs, the
//! length of the name, the rate per caller, and (in the store) the number
//! of clients kept.
//!
//! Only public clients exist here. No secret is issued, and a client that
//! asks for an authenticated token endpoint is refused rather than quietly
//! registered as something weaker than it asked for.
//!
//! ## What a registration flood can and cannot do
//!
//! The store keeps a bounded number of clients (1,000 by default). When it
//! is full it evicts only clients nobody depends on: ones that never
//! obtained a token and are past a short grace period, or ones idle for a
//! long time with no live codes, tokens or sign-ins under way. When no
//! client can go, the registration is refused and answered with `429`.
//!
//! - A flood cannot evict a client somebody uses or one that is in the
//!   middle of its first sign-in.
//! - A flood is slow: registrations are limited per caller address, so
//!   filling the table takes many addresses.
//! - Residual risk: while the table is full of fresh registrations, new
//!   clients cannot register until the grace period of the oldest ones
//!   ends. Clients that already registered keep working, and clients with
//!   a Client ID Metadata Document do not register at all.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use http::StatusCode;
use serde::Deserialize;
use serde_json::json;
use steam_mcp_storage::{ClientRegistration, NewOAuthClient};

use super::cimd::MAX_REDIRECT_URIS;
use super::pages::{MAX_CLIENT_NAME_CHARS, display_text};
use super::redirect::RedirectUri;
use super::secrets::random_id;
use super::{BodyError, OAuthServer, internal_error, oauth_error, read_body, too_many_requests};
use crate::http::client_ip::ClientIp;

/// What this server reads from a registration request. Every other member
/// (logo, policy and terms URIs, contacts, software statements) is
/// ignored: none of it is shown or trusted.
#[derive(Deserialize)]
struct Registration {
    redirect_uris: Option<Vec<String>>,
    client_name: Option<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
}

fn invalid_metadata(description: &str) -> Response {
    oauth_error(
        StatusCode::BAD_REQUEST,
        "invalid_client_metadata",
        description,
    )
}

pub(crate) async fn register(State(server): State<Arc<OAuthServer>>, request: Request) -> Response {
    if let Err(limited) = server.register_limit.hit(ClientIp::of(&request)) {
        return too_many_requests(limited);
    }
    let body = match read_body(request, "application/json").await {
        Ok(body) => body,
        Err(BodyError::ContentType) => {
            return invalid_metadata("Send the client metadata as application/json.");
        }
        Err(BodyError::TooLarge) => {
            return oauth_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_client_metadata",
                "The registration request is too large.",
            );
        }
        Err(BodyError::TooSlow) => {
            return oauth_error(
                StatusCode::REQUEST_TIMEOUT,
                "invalid_client_metadata",
                "The registration request did not arrive in time.",
            );
        }
    };
    let Ok(registration) = serde_json::from_slice::<Registration>(&body) else {
        return invalid_metadata("The body is not a JSON object of client metadata.");
    };

    if registration
        .token_endpoint_auth_method
        .as_deref()
        .is_some_and(|method| method != "none")
    {
        return invalid_metadata(
            "Only public clients are supported: token_endpoint_auth_method must be \"none\".",
        );
    }
    if registration
        .grant_types
        .as_ref()
        .is_some_and(|grants| !grants.iter().any(|grant| grant == "authorization_code"))
    {
        return invalid_metadata("grant_types must include \"authorization_code\".");
    }
    if registration
        .response_types
        .as_ref()
        .is_some_and(|types| !types.iter().any(|kind| kind == "code"))
    {
        return invalid_metadata("response_types must include \"code\".");
    }

    let redirect_uris = registration.redirect_uris.unwrap_or_default();
    if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            &format!("redirect_uris must list between 1 and {MAX_REDIRECT_URIS} URIs."),
        );
    }
    for uri in &redirect_uris {
        if let Err(reason) = RedirectUri::parse(uri) {
            // The reason names the rule, never the URI: it could be long
            // or hostile, and the client knows what it sent.
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                &format!("A redirect URI was refused: {reason}."),
            );
        }
    }
    let client_name = registration
        .client_name
        .map(|name| display_text(&name, MAX_CLIENT_NAME_CHARS))
        .filter(|name| !name.is_empty());

    let client_id = match random_id() {
        Ok(id) => id,
        Err(error) => return internal_error("cannot generate a client id", &error),
    };
    let stored = match server
        .store
        .register_client(NewOAuthClient {
            client_id,
            client_name,
            redirect_uris,
        })
        .await
    {
        Ok(ClientRegistration::Registered(stored)) => stored,
        Ok(ClientRegistration::AtCapacity { retry_after }) => {
            tracing::warn!("OAuth client registration refused: the client table is full");
            let mut response = oauth_error(
                StatusCode::TOO_MANY_REQUESTS,
                "temporarily_unavailable",
                "Client registration is full at the moment. Try again later.",
            );
            response.headers_mut().insert(
                http::header::RETRY_AFTER,
                http::HeaderValue::from(retry_after.as_secs().max(1)),
            );
            return response;
        }
        Err(error) => return internal_error("cannot store an OAuth client", &error),
    };
    tracing::debug!(
        redirect_uris = stored.redirect_uris.len(),
        "registered an OAuth client"
    );

    let mut body = json!({
        "client_id": stored.client_id,
        "client_id_issued_at": stored.created_at,
        "redirect_uris": stored.redirect_uris,
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
    });
    if let Some(name) = stored.client_name {
        body["client_name"] = json!(name);
    }
    super::json(StatusCode::CREATED, &body)
}
