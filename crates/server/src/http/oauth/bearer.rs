//! The resource-server side: which bearer tokens `/mcp` accepts.
//!
//! A request is served only if all of this holds, checked in this order:
//!
//! 1. it carries `Authorization: Bearer <token>` (a token in the query
//!    string is never looked at);
//! 2. the token is a current access token: known by its hash, not
//!    expired, not revoked, and not a refresh token;
//! 3. it was issued for this server's MCP endpoint (its audience);
//! 4. the client it was issued to still exists;
//! 5. the account it stands for is still allowed to sign in;
//! 6. it carries the `steam` scope.
//!
//! Anything else is answered here, before the request reaches the MCP
//! service, so a rejected request costs one indexed lookup at most and no
//! call to Steam.

use std::net::IpAddr;

use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use steam_mcp_storage::{SecretHash, TokenKind};

use super::urls::ServerUrls;
use super::{OAuthServer, SCOPE_STEAM, has_scope};
use crate::http::auth::presented_bearer;
use crate::identity::AuthedUser;

/// Longest token looked up. Real ones are 51 bytes.
const MAX_TOKEN_BYTES: usize = 256;

/// The `WWW-Authenticate` values, built once from the configured URLs.
pub(crate) struct Challenges {
    /// No token: tells the client where to start (RFC 9728, section 5.1).
    missing: HeaderValue,
    /// A token that is not acceptable (RFC 6750, section 3.1).
    invalid: HeaderValue,
    /// A valid token without the needed scope.
    insufficient: HeaderValue,
}

impl Challenges {
    pub(crate) fn new(urls: &ServerUrls) -> Self {
        let base = format!(
            "Bearer resource_metadata=\"{}\", scope=\"{SCOPE_STEAM}\"",
            urls.resource_metadata()
        );
        let value = |text: String| {
            // The metadata URL comes from the validated public URL: ASCII
            // without quotes or control characters.
            HeaderValue::from_str(&text).expect("challenges are plain ASCII")
        };
        Challenges {
            invalid: value(format!("{base}, error=\"invalid_token\"")),
            insufficient: value(format!("{base}, error=\"insufficient_scope\"")),
            missing: value(base),
        }
    }
}

fn challenge(status: StatusCode, value: &HeaderValue, body: &'static str) -> Response {
    (
        status,
        [
            (header::WWW_AUTHENTICATE, value.clone()),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

impl OAuthServer {
    /// Authenticates one request to `/mcp`, or produces the response that
    /// refuses it. `caller` is only used to limit failed attempts.
    pub(crate) async fn authenticate(
        &self,
        headers: &HeaderMap,
        caller: IpAddr,
    ) -> Result<AuthedUser, Response> {
        let Some(token) = presented_bearer(headers) else {
            return Err(challenge(
                StatusCode::UNAUTHORIZED,
                &self.challenges.missing,
                "Unauthorized: sign in through the authorization server named in the \
                 WWW-Authenticate header.",
            ));
        };
        // A caller that keeps presenting bad tokens is not looked up any
        // more until its window ends.
        if let Some(limited) = self.failed_bearer_limit.is_exhausted(caller) {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                [(
                    header::RETRY_AFTER,
                    HeaderValue::from(limited.retry_after_seconds),
                )],
                "Too Many Requests: too many invalid tokens from this address.",
            )
                .into_response());
        }
        let invalid = |reason: &'static str| {
            let _ = self.failed_bearer_limit.hit(caller);
            tracing::debug!(reason, "rejected a bearer token");
            challenge(
                StatusCode::UNAUTHORIZED,
                &self.challenges.invalid,
                "Unauthorized: the access token is not valid for this server.",
            )
        };
        if token.len() > MAX_TOKEN_BYTES {
            return Err(invalid("too long to be a token"));
        }
        let record = match self
            .store
            .find_token(&SecretHash::of(token), TokenKind::Access)
            .await
        {
            Ok(Some(record)) => record,
            Ok(None) => return Err(invalid("unknown, expired or revoked")),
            Err(error) => {
                tracing::error!(%error, "cannot look up an access token");
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Service Unavailable: the token could not be checked. Try again.",
                )
                    .into_response());
            }
        };
        if !record
            .resource
            .as_deref()
            .is_some_and(|resource| resource == self.urls.resource())
        {
            return Err(invalid("issued for a different audience"));
        }
        match self.client_exists(&record.client_id).await {
            Ok(true) => {}
            Ok(false) => return Err(invalid("its client is no longer registered")),
            Err(response) => return Err(response),
        }
        if !self.policy.allows(record.steam_id) {
            tracing::debug!(steam_id = %record.steam_id, "the account is no longer allowed");
            return Err(invalid("its account is no longer allowed"));
        }
        if !has_scope(&record.scope, SCOPE_STEAM) {
            return Err(challenge(
                StatusCode::FORBIDDEN,
                &self.challenges.insufficient,
                "Forbidden: the access token lacks the `steam` scope.",
            ));
        }
        Ok(AuthedUser {
            steam_id: record.steam_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_point_at_the_resource_metadata() {
        let urls =
            ServerUrls::new(&"https://steam.example.com".parse().expect("url")).expect("urls");
        let challenges = Challenges::new(&urls);
        let metadata = "resource_metadata=\"https://steam.example.com/.well-known/oauth-protected-resource/mcp\"";
        assert_eq!(
            challenges.missing,
            format!("Bearer {metadata}, scope=\"steam\"").as_str()
        );
        assert_eq!(
            challenges.invalid,
            format!("Bearer {metadata}, scope=\"steam\", error=\"invalid_token\"").as_str()
        );
        assert_eq!(
            challenges.insufficient,
            format!("Bearer {metadata}, scope=\"steam\", error=\"insufficient_scope\"").as_str()
        );
    }
}
