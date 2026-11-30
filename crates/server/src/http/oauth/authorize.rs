//! The browser half of the flow: `/authorize`, the return from Steam, the
//! consent page and the decision.
//!
//! One pending authorization (a "transaction" in the store) carries a
//! request from `/authorize` to the decision. Three things keep it from
//! being steered by anyone but the user who started it:
//!
//! - **The sign-in cookie.** `/authorize` sets a random secret as a
//!   cookie and stores its hash in the transaction. Every later step
//!   requires the cookie. A link to somebody else's half-finished sign-in
//!   (login CSRF: "finish *my* sign-in in *your* browser") therefore goes
//!   nowhere, because the victim's browser does not hold the cookie.
//! - **The form token.** The consent form carries a token derived from
//!   the transaction and the cookie secret, so a decision can only be
//!   posted from a page this server rendered for this browser.
//! - **Single use.** The decision removes the transaction atomically; an
//!   OpenID assertion's nonce is accepted once; a refused sign-in consumes
//!   the transaction.
//!
//! Errors come in two kinds (RFC 6749, section 4.1.2.1). Until the client
//! and its redirect URI are established, the user gets an error page and
//! is sent nowhere: redirecting on the word of an unverified request would
//! make this server an open redirector. After that, errors go back to the
//! client's redirect URI with `error`, `state` and `iss`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use steam_mcp_client::openid::{self, NONCE_MAX_AGE, OpenIdError};
use steam_mcp_core::SteamId;
use steam_mcp_storage::{NewAuthorizationCode, NewPendingAuthorization, PendingAuthorization};
use url::Url;

use super::clients::{ClientError, verified_host};
use super::pages::{self, ClientLabel, Consent};
use super::ratelimit::Limited;
use super::redirect::RedirectUri;
use super::secrets::{
    constant_time_eq, derive, is_random_id, is_s256_challenge, random_id, random_secret,
};
use super::urls::ServerUrls;
use super::{
    AUTHORIZATION_TTL_SECONDS, BodyError, CODE_TTL_SECONDS, OAuthServer, Params, Repeated,
    SCOPE_STEAM, normalize_scope, read_body,
};
use crate::http::client_ip::ClientIp;
use crate::http::origin::Origin;
use steam_mcp_storage::SecretHash;

/// Longest accepted `state`. It is opaque to this server and only echoed,
/// but it is stored for ten minutes per pending authorization.
const MAX_STATE_BYTES: usize = 1_024;

/// How long the consent page waits for Steam to name the account.
const PERSONA_TIMEOUT: Duration = Duration::from_secs(3);

const COOKIE_LABEL: &str = "steam-mcp sign-in cookie";
const FORM_LABEL: &str = "steam-mcp consent form";

// ---------------------------------------------------------------------------
// The sign-in cookie
// ---------------------------------------------------------------------------

impl OAuthServer {
    /// With https the `__Host-` prefix makes browsers refuse the cookie
    /// unless it is `Secure`, has `Path=/` and no `Domain`, so a sibling
    /// subdomain cannot plant one.
    fn cookie_name(&self) -> &'static str {
        if self.urls.is_secure() {
            "__Host-steam-mcp-signin"
        } else {
            "steam-mcp-signin"
        }
    }

    fn cookie(&self, value: &str, max_age_seconds: u64) -> HeaderValue {
        let secure = if self.urls.is_secure() {
            "; Secure"
        } else {
            ""
        };
        // `Lax`, not `Strict`: the cookie has to come back on the
        // top-level navigation from Steam, which is cross-site.
        let cookie = format!(
            "{}={value}; Path=/; Max-Age={max_age_seconds}; HttpOnly; SameSite=Lax{secure}",
            self.cookie_name()
        );
        HeaderValue::from_str(&cookie).expect("cookie values are base64url")
    }

    /// The secret in the request's sign-in cookie. `None` when there is no
    /// such cookie or more than one: with two, something other than this
    /// server set one of them.
    fn cookie_secret<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        let name = self.cookie_name();
        let mut values = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|line| line.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value);
        let first = values.next()?;
        values.next().is_none().then_some(first)
    }
}

fn cookie_hash(secret: &str) -> String {
    derive(COOKIE_LABEL, &[secret])
}

fn form_token(transaction_id: &str, cookie_secret: &str) -> String {
    derive(FORM_LABEL, &[transaction_id, cookie_secret])
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

fn bad_request(message: &str) -> Response {
    pages::error_page(
        StatusCode::BAD_REQUEST,
        "This sign-in cannot continue",
        message,
    )
}

fn start_again(status: StatusCode, message: &str) -> Response {
    pages::error_page(
        status,
        "This sign-in cannot continue",
        &format!("{message} Go back to the application and start the sign-in again."),
    )
}

fn server_error(what: &str, error: &dyn std::fmt::Display) -> Response {
    tracing::error!(%error, "{what}");
    pages::error_page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong",
        "The server could not process the sign-in. Try again in a moment.",
    )
}

fn too_many_requests(limited: Limited) -> Response {
    let mut response = pages::error_page(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many requests",
        "There have been too many sign-in attempts from this address. Wait a minute and try \
         again.",
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from(limited.retry_after_seconds),
    );
    response
}

/// A redirect that leaves nothing behind: not cached, and the next page
/// does not learn the URL it came from.
fn redirect(status: StatusCode, location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(location) => (
            status,
            [
                (header::LOCATION, location),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("no-referrer"),
                ),
            ],
        )
            .into_response(),
        // URLs are serialized by the `url` crate, which percent-encodes
        // everything a header value cannot carry. Should that ever not
        // hold, the user is told instead of being sent somewhere odd.
        Err(_) => bad_request("The address to return to is not usable."),
    }
}

impl OAuthServer {
    /// The client's redirect URI with an error (RFC 6749, section
    /// 4.1.2.1) and the issuer (RFC 9207).
    fn error_target(
        &self,
        redirect_uri: &RedirectUri,
        state: Option<&str>,
        error: &str,
        description: &str,
    ) -> Url {
        let mut params = vec![("error", error), ("error_description", description)];
        params.extend(state.map(|state| ("state", state)));
        params.push(("iss", self.urls.issuer()));
        redirect_uri.with_params(&params)
    }
}

// ---------------------------------------------------------------------------
// GET /authorize
// ---------------------------------------------------------------------------

pub(crate) async fn authorize(
    State(server): State<Arc<OAuthServer>>,
    request: Request,
) -> Response {
    let caller = ClientIp::of(&request);
    if let Err(limited) = server.authorize_limit.hit(caller) {
        return too_many_requests(limited);
    }
    let params = Params::parse(request.uri().query().unwrap_or_default().as_bytes());

    // Stage one: who asks, and where the answer may go. Nothing is
    // redirected until both are established.
    let client_id = match params.get("client_id") {
        Ok(Some(client_id)) => client_id,
        Ok(None) => return bad_request("The request does not say which application it is from."),
        Err(Repeated) => return bad_request("The request names more than one application."),
    };
    let client = match server.find_client(client_id).await {
        Ok(client) => client,
        Err(ClientError::Unknown) => {
            return bad_request(
                "This application is not registered with this server, or its registration \
                 has expired. Remove the connection in the application and add it again.",
            );
        }
        Err(ClientError::Metadata(reason)) => {
            return bad_request(&format!(
                "The application's metadata document could not be used: {reason}."
            ));
        }
        Err(ClientError::Storage(error)) => {
            return server_error("cannot load an OAuth client", &error);
        }
    };
    let redirect_uri = match params.get("redirect_uri") {
        Ok(Some(raw)) => RedirectUri::parse(raw).ok(),
        Ok(None) | Err(Repeated) => None,
    }
    .filter(|redirect_uri| redirect_uri.is_registered_in(&client.redirect_uris));
    let Some(redirect_uri) = redirect_uri else {
        return bad_request(
            "The address this application asked to return to is not one it registered. \
             Nothing was shared with it.",
        );
    };

    // Stage two: everything else is reported to the client.
    let fail = |state: Option<&str>, error: &str, description: &str| {
        let target = server.error_target(&redirect_uri, state, error, description);
        redirect(StatusCode::FOUND, target.as_str())
    };
    let state = match params.get("state") {
        Ok(state) if state.is_none_or(|state| state.len() <= MAX_STATE_BYTES) => state,
        // Not echoed: it is either ambiguous or too long to carry.
        _ => return fail(None, "invalid_request", "state is repeated or too long."),
    };
    let fail = |error: &str, description: &str| fail(state, error, description);
    let one = |name: &'static str| params.get(name).map_err(|Repeated| name);

    match one("response_type") {
        Ok(Some("code")) => {}
        Ok(Some(_)) => {
            return fail(
                "unsupported_response_type",
                "Only response_type=code is supported.",
            );
        }
        Ok(None) => return fail("invalid_request", "response_type is missing."),
        Err(_) => return fail("invalid_request", "response_type is repeated."),
    }
    // PKCE with S256 is mandatory. A missing method means `plain` (RFC
    // 7636), which is refused like any other method.
    match one("code_challenge_method") {
        Ok(Some("S256")) => {}
        _ => {
            return fail(
                "invalid_request",
                "PKCE is required: send code_challenge with code_challenge_method=S256.",
            );
        }
    }
    let code_challenge = match one("code_challenge") {
        Ok(Some(challenge)) if is_s256_challenge(challenge) => challenge,
        _ => {
            return fail(
                "invalid_request",
                "code_challenge must be the base64url SHA-256 of the code verifier.",
            );
        }
    };
    // RFC 8707: the token will be valid for this server's MCP endpoint and
    // nothing else, and the client has to ask for exactly that.
    match one("resource") {
        Ok(Some(resource)) if server.urls.is_resource(resource) => {}
        Ok(None) => {
            return fail(
                "invalid_target",
                "The resource parameter is required and must be this server's MCP endpoint.",
            );
        }
        _ => {
            return fail(
                "invalid_target",
                "The resource parameter does not name this server's MCP endpoint.",
            );
        }
    }
    let scope = match one("scope") {
        Ok(None) => Some(SCOPE_STEAM.to_owned()),
        Ok(Some(requested)) => normalize_scope(requested),
        Err(_) => None,
    };
    let Some(scope) = scope else {
        return fail("invalid_scope", "Supported scopes: steam, offline_access.");
    };

    let (transaction_id, cookie_secret) = match (random_id(), random_secret("")) {
        (Ok(id), Ok(secret)) => (id, secret),
        (Err(error), _) | (_, Err(error)) => {
            tracing::error!(%error, "cannot start an authorization");
            return fail("server_error", "The server could not start the sign-in.");
        }
    };
    let expires_at = server
        .clock
        .now()
        .saturating_add_unsigned(AUTHORIZATION_TTL_SECONDS);
    if let Err(full) = server.pending.reserve(&transaction_id, caller, expires_at) {
        tracing::warn!(?full, "too many pending authorizations; refusing a new one");
        return fail(
            "temporarily_unavailable",
            "Too many sign-ins are in progress. Finish or wait for the earlier ones.",
        );
    }
    let stored = server
        .store
        .put_transaction(NewPendingAuthorization {
            id: transaction_id.clone(),
            client_id: client.client_id,
            client_name: client.name.unwrap_or_default(),
            redirect_uri: redirect_uri.as_str().to_owned(),
            state: state.map(str::to_owned),
            code_challenge: code_challenge.to_owned(),
            scope,
            resource: Some(server.urls.resource().to_owned()),
            csrf_secret: cookie_hash(&cookie_secret),
            expires_at,
        })
        .await;
    if let Err(error) = stored {
        server.pending.release(&transaction_id);
        tracing::error!(%error, "cannot store a pending authorization");
        return fail("server_error", "The server could not start the sign-in.");
    }

    // On to Steam. The transaction id travels in `return_to`; it finds the
    // transaction again but proves nothing without the cookie.
    let steam = openid::authorization_url(
        &server.urls.realm(),
        &server.urls.steam_callback(&transaction_id),
    );
    let mut target = server.steam_login_endpoint.clone();
    target.set_query(steam.query());
    let mut response = redirect(StatusCode::FOUND, target.as_str());
    response.headers_mut().insert(
        header::SET_COOKIE,
        server.cookie(&cookie_secret, AUTHORIZATION_TTL_SECONDS),
    );
    response
}

// ---------------------------------------------------------------------------
// Finding a transaction again
// ---------------------------------------------------------------------------

impl OAuthServer {
    /// Loads the pending authorization `transaction_id` for the browser
    /// that sent `headers`, or says why not. Returns the transaction and
    /// the cookie secret that proved the browser.
    async fn pending_for_browser(
        &self,
        transaction_id: Option<&str>,
        headers: &HeaderMap,
    ) -> Result<(PendingAuthorization, String), Response> {
        let expired = || {
            start_again(
                StatusCode::BAD_REQUEST,
                "This sign-in has expired or was already completed.",
            )
        };
        let id = transaction_id
            .filter(|id| is_random_id(id))
            .ok_or_else(expired)?;
        let transaction = self
            .store
            .get_transaction(id)
            .await
            .map_err(|error| server_error("cannot load a pending authorization", &error))?
            .ok_or_else(expired)?;
        let secret = self
            .cookie_secret(headers)
            .filter(|secret| constant_time_eq(&cookie_hash(secret), &transaction.csrf_secret));
        match secret {
            Some(secret) => Ok((transaction, secret.to_owned())),
            None => {
                tracing::warn!(
                    "a sign-in step arrived without the cookie of the browser that started it"
                );
                Err(start_again(
                    StatusCode::FORBIDDEN,
                    "This sign-in was started in a different browser, or its cookie is missing. \
                     If you followed a link somebody sent you, do not continue.",
                ))
            }
        }
    }

    /// Removes a transaction that ended without a decision.
    async fn discard(&self, transaction_id: &str) {
        self.pending.release(transaction_id);
        if let Err(error) = self.store.take_transaction(transaction_id).await {
            tracing::warn!(%error, "cannot remove a pending authorization");
        }
    }
}

// ---------------------------------------------------------------------------
// GET /auth/steam/callback
// ---------------------------------------------------------------------------

pub(crate) async fn callback(State(server): State<Arc<OAuthServer>>, request: Request) -> Response {
    if let Err(limited) = server.login_limit.hit(ClientIp::of(&request)) {
        return too_many_requests(limited);
    }
    let params = Params::parse(request.uri().query().unwrap_or_default().as_bytes());
    let transaction_id = params.get("tx").ok().flatten();
    let (transaction, _) = match server
        .pending_for_browser(transaction_id, request.headers())
        .await
    {
        Ok(found) => found,
        Err(response) => return response,
    };
    // One sign-in per transaction: who signed in is not replaced.
    if transaction.steam_id.is_some() {
        return start_again(
            StatusCode::BAD_REQUEST,
            "This sign-in has expired or was already completed.",
        );
    }
    let Ok(redirect_uri) = RedirectUri::parse(&transaction.redirect_uri) else {
        server.discard(&transaction.id).await;
        return bad_request("The address to return to is not usable.");
    };

    // The user pressed "cancel" at Steam.
    if params.get("openid.mode") == Ok(Some("cancel")) {
        server.discard(&transaction.id).await;
        let target = server.error_target(
            &redirect_uri,
            transaction.state.as_deref(),
            "access_denied",
            "The sign-in through Steam was cancelled.",
        );
        return redirect(StatusCode::FOUND, target.as_str());
    }

    // Confirming an assertion costs a call to Steam out of a budget that
    // all users share. Each pending authorization gets exactly one, and a
    // pending authorization takes a request to `/authorize` (which is
    // limited per caller) and the cookie it set, so forged callbacks
    // cannot use up the budget faster than that.
    if !server.pending.start_verification(&transaction.id) {
        server.discard(&transaction.id).await;
        return start_again(
            StatusCode::BAD_REQUEST,
            "This sign-in has expired or was already completed.",
        );
    }
    // The assertion must have been issued for exactly this transaction's
    // callback URL, which is rebuilt from configuration and the stored
    // transaction, never taken from the request.
    let return_to = server.urls.steam_callback(&transaction.id);
    let login = match server.verifier.verify(params.pairs(), &return_to).await {
        Ok(login) => login,
        Err(OpenIdError::Rejected(reason)) => {
            // Never the parameters: they would be a usable assertion if
            // the rejection were a bug.
            tracing::warn!(%reason, "rejected a Steam sign-in assertion");
            server.discard(&transaction.id).await;
            return start_again(
                StatusCode::BAD_REQUEST,
                "Steam did not confirm this sign-in.",
            );
        }
        Err(OpenIdError::Unavailable(error)) => {
            tracing::warn!(%error, "could not verify a Steam sign-in");
            server.discard(&transaction.id).await;
            return start_again(
                StatusCode::BAD_GATEWAY,
                "The sign-in could not be confirmed with Steam right now.",
            );
        }
    };
    // An assertion is good for one sign-in. Its nonce is remembered for
    // as long as the verifier could accept it again, and then as long
    // once more: an accepted nonce was issued at most one maximum age
    // from now in either direction, so it stops being acceptable at most
    // two maximum ages from now. Three is at least "issued at" plus two.
    let nonce_expires = server
        .clock
        .now()
        .saturating_add_unsigned(3 * NONCE_MAX_AGE.as_secs());
    match server
        .store
        .remember_nonce(&login.nonce, nonce_expires)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(steam_id = %login.steam_id, "a Steam sign-in assertion was replayed");
            server.discard(&transaction.id).await;
            return start_again(
                StatusCode::BAD_REQUEST,
                "This sign-in through Steam was already used.",
            );
        }
        Err(error) => return server_error("cannot record a sign-in nonce", &error),
    }

    if !server.policy.allows(login.steam_id) {
        tracing::info!(
            steam_id = %login.steam_id,
            "sign-in refused: the account is not on the allow-list"
        );
        server.discard(&transaction.id).await;
        let back = server.error_target(
            &redirect_uri,
            transaction.state.as_deref(),
            "access_denied",
            "This server is private and this Steam account is not on its allow-list.",
        );
        return pages::private_page(login.steam_id, &back, &redirect_uri);
    }

    match server
        .store
        .set_transaction_user(&transaction.id, login.steam_id)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return start_again(
                StatusCode::BAD_REQUEST,
                "This sign-in has expired or was already completed.",
            );
        }
        Err(error) => return server_error("cannot record who signed in", &error),
    }
    tracing::info!(steam_id = %login.steam_id, "signed in through Steam; asking for consent");
    // Away from the callback URL, so that the assertion does not stay in
    // the address bar and a reload does not replay it.
    redirect(
        StatusCode::SEE_OTHER,
        &ServerUrls::consent_location(&transaction.id),
    )
}

// ---------------------------------------------------------------------------
// GET /authorize/consent
// ---------------------------------------------------------------------------

pub(crate) async fn consent(State(server): State<Arc<OAuthServer>>, request: Request) -> Response {
    if let Err(limited) = server.login_limit.hit(ClientIp::of(&request)) {
        return too_many_requests(limited);
    }
    let params = Params::parse(request.uri().query().unwrap_or_default().as_bytes());
    let transaction_id = params.get("tx").ok().flatten();
    let (transaction, cookie_secret) = match server
        .pending_for_browser(transaction_id, request.headers())
        .await
    {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some(steam_id) = transaction.steam_id.filter(|id| server.policy.allows(*id)) else {
        return start_again(
            StatusCode::BAD_REQUEST,
            "Nobody has signed in through Steam for this request yet.",
        );
    };
    let Ok(redirect_uri) = RedirectUri::parse(&transaction.redirect_uri) else {
        return bad_request("The address to return to is not usable.");
    };
    let persona = server.persona(steam_id).await;
    let host = verified_host(&transaction.client_id);
    pages::consent_page(&Consent {
        transaction_id: &transaction.id,
        csrf_token: &form_token(&transaction.id, &cookie_secret),
        steam_id,
        persona: persona.as_deref(),
        client: ClientLabel {
            name: &transaction.client_name,
            verified_host: host.as_deref(),
        },
        redirect: &redirect_uri,
    })
}

impl OAuthServer {
    /// The account's display name, if Steam answers in time. The page
    /// works without it.
    async fn persona(&self, steam_id: SteamId) -> Option<String> {
        match tokio::time::timeout(PERSONA_TIMEOUT, self.players.player_summary(steam_id)).await {
            Ok(Ok(summary)) => Some(summary.persona_name),
            Ok(Err(error)) => {
                tracing::debug!(%error, "no persona name for the consent page");
                None
            }
            Err(_) => None,
        }
    }
}

// ---------------------------------------------------------------------------
// POST /authorize/decision
// ---------------------------------------------------------------------------

/// Whether a form post can have come from the consent page.
///
/// The form token is the actual protection. This refuses early what a
/// browser itself labels as coming from elsewhere. `Origin: null` is what
/// browsers send here: the consent page asks for `no-referrer`, and that
/// policy blanks the origin of a form post.
fn posted_from_own_page(headers: &HeaderMap, own: &Origin) -> bool {
    let text = |name| {
        headers
            .get(name)
            .map(|value: &HeaderValue| value.to_str().ok())
    };
    let origin_ok = match text(header::ORIGIN) {
        None => true,
        Some(Some("null")) => true,
        Some(Some(origin)) => origin.parse::<Origin>().is_ok_and(|origin| origin == *own),
        Some(None) => false,
    };
    let fetch_site_ok = match text(header::HeaderName::from_static("sec-fetch-site")) {
        None => true,
        Some(site) => site == Some("same-origin"),
    };
    origin_ok && fetch_site_ok
}

pub(crate) async fn decision(State(server): State<Arc<OAuthServer>>, request: Request) -> Response {
    if let Err(limited) = server.login_limit.hit(ClientIp::of(&request)) {
        return too_many_requests(limited);
    }
    if !posted_from_own_page(request.headers(), &server.origin) {
        return start_again(
            StatusCode::FORBIDDEN,
            "This request did not come from this server's consent page.",
        );
    }
    let headers = request.headers().clone();
    let body = match read_body(request, "application/x-www-form-urlencoded").await {
        Ok(body) => body,
        Err(BodyError::ContentType) => return bad_request("The form was not submitted as a form."),
        Err(BodyError::TooLarge) => {
            return pages::error_page(
                StatusCode::PAYLOAD_TOO_LARGE,
                "This sign-in cannot continue",
                "The submitted form is too large.",
            );
        }
    };
    let form = Params::parse(&body);
    let (transaction, cookie_secret) = match server
        .pending_for_browser(form.get("tx").ok().flatten(), &headers)
        .await
    {
        Ok(found) => found,
        Err(response) => return response,
    };
    let token_ok =
        form.get("csrf").ok().flatten().is_some_and(|token| {
            constant_time_eq(token, &form_token(&transaction.id, &cookie_secret))
        });
    if !token_ok {
        tracing::warn!("a consent decision arrived without a valid form token");
        return start_again(
            StatusCode::FORBIDDEN,
            "This request did not come from this server's consent page.",
        );
    }
    let allow = match form.get("decision") {
        Ok(Some("allow")) => true,
        Ok(Some("deny")) => false,
        _ => return bad_request("Choose Allow or Deny on the consent page."),
    };

    // From here on the transaction is spent, whatever happens: of any
    // number of submissions exactly one gets it.
    let taken = match server.store.take_transaction(&transaction.id).await {
        Ok(Some(taken)) => taken,
        Ok(None) => {
            return start_again(
                StatusCode::BAD_REQUEST,
                "This sign-in has expired or was already completed.",
            );
        }
        Err(error) => return server_error("cannot complete a pending authorization", &error),
    };
    server.pending.release(&taken.id);
    // Decide on the record that was taken, not on the earlier read.
    if !constant_time_eq(&cookie_hash(&cookie_secret), &taken.csrf_secret) {
        return start_again(
            StatusCode::FORBIDDEN,
            "This sign-in was started in a different browser.",
        );
    }
    let Some(steam_id) = taken.steam_id.filter(|id| server.policy.allows(*id)) else {
        return start_again(
            StatusCode::BAD_REQUEST,
            "Nobody has signed in through Steam for this request yet.",
        );
    };
    let Ok(redirect_uri) = RedirectUri::parse(&taken.redirect_uri) else {
        return bad_request("The address to return to is not usable.");
    };
    let Some(resource) = taken
        .resource
        .filter(|resource| server.urls.is_resource(resource))
    else {
        return bad_request("This sign-in was not started for this server.");
    };

    let target = if allow {
        let (code, family_id) = match (random_secret("smcp_ac_"), random_id()) {
            (Ok(code), Ok(family_id)) => (code, family_id),
            (Err(error), _) | (_, Err(error)) => {
                return server_error("cannot generate an authorization code", &error);
            }
        };
        let stored = server
            .store
            .put_code(NewAuthorizationCode {
                hash: SecretHash::of(&code),
                family_id,
                client_id: taken.client_id.clone(),
                steam_id,
                redirect_uri: taken.redirect_uri.clone(),
                code_challenge: taken.code_challenge,
                scope: taken.scope,
                resource: Some(resource),
                expires_at: server.clock.now().saturating_add_unsigned(CODE_TTL_SECONDS),
            })
            .await;
        if let Err(error) = stored {
            return server_error("cannot store an authorization code", &error);
        }
        tracing::info!(%steam_id, client_id = %taken.client_id, "access granted to a client");
        let mut params = vec![("code", code.as_str())];
        params.extend(taken.state.as_deref().map(|state| ("state", state)));
        params.push(("iss", server.urls.issuer()));
        redirect_uri.with_params(&params)
    } else {
        tracing::info!(%steam_id, client_id = %taken.client_id, "access denied by the user");
        server.error_target(
            &redirect_uri,
            taken.state.as_deref(),
            "access_denied",
            "The user denied the request.",
        )
    };
    let mut response = pages::redirect_page(&target, &redirect_uri);
    // The cookie has done its job.
    response
        .headers_mut()
        .insert(header::SET_COOKIE, server.cookie("", 0));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_str(value).expect("header"));
        }
        headers
    }

    #[test]
    fn only_posts_from_the_own_page_pass_the_early_check() {
        let own: Origin = "https://steam.example.com".parse().expect("origin");
        let passes = |pairs: &[(&'static str, &str)]| posted_from_own_page(&headers(pairs), &own);
        assert!(passes(&[]), "non-browser clients send neither header");
        assert!(passes(&[("origin", "https://steam.example.com")]));
        assert!(passes(&[("origin", "https://steam.example.com:443")]));
        assert!(
            passes(&[("origin", "null")]),
            "what no-referrer makes of a form post"
        );
        assert!(passes(&[
            ("origin", "null"),
            ("sec-fetch-site", "same-origin")
        ]));
        for foreign in [
            "https://evil.example",
            "http://steam.example.com",
            "https://steam.example.com.evil.example",
            "https://steam.example.com:8443",
            "",
            "garbage",
        ] {
            assert!(!passes(&[("origin", foreign)]), "{foreign:?}");
        }
        for site in ["cross-site", "same-site", "none", ""] {
            assert!(
                !passes(&[("origin", "null"), ("sec-fetch-site", site)]),
                "{site:?}"
            );
        }
    }

    #[test]
    fn the_form_token_is_bound_to_transaction_and_cookie() {
        let token = form_token("tx-1", "secret-1");
        assert_eq!(token, form_token("tx-1", "secret-1"));
        assert_ne!(token, form_token("tx-2", "secret-1"));
        assert_ne!(token, form_token("tx-1", "secret-2"));
        // Neither is the other, so a leaked hash is not a form token.
        assert_ne!(token, cookie_hash("secret-1"));
        assert_ne!(cookie_hash("secret-1"), "secret-1");
    }
}
