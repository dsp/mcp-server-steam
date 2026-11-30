//! `/token` and `/revoke`.
//!
//! The token endpoint turns an authorization code into tokens, and a
//! refresh token into the next pair. The store guarantees what needs
//! atomicity: a code is redeemed once and a second attempt revokes what
//! the first obtained; a refresh token is rotated once and a second
//! presentation revokes its whole family. Everything a code or token was
//! *bound to* is checked here, because the store only keeps it:
//!
//! - the client (`client_id` must be the one the code or token was issued
//!   to, and a registered client must still exist);
//! - the redirect URI, character for character, when the client sends it;
//! - PKCE: the verifier must hash to the challenge from `/authorize`;
//! - the audience: the code or token must be for this server's MCP
//!   endpoint, and a `resource` parameter must name it;
//! - the allow-list, again, so that removing an account ends its session
//!   at the next refresh at the latest.
//!
//! Clients are public: there is no client secret, and a request that
//! tries to authenticate is refused instead of being quietly accepted as
//! something weaker than its sender believes.
//!
//! Refresh tokens are always issued, whether or not `offline_access` was
//! requested. Hosted clients do not reliably ask for it, and a session
//! that ended every hour would send the user through Steam each time.
//!
//! The rate limit counts requests that fail. One that succeeds (a code
//! that redeems, a refresh token that rotates) is never refused for what
//! anybody did from the same address; see `ratelimit` for why. A failed
//! request costs little: what does not have the shape of a code or token
//! is refused without a lookup.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use http::{HeaderValue, StatusCode, header};
use serde_json::json;
use steam_mcp_storage::{
    CodeRedemption, NewToken, RefreshRotation, RotationOutcome, SecretHash, SuccessorToken,
    TokenIssue, TokenKind,
};

use super::cimd::{MAX_CLIENT_ID_BYTES, MetadataUrl};
use super::ratelimit::RateLimiter;
use super::secrets::{is_code_verifier, is_secret_shaped, pkce_matches, random_secret};
use super::{
    ACCESS_TOKEN_TTL_SECONDS, BodyError, OAuthServer, Params, REFRESH_TOKEN_TTL_SECONDS, Repeated,
    has_scope, internal_error, normalize_scope, oauth_error, read_body, too_many_requests,
};
use crate::http::client_ip::ClientIp;
use std::net::IpAddr;

pub(crate) const CODE_PREFIX: &str = "smcp_ac_";
pub(crate) const ACCESS_PREFIX: &str = "smcp_at_";
const REFRESH_PREFIX: &str = "smcp_rt_";

/// Lets a request that succeeded through and counts one that failed.
/// Once `caller` has used up its failures, further ones are answered `429`
/// instead of with their own error.
fn count_failure(limiter: &RateLimiter, caller: IpAddr, response: Response) -> Response {
    if response.status().is_success() {
        return response;
    }
    match limiter.hit(caller) {
        Ok(()) => response,
        Err(limited) => too_many_requests(limited),
    }
}

fn invalid_request(description: &str) -> Response {
    oauth_error(StatusCode::BAD_REQUEST, "invalid_request", description)
}

/// One message for every reason a grant is refused: which check failed is
/// in the log, not in the response.
fn invalid_grant() -> Response {
    oauth_error(
        StatusCode::BAD_REQUEST,
        "invalid_grant",
        "The authorization code or refresh token is invalid, expired, already used, or was \
         issued to a different client.",
    )
}

fn invalid_client(description: &str) -> Response {
    oauth_error(StatusCode::BAD_REQUEST, "invalid_client", description)
}

fn invalid_target() -> Response {
    oauth_error(
        StatusCode::BAD_REQUEST,
        "invalid_target",
        "The resource parameter does not name this server's MCP endpoint.",
    )
}

/// A form whose parameters may each appear once.
struct Form(Params);

impl Form {
    fn get(&self, name: &str) -> Result<Option<&str>, Response> {
        self.0
            .get(name)
            .map_err(|Repeated| invalid_request(&format!("{name} is sent more than once.")))
    }

    fn require(&self, name: &str) -> Result<&str, Response> {
        self.get(name)?
            .ok_or_else(|| invalid_request(&format!("{name} is missing.")))
    }
}

/// Reads the form of a token or revocation request, or says why not.
async fn read_form(request: Request) -> Result<Form, Response> {
    if request.headers().contains_key(header::AUTHORIZATION) {
        // RFC 6749, section 5.2: a client that tried to authenticate with
        // a header gets 401 and a challenge.
        let mut response = oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "This server only has public clients: do not send client credentials.",
        );
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"mcp-server-steam\""),
        );
        return Err(response);
    }
    let body = match read_body(request, "application/x-www-form-urlencoded").await {
        Ok(body) => body,
        Err(BodyError::ContentType) => {
            return Err(invalid_request(
                "Send the request as application/x-www-form-urlencoded.",
            ));
        }
        Err(BodyError::TooLarge) => {
            return Err(oauth_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request",
                "The request is too large.",
            ));
        }
        Err(BodyError::TooSlow) => {
            return Err(oauth_error(
                StatusCode::REQUEST_TIMEOUT,
                "invalid_request",
                "The request body did not arrive in time.",
            ));
        }
    };
    let form = Form(Params::parse(&body));
    if form.get("client_secret")?.is_some() {
        return Err(invalid_client(
            "This server only has public clients: do not send client credentials.",
        ));
    }
    Ok(form)
}

pub(crate) async fn token(State(server): State<Arc<OAuthServer>>, request: Request) -> Response {
    let caller = ClientIp::of(&request);
    let outcome = async {
        let form = read_form(request).await?;
        match form.get("grant_type")? {
            Some("authorization_code") => server.exchange_code(&form).await,
            Some("refresh_token") => server.refresh(&form).await,
            Some(_) => Err(oauth_error(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                "Supported grant types: authorization_code, refresh_token.",
            )),
            None => Err(invalid_request("grant_type is missing.")),
        }
    };
    let response = outcome.await.unwrap_or_else(|response| response);
    count_failure(&server.token_limit, caller, response)
}

/// A freshly minted token pair. The plaintext exists only here, on its
/// way to the client.
struct Minted {
    access: String,
    refresh: String,
}

impl Minted {
    fn new() -> Result<Self, Response> {
        match (random_secret(ACCESS_PREFIX), random_secret(REFRESH_PREFIX)) {
            (Ok(access), Ok(refresh)) => Ok(Minted { access, refresh }),
            (Err(error), _) | (_, Err(error)) => {
                Err(internal_error("cannot generate tokens", &error))
            }
        }
    }

    /// RFC 6749, section 5.1.
    fn response(self, scope: &str) -> Response {
        super::json(
            StatusCode::OK,
            &json!({
                "access_token": self.access,
                "token_type": "Bearer",
                "expires_in": ACCESS_TOKEN_TTL_SECONDS,
                "refresh_token": self.refresh,
                "scope": scope,
            }),
        )
    }
}

impl OAuthServer {
    /// The client making a token request: named, and, if it is a
    /// registered one, still registered. A client that identifies itself
    /// by a metadata URL has no record here; its URL is its identity.
    async fn token_client<'a>(&self, form: &'a Form) -> Result<&'a str, Response> {
        let client_id = form
            .get("client_id")?
            .filter(|id| id.len() <= MAX_CLIENT_ID_BYTES)
            .ok_or_else(|| invalid_client("client_id is missing."))?;
        if self.client_exists(client_id).await? {
            Ok(client_id)
        } else {
            Err(invalid_client(
                "This client is not registered here, or its registration has expired.",
            ))
        }
    }

    pub(crate) async fn client_exists(&self, client_id: &str) -> Result<bool, Response> {
        if MetadataUrl::is_candidate(client_id) {
            return Ok(MetadataUrl::parse(client_id).is_ok());
        }
        match self.store.get_client(client_id).await {
            Ok(client) => Ok(client.is_some()),
            Err(error) => Err(internal_error("cannot load an OAuth client", &error)),
        }
    }

    /// A `resource` parameter is optional on the token endpoint, but when
    /// present it must name this server (RFC 8707).
    fn check_resource(&self, form: &Form) -> Result<(), Response> {
        match form.get("resource")? {
            Some(resource) if !self.urls.is_resource(resource) => Err(invalid_target()),
            _ => Ok(()),
        }
    }

    fn expiry(&self, ttl_seconds: u64) -> i64 {
        self.clock.now().saturating_add_unsigned(ttl_seconds)
    }

    async fn exchange_code(&self, form: &Form) -> Result<Response, Response> {
        let code = form.require("code")?;
        let verifier = form.require("code_verifier")?;
        let redirect_uri = form.get("redirect_uri")?;
        self.check_resource(form)?;
        if !is_code_verifier(verifier) {
            return Err(invalid_request(
                "code_verifier must be 43 to 128 unreserved characters.",
            ));
        }
        // What does not look like a code is refused before anything is
        // looked up, the client included.
        if !is_secret_shaped(code, CODE_PREFIX) {
            return Err(invalid_grant());
        }
        let client_id = self.token_client(form).await?;

        let redemption = self
            .store
            .take_code(&SecretHash::of(code))
            .await
            .map_err(|error| internal_error("cannot redeem an authorization code", &error))?;
        let granted = match redemption {
            CodeRedemption::Redeemed(granted) => granted,
            CodeRedemption::Replayed { .. } => {
                // The store has revoked everything the first redemption
                // obtained. Either the client or somebody else holds a
                // stolen code.
                tracing::warn!("an authorization code was presented twice; its tokens are revoked");
                return Err(invalid_grant());
            }
            CodeRedemption::Invalid => return Err(invalid_grant()),
        };
        // The code is spent now, whatever the checks below say: a request
        // that fails them does not get a second try with the same code.
        let refuse = |reason: &'static str| {
            tracing::warn!(reason, "refused an authorization code exchange");
            invalid_grant()
        };
        if granted.client_id != client_id {
            return Err(refuse("the code was issued to a different client"));
        }
        // OAuth 2.1 no longer sends the redirect URI here (PKCE binds the
        // code to the client instance), but when a client does send it,
        // it must be the one from the authorization request.
        if redirect_uri.is_some_and(|uri| uri != granted.redirect_uri) {
            return Err(refuse(
                "the redirect URI differs from the authorization request",
            ));
        }
        if !pkce_matches(verifier, &granted.code_challenge) {
            return Err(refuse("the PKCE verifier does not match the challenge"));
        }
        let Some(resource) = granted
            .resource
            .filter(|resource| self.urls.is_resource(resource))
        else {
            return Err(refuse("the code is not for this server's MCP endpoint"));
        };
        if !self.policy.allows(granted.steam_id) {
            tracing::info!(
                steam_id = %granted.steam_id,
                "token refused: the account is not on the allow-list"
            );
            return Err(invalid_grant());
        }

        let minted = Minted::new()?;
        let token = |secret: &str, kind, ttl| NewToken {
            hash: SecretHash::of(secret),
            kind,
            family_id: granted.family_id.clone(),
            client_id: granted.client_id.clone(),
            steam_id: granted.steam_id,
            scope: granted.scope.clone(),
            resource: Some(resource.clone()),
            expires_at: self.expiry(ttl),
        };
        let issued = self
            .store
            .insert_tokens(vec![
                token(&minted.access, TokenKind::Access, ACCESS_TOKEN_TTL_SECONDS),
                token(
                    &minted.refresh,
                    TokenKind::Refresh,
                    REFRESH_TOKEN_TTL_SECONDS,
                ),
            ])
            .await
            .map_err(|error| internal_error("cannot store tokens", &error))?;
        match issued {
            TokenIssue::Stored => {}
            // The code was replayed while this request was under way. The
            // minted tokens were not stored and are dropped here.
            TokenIssue::FamilyRevoked => return Err(refuse("the grant was revoked meanwhile")),
        }
        self.mark_client_used(client_id).await;
        tracing::debug!(steam_id = %granted.steam_id, "issued tokens for an authorization code");
        Ok(minted.response(&granted.scope))
    }

    async fn refresh(&self, form: &Form) -> Result<Response, Response> {
        let presented = form.require("refresh_token")?;
        self.check_resource(form)?;
        // A scope this server does not have is refused before anything is
        // spent. Whether the request stays within what was granted can
        // only be told once the token is known.
        let requested_scope = match form.get("scope")? {
            None => None,
            Some(requested) => Some(normalize_scope(requested).ok_or_else(|| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_scope",
                    "Supported scopes: steam, offline_access.",
                )
            })?),
        };
        if !is_secret_shaped(presented, REFRESH_PREFIX) {
            return Err(invalid_grant());
        }
        let client_id = self.token_client(form).await?;

        // Always through the rotation, with whatever was presented: only
        // the rotation recognises a token that was used before.
        let minted = Minted::new()?;
        let outcome = self
            .store
            .rotate_refresh_token(RefreshRotation {
                presented: SecretHash::of(presented),
                client_id: client_id.to_owned(),
                access: SuccessorToken {
                    hash: SecretHash::of(&minted.access),
                    expires_at: self.expiry(ACCESS_TOKEN_TTL_SECONDS),
                },
                refresh: SuccessorToken {
                    hash: SecretHash::of(&minted.refresh),
                    expires_at: self.expiry(REFRESH_TOKEN_TTL_SECONDS),
                },
            })
            .await
            .map_err(|error| internal_error("cannot rotate a refresh token", &error))?;
        let record = match outcome {
            RotationOutcome::Rotated { access } => access,
            RotationOutcome::Reused { .. } => {
                // The store has revoked the family: two parties hold this
                // token, and one of them should not.
                tracing::warn!("a refresh token was presented twice; its family is revoked");
                return Err(invalid_grant());
            }
            RotationOutcome::Invalid => return Err(invalid_grant()),
        };

        // The successors exist now. Any reason not to hand them out ends
        // the whole grant, so nothing usable is left behind unseen.
        let revoke = |reason: &'static str| async move {
            tracing::warn!(reason, "refused a token refresh and revoked the grant");
            if let Err(error) = self.store.revoke_family(&record.family_id).await {
                tracing::error!(%error, "cannot revoke a token family");
            }
        };
        if !self.policy.allows(record.steam_id) {
            tracing::info!(
                steam_id = %record.steam_id,
                "refresh refused: the account is not on the allow-list"
            );
            revoke("the account is no longer allowed").await;
            return Err(invalid_grant());
        }
        if !record
            .resource
            .as_deref()
            .is_some_and(|resource| self.urls.is_resource(resource))
        {
            revoke("the token is not for this server's MCP endpoint").await;
            return Err(invalid_grant());
        }
        // RFC 6749, section 6: a refresh may ask for less, never for more.
        if let Some(requested) = &requested_scope {
            let within = requested
                .split(' ')
                .all(|scope| has_scope(&record.scope, scope));
            if !within {
                revoke("the request asked for more scope than was granted").await;
                return Err(oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_scope",
                    "A refresh cannot add scopes. Start a new authorization to get them.",
                ));
            }
        }
        self.mark_client_used(client_id).await;
        tracing::debug!(steam_id = %record.steam_id, "rotated a refresh token");
        // The new tokens carry the scope that was granted. It is stated in
        // the response, so a client that asked for less knows.
        Ok(minted.response(&record.scope))
    }
}

/// RFC 7009. Possession of the token is what authorizes revoking it:
/// clients are public, so there is nothing else to check, and a token that
/// leaked is better revoked by whoever found it than left alone.
///
/// Revoking either token of a grant ends the whole grant. The answer is
/// `200` whether or not the token existed, so the endpoint cannot be used
/// to test tokens. (A caller that keeps sending things that are not
/// tokens is answered `429` after a while, like for any other failure.)
pub(crate) async fn revoke(State(server): State<Arc<OAuthServer>>, request: Request) -> Response {
    let caller = ClientIp::of(&request);
    let outcome = async {
        let form = read_form(request).await?;
        let token = form.require("token")?;
        let kind = if is_secret_shaped(token, ACCESS_PREFIX) {
            TokenKind::Access
        } else if is_secret_shaped(token, REFRESH_PREFIX) {
            TokenKind::Refresh
        } else {
            return Ok(false);
        };
        let found = server
            .store
            .find_token(&SecretHash::of(token), kind)
            .await
            .map_err(|error| internal_error("cannot look up a token", &error))?;
        let Some(record) = found else {
            return Ok(false);
        };
        server
            .store
            .revoke_family(&record.family_id)
            .await
            .map_err(|error| internal_error("cannot revoke a token family", &error))?;
        tracing::debug!(steam_id = %record.steam_id, "a client revoked its tokens");
        Ok(true)
    };
    let done = super::json(StatusCode::OK, &json!({}));
    match outcome.await {
        Ok(true) => done,
        // Nothing was revoked: answered the same, but counted.
        Ok(false) => match server.token_limit.hit(caller) {
            Ok(()) => done,
            Err(limited) => too_many_requests(limited),
        },
        Err(response) => count_failure(&server.token_limit, caller, response),
    }
}
