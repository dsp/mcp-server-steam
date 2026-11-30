//! The `oauth` authentication mode: an OAuth 2.1 authorization server that
//! signs users in through Steam, and the resource-server check for `/mcp`.
//!
//! ```text
//! client ── POST /mcp ───────────────────────► 401, WWW-Authenticate: Bearer resource_metadata=…
//! client ── GET /.well-known/oauth-protected-resource/mcp ─► resource, authorization server
//! client ── GET /.well-known/oauth-authorization-server ──► endpoints, S256, CIMD and DCR
//! browser ─ GET /authorize ──────────────────► 302 to Steam, sets the sign-in cookie
//! browser ─ GET /auth/steam/callback ────────► assertion verified with Steam, allow-list applied
//! browser ─ GET /authorize/consent ──────────► who, for which client, sent where
//! browser ─ POST /authorize/decision ────────► back to the client with a code
//! client ── POST /token ─────────────────────► access token (1 h) and refresh token (30 d)
//! ```
//!
//! Where each rule lives:
//!
//! | Concern | Module |
//! |---|---|
//! | URLs the server names itself by | [`urls`] |
//! | Who may sign in | [`policy`] |
//! | Which redirect URIs are acceptable and when they match | `redirect` |
//! | Client ID Metadata Documents and their SSRF guard | [`cimd`] |
//! | Discovery documents | `metadata` |
//! | Dynamic client registration | `register` |
//! | `/authorize`, the Steam callback, consent | `authorize` |
//! | `/token` and `/revoke` | `token` |
//! | Bearer tokens on `/mcp` | `bearer` |
//! | HTML and its escaping | `pages` |
//! | Rate limits | [`ratelimit`] |
//!
//! State lives in the [`AuthStore`], which provides the atomic guarantees
//! (single-use codes, refresh rotation with reuse detection, single-use
//! OpenID nonces). This module validates requests, generates secrets and
//! decides lifetimes. Secrets reach the store only as hashes.
//!
//! Nothing here logs a token, a code, a cookie, a verifier or a query
//! string. SteamIDs are logged at `info` when a sign-in is allowed or
//! refused, and at `debug` otherwise.

mod authorize;
mod bearer;
pub mod cimd;
mod clients;
mod metadata;
mod pages;
pub mod policy;
pub mod ratelimit;
mod redirect;
mod register;
mod secrets;
mod token;
pub mod urls;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http::{HeaderValue, Method, StatusCode, header};
use steam_mcp_client::openid::{OpenIdVerifier, STEAM_OPENID_ENDPOINT};
use steam_mcp_core::ports::{Clock, PlayerData};
use steam_mcp_storage::AuthStore;
use url::Url;

use self::cimd::{GuardedFetcher, MetadataDocuments, MetadataFetcher};
pub use self::policy::LoginPolicy;
use self::ratelimit::{Limited, Limits, PendingGauge, RateLimiter};
use self::urls::{InsecurePublicUrl, ServerUrls};
use crate::http::origin::{Origin, PublicUrl};

/// How long a user has to sign in at Steam and decide.
pub const AUTHORIZATION_TTL_SECONDS: u64 = 10 * 60;
/// How long an authorization code is redeemable.
pub const CODE_TTL_SECONDS: u64 = 60;
/// Lifetime of an access token.
pub const ACCESS_TOKEN_TTL_SECONDS: u64 = 60 * 60;
/// Lifetime of a refresh token. Each use replaces it with a fresh one.
pub const REFRESH_TOKEN_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;

/// The scope that grants access to the MCP endpoint.
pub const SCOPE_STEAM: &str = "steam";
/// Accepted so that clients which ask for a refresh token this way are
/// not refused. Refresh tokens are issued with or without it.
pub const SCOPE_OFFLINE_ACCESS: &str = "offline_access";
/// Every scope a client may request, in the order they are stored.
const SUPPORTED_SCOPES: [&str; 2] = [SCOPE_STEAM, SCOPE_OFFLINE_ACCESS];

/// Largest accepted body on `/token`, `/revoke`, `/register` and the
/// consent form. Honest requests are a few hundred bytes.
const MAX_FORM_BYTES: usize = 16 * 1024;

/// How long such a body may take to arrive. These endpoints answer
/// anybody, so a peer must not be able to keep a request open by sending
/// its body a byte at a time.
pub(crate) use crate::http::admission::BODY_READ_TIMEOUT;

/// What the composition root hands to the authorization server.
pub struct OAuthParts {
    /// The URL clients and browsers reach this server by.
    pub public_url: PublicUrl,
    pub policy: LoginPolicy,
    pub store: Arc<dyn AuthStore>,
    /// For the persona name on the consent page.
    pub players: Arc<dyn PlayerData>,
    pub clock: Arc<dyn Clock>,
    /// Confirms sign-ins with Steam.
    pub verifier: OpenIdVerifier,
    /// Where browsers are sent to sign in: Steam, except in tests.
    pub steam_login_endpoint: Url,
    /// Fetches Client ID Metadata Documents.
    pub metadata_fetcher: Arc<dyn MetadataFetcher>,
    pub limits: Limits,
    /// Whether the address a request is attributed to identifies its
    /// caller: true when a proxy reports callers (`--client-ip-header`).
    /// When false, every request may come from the same address, and the
    /// caps that are meant per caller are not applied: they would be
    /// small caps for everybody, which anybody could fill.
    pub callers_are_told_apart: bool,
}

impl OAuthParts {
    /// The real thing: Steam's OpenID endpoint, the system resolver, a
    /// direct HTTPS connection for client metadata, default limits.
    pub fn production(
        public_url: PublicUrl,
        policy: LoginPolicy,
        store: Arc<dyn AuthStore>,
        players: Arc<dyn PlayerData>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, steam_mcp_core::Error> {
        Ok(OAuthParts {
            public_url,
            policy,
            store,
            players,
            verifier: OpenIdVerifier::new(clock.clone())?,
            clock,
            steam_login_endpoint: Url::parse(STEAM_OPENID_ENDPOINT)
                .expect("the endpoint constant is a valid URL"),
            metadata_fetcher: Arc::new(GuardedFetcher::system()),
            limits: Limits::default(),
            callers_are_told_apart: false,
        })
    }
}

/// The authorization server and resource-server check of one deployment.
pub struct OAuthServer {
    urls: ServerUrls,
    origin: Origin,
    policy: LoginPolicy,
    store: Arc<dyn AuthStore>,
    players: Arc<dyn PlayerData>,
    clock: Arc<dyn Clock>,
    verifier: OpenIdVerifier,
    steam_login_endpoint: Url,
    documents: MetadataDocuments,
    pending: PendingGauge,
    authorize_limit: RateLimiter,
    login_limit: RateLimiter,
    register_limit: RateLimiter,
    token_limit: RateLimiter,
    failed_bearer_limit: RateLimiter,
    challenges: bearer::Challenges,
}

impl fmt::Debug for OAuthServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthServer")
            .field("issuer", &self.urls.issuer())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl OAuthServer {
    /// Fails when the public URL cannot carry OAuth (plain http on a host
    /// other than this machine).
    pub fn new(parts: OAuthParts) -> Result<Arc<Self>, InsecurePublicUrl> {
        let urls = ServerUrls::new(&parts.public_url)?;
        let limits = parts.limits;
        let limiter =
            |rule| RateLimiter::new(rule, limits.max_tracked_callers, parts.clock.clone());
        Ok(Arc::new(OAuthServer {
            challenges: bearer::Challenges::new(&urls),
            origin: parts.public_url.origin().clone(),
            documents: MetadataDocuments::new(
                parts.metadata_fetcher,
                cimd::FetchBudget {
                    per_caller: parts
                        .callers_are_told_apart
                        .then_some(limits.metadata_fetches_per_caller),
                    total: limits.metadata_fetches,
                    max_tracked_callers: limits.max_tracked_callers,
                },
                parts.clock.clone(),
            ),
            pending: PendingGauge::new(
                limits.max_pending_authorizations,
                parts
                    .callers_are_told_apart
                    .then_some(limits.max_pending_per_caller),
                parts.clock.clone(),
            ),
            authorize_limit: limiter(limits.authorize),
            login_limit: limiter(limits.login),
            register_limit: limiter(limits.register),
            token_limit: limiter(limits.token),
            failed_bearer_limit: limiter(limits.failed_bearer),
            urls,
            policy: parts.policy,
            store: parts.store,
            players: parts.players,
            clock: parts.clock,
            verifier: parts.verifier,
            steam_login_endpoint: parts.steam_login_endpoint,
        }))
    }

    /// The issuer, the canonical resource and the endpoints.
    pub fn urls(&self) -> &ServerUrls {
        &self.urls
    }

    pub fn policy(&self) -> &LoginPolicy {
        &self.policy
    }

    /// The routes of the authorization server. They sit outside the bearer
    /// check and outside the `Origin` check of `/mcp`.
    pub(crate) fn routes(self: &Arc<Self>) -> Router {
        // Read by scripts on other origins (browser-based MCP clients), so
        // these answer CORS preflights and allow any origin. None of them
        // uses cookies, and what they return is either public or bound to
        // a secret the caller already holds.
        let open = Router::new()
            .route(
                urls::PROTECTED_RESOURCE_PATH,
                get(metadata::protected_resource),
            )
            .route(
                &format!("{}{}", urls::PROTECTED_RESOURCE_PATH, crate::http::MCP_PATH),
                get(metadata::protected_resource),
            )
            .route(
                urls::AUTHORIZATION_SERVER_PATH,
                get(metadata::authorization_server),
            )
            .route(
                urls::OPENID_CONFIGURATION_PATH,
                get(metadata::authorization_server),
            )
            .route(urls::TOKEN_PATH, post(token::token))
            .route(urls::REVOKE_PATH, post(token::revoke))
            .route(urls::REGISTER_PATH, post(register::register))
            .layer(middleware::from_fn(cors));
        // Visited by the user's browser, with the sign-in cookie. No CORS
        // headers: no other origin has any business reading these.
        let browser = Router::new()
            .route(urls::AUTHORIZE_PATH, get(authorize::authorize))
            .route(urls::CALLBACK_PATH, get(authorize::callback))
            .route(urls::CONSENT_PATH, get(authorize::consent))
            .route(urls::DECISION_PATH, post(authorize::decision));
        open.merge(browser).with_state(self.clone())
    }
}

/// Middleware: lets scripts on any origin call the wrapped routes.
async fn cors(request: Request, next: Next) -> Response {
    const ANY: HeaderValue = HeaderValue::from_static("*");
    if request.method() == Method::OPTIONS {
        return (
            StatusCode::NO_CONTENT,
            [
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, ANY),
                (
                    header::ACCESS_CONTROL_ALLOW_METHODS,
                    HeaderValue::from_static("GET, POST, OPTIONS"),
                ),
                (
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    HeaderValue::from_static("Authorization, Content-Type, MCP-Protocol-Version"),
                ),
                (
                    header::ACCESS_CONTROL_MAX_AGE,
                    HeaderValue::from_static("600"),
                ),
            ],
        )
            .into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, ANY);
    response
}

/// The decoded parameters of a query string or a form body.
pub(crate) struct Params(Vec<(String, String)>);

/// A parameter was sent more than once. OAuth forbids it (RFC 6749,
/// section 3.1), because two parties could each act on a different copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Repeated;

impl Params {
    pub(crate) fn parse(encoded: &[u8]) -> Self {
        Params(url::form_urlencoded::parse(encoded).into_owned().collect())
    }

    /// The value of `name`. A parameter without a value counts as absent
    /// (RFC 6749, section 3.1).
    pub(crate) fn get(&self, name: &str) -> Result<Option<&str>, Repeated> {
        let mut values = self
            .0
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str());
        let first = values.next();
        if values.next().is_some() {
            return Err(Repeated);
        }
        Ok(first.filter(|value| !value.is_empty()))
    }

    pub(crate) fn pairs(&self) -> &[(String, String)] {
        &self.0
    }
}

/// Parses a `scope` parameter into the canonical stored form: supported
/// scopes only, each once, in a fixed order. `None` when it names a scope
/// this server does not have.
pub(crate) fn normalize_scope(requested: &str) -> Option<String> {
    let mut granted = [false; SUPPORTED_SCOPES.len()];
    for scope in requested.split(' ').filter(|scope| !scope.is_empty()) {
        let index = SUPPORTED_SCOPES.iter().position(|known| *known == scope)?;
        granted[index] = true;
    }
    let scopes: Vec<&str> = SUPPORTED_SCOPES
        .iter()
        .zip(granted)
        .filter_map(|(scope, granted)| granted.then_some(*scope))
        .collect();
    (!scopes.is_empty()).then(|| scopes.join(" "))
}

/// Whether a stored scope string contains `scope`.
pub(crate) fn has_scope(granted: &str, scope: &str) -> bool {
    granted.split(' ').any(|candidate| candidate == scope)
}

/// A JSON response that must not be stored by anything on the way.
pub(crate) fn json(status: StatusCode, body: &serde_json::Value) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        body.to_string(),
    )
        .into_response()
}

/// An OAuth error response (RFC 6749, section 5.2).
pub(crate) fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    json(
        status,
        &serde_json::json!({ "error": error, "error_description": description }),
    )
}

/// `429` for an endpoint that answers in JSON.
pub(crate) fn too_many_requests(limited: Limited) -> Response {
    let mut response = oauth_error(
        StatusCode::TOO_MANY_REQUESTS,
        "temporarily_unavailable",
        "Too many requests from this address. Try again later.",
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from(limited.retry_after_seconds),
    );
    response
}

/// `500` after a storage or randomness failure, without details: the
/// cause is in the log.
pub(crate) fn internal_error(what: &str, error: &dyn fmt::Display) -> Response {
    tracing::error!(%error, "{what}");
    oauth_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "The server could not process the request. Try again later.",
    )
}

/// Reads a request body of at most [`MAX_FORM_BYTES`] whose content type
/// is `expected` (parameters such as `charset` are allowed), within
/// [`BODY_READ_TIMEOUT`].
pub(crate) async fn read_body(request: Request, expected: &str) -> Result<Vec<u8>, BodyError> {
    read_body_within(request, expected, BODY_READ_TIMEOUT).await
}

async fn read_body_within(
    request: Request,
    expected: &str,
    time_limit: Duration,
) -> Result<Vec<u8>, BodyError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|essence| essence.trim().to_ascii_lowercase());
    if content_type.as_deref() != Some(expected) {
        return Err(BodyError::ContentType);
    }
    let reading = axum::body::to_bytes(request.into_body(), MAX_FORM_BYTES);
    match tokio::time::timeout(time_limit, reading).await {
        Ok(Ok(bytes)) => Ok(bytes.to_vec()),
        Ok(Err(_)) => Err(BodyError::TooLarge),
        Err(_) => Err(BodyError::TooSlow),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyError {
    ContentType,
    /// Larger than the limit, or the connection broke while reading.
    TooLarge,
    /// The body did not arrive in time.
    TooSlow,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_are_decoded_and_must_not_repeat() {
        let params = Params::parse(b"a=1&b=x+y%26z&empty=&a2=&c=%F0%9F%8E%AE&d=1&d=2&e=&e=");
        assert_eq!(params.get("a"), Ok(Some("1")));
        assert_eq!(params.get("b"), Ok(Some("x y&z")));
        assert_eq!(params.get("c"), Ok(Some("\u{1F3AE}")));
        assert_eq!(params.get("empty"), Ok(None), "no value means absent");
        assert_eq!(params.get("missing"), Ok(None));
        assert_eq!(params.get("d"), Err(Repeated));
        assert_eq!(params.get("e"), Err(Repeated), "even when empty");
        assert_eq!(params.pairs().len(), 9);
    }

    #[test]
    fn scopes_are_normalised_to_the_supported_set() {
        assert_eq!(normalize_scope("steam").as_deref(), Some("steam"));
        assert_eq!(
            normalize_scope("offline_access steam").as_deref(),
            Some("steam offline_access")
        );
        assert_eq!(
            normalize_scope("steam  steam offline_access").as_deref(),
            Some("steam offline_access")
        );
        assert_eq!(
            normalize_scope("offline_access").as_deref(),
            Some("offline_access")
        );
        for refused in [
            "",
            " ",
            "admin",
            "steam admin",
            "Steam",
            "steam,offline_access",
            "steam\toffline_access",
        ] {
            assert_eq!(normalize_scope(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn scope_membership_is_by_whole_word() {
        assert!(has_scope("steam offline_access", "steam"));
        assert!(has_scope("steam", "steam"));
        assert!(!has_scope("offline_access", "steam"));
        assert!(!has_scope("steamy", "steam"));
        assert!(!has_scope("", "steam"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_has_to_arrive_in_time_and_within_the_size_limit() {
        use axum::body::Body;
        use futures_util::StreamExt;

        let request = |body: Body| {
            http::Request::builder()
                .method(Method::POST)
                .header(
                    header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded; charset=utf-8",
                )
                .body(body)
                .expect("request")
        };
        let form = "application/x-www-form-urlencoded";
        assert_eq!(
            read_body(request(Body::from("a=1")), form).await,
            Ok(b"a=1".to_vec())
        );
        assert_eq!(
            read_body(request(Body::from("a=1")), "application/json").await,
            Err(BodyError::ContentType)
        );
        assert_eq!(
            read_body(request(Body::from(vec![b'x'; MAX_FORM_BYTES + 1])), form).await,
            Err(BodyError::TooLarge)
        );
        // A body that dribbles in: one byte every nine seconds never trips
        // an idle timeout, but the whole body has ten seconds.
        let slow = futures_util::stream::iter(0..100).then(|_| async {
            tokio::time::sleep(Duration::from_secs(9)).await;
            Ok::<_, std::io::Error>(vec![b'x'])
        });
        let started = tokio::time::Instant::now();
        assert_eq!(
            read_body(request(Body::from_stream(slow)), form).await,
            Err(BodyError::TooSlow)
        );
        assert_eq!(started.elapsed(), BODY_READ_TIMEOUT);
    }

    #[test]
    fn json_errors_are_never_cacheable() {
        let response = oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "No.");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::PRAGMA], "no-cache");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let limited = too_many_requests(Limited {
            retry_after_seconds: 42,
        });
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.headers()[header::RETRY_AFTER], "42");
    }
}
