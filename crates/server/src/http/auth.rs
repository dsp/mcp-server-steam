//! Authentication for the HTTP transport.
//!
//! One middleware, `authenticate`, guards `/mcp`. What it checks is
//! decided by the [`AuthMode`]; what it produces is always the same: an
//! [`AuthedUser`] in the request extensions (or a `401` with a
//! `WWW-Authenticate` challenge). Tools never see credentials, only the
//! user, so a new mode is a new [`AuthMode`] variant, one arm in
//! `AuthMode::authenticate` and one in [`AuthMode::identity`]; nothing
//! downstream changes.
//!
//! Credentials are handled carefully:
//! - tokens are stored as SHA-256 digests, never in the clear;
//! - comparison is constant time and does not stop at the first match;
//! - the `Authorization` header is removed before the request goes on, so
//!   no handler or log line downstream can print it.

use std::fmt;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use sha2::{Digest, Sha256};
use steam_mcp_core::SteamId;
use subtle::{Choice, ConstantTimeEq};

use crate::identity::{AuthedUser, Identity};
use crate::secret::Secret;

/// Shortest accepted bearer token. A static token is the only thing
/// between the internet and the user's data, so guessable ones are refused.
pub const MIN_TOKEN_CHARS: usize = 32;

/// How HTTP requests are authenticated.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AuthMode {
    /// No authentication: every request acts as the one configured user.
    /// Only safe on loopback or behind something else that authenticates.
    None,
    /// Static bearer tokens. Every token acts as `user`; several tokens
    /// exist so each client can have its own and be revoked separately.
    Token { tokens: TokenSet, user: SteamId },
}

impl AuthMode {
    /// The mode's name as written on the command line, for logs.
    pub fn name(&self) -> &'static str {
        match self {
            AuthMode::None => "none",
            AuthMode::Token { .. } => "token",
        }
    }

    /// Whether this mode checks who is calling.
    pub fn authenticates(&self) -> bool {
        !matches!(self, AuthMode::None)
    }

    /// The [`Identity`] policy that goes with this mode: only without
    /// authentication may a request fall back to the configured user.
    pub fn identity(&self, configured_user: SteamId) -> Identity {
        match self {
            AuthMode::None => Identity::single_user(configured_user),
            AuthMode::Token { .. } => Identity::authenticated_only(),
        }
    }

    /// Checks the credentials of one request.
    ///
    /// `Ok(None)` means the mode does not authenticate and the request
    /// proceeds without an [`AuthedUser`]. Async because modes that verify
    /// tokens against an authorization server need to wait for it.
    async fn authenticate(&self, headers: &HeaderMap) -> Result<Option<AuthedUser>, Challenge> {
        match self {
            AuthMode::None => Ok(None),
            AuthMode::Token { tokens, user } => {
                let token = bearer_token(headers)?;
                if tokens.contains(token) {
                    Ok(Some(AuthedUser { steam_id: *user }))
                } else {
                    Err(Challenge::InvalidToken)
                }
            }
        }
    }
}

/// Why a request was not authenticated; becomes the `401` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Challenge {
    /// No usable `Authorization: Bearer` header. Per RFC 6750 the challenge
    /// then carries no error code.
    MissingCredentials,
    /// A bearer token was sent but is not valid.
    InvalidToken,
}

impl Challenge {
    fn header(self) -> HeaderValue {
        HeaderValue::from_static(match self {
            Challenge::MissingCredentials => "Bearer realm=\"mcp-server-steam\"",
            Challenge::InvalidToken => "Bearer realm=\"mcp-server-steam\", error=\"invalid_token\"",
        })
    }
}

impl IntoResponse for Challenge {
    fn into_response(self) -> Response {
        let body = match self {
            Challenge::MissingCredentials => "Unauthorized: send `Authorization: Bearer <token>`.",
            Challenge::InvalidToken => "Unauthorized: the bearer token is not valid.",
        };
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, self.header())],
            body,
        )
            .into_response()
    }
}

/// The token of an `Authorization: Bearer <token>` header.
fn bearer_token(headers: &HeaderMap) -> Result<&str, Challenge> {
    let value = headers
        .get(header::AUTHORIZATION)
        .ok_or(Challenge::MissingCredentials)?
        .to_str()
        .map_err(|_| Challenge::MissingCredentials)?;
    let (scheme, token) = value.split_once(' ').ok_or(Challenge::MissingCredentials)?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(Challenge::MissingCredentials);
    }
    Ok(token)
}

/// Why a configured token was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("no tokens given")]
    Empty,
    #[error(
        "token {position} is shorter than {MIN_TOKEN_CHARS} characters; generate one with \
         `openssl rand -hex 32`"
    )]
    TooShort { position: usize },
    #[error("token {position} contains spaces, commas or non-ASCII characters")]
    BadCharacters { position: usize },
}

/// The accepted bearer tokens, kept as digests.
#[derive(Clone)]
pub struct TokenSet {
    digests: Arc<[[u8; 32]]>,
}

impl TokenSet {
    /// Validates and digests the configured tokens. Positions in errors
    /// count from 1 and never include the token itself.
    pub fn new(tokens: &[Secret]) -> Result<Self, TokenError> {
        if tokens.is_empty() {
            return Err(TokenError::Empty);
        }
        let mut digests = Vec::with_capacity(tokens.len());
        for (index, token) in tokens.iter().enumerate() {
            let position = index + 1;
            let token = token.expose();
            // What can travel in an Authorization header without quoting.
            if !token.bytes().all(|b| b.is_ascii_graphic() && b != b',') {
                return Err(TokenError::BadCharacters { position });
            }
            if token.len() < MIN_TOKEN_CHARS {
                return Err(TokenError::TooShort { position });
            }
            digests.push(digest(token));
        }
        Ok(TokenSet {
            digests: digests.into(),
        })
    }

    /// Parses the `MCP_AUTH_TOKENS` format: tokens separated by commas.
    pub fn parse(list: &Secret) -> Result<Self, TokenError> {
        let tokens: Vec<Secret> = list
            .expose()
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(Secret::new)
            .collect();
        TokenSet::new(&tokens)
    }

    /// How many tokens are accepted.
    pub fn len(&self) -> usize {
        self.digests.len()
    }

    /// Never true: a set cannot be built without tokens.
    pub fn is_empty(&self) -> bool {
        self.digests.is_empty()
    }

    /// Whether `candidate` is one of the tokens.
    ///
    /// Digests are compared instead of tokens so the comparison is
    /// fixed-length, and every stored digest is compared so timing reveals
    /// neither which token matched nor how much of one was right.
    fn contains(&self, candidate: &str) -> bool {
        let candidate = digest(candidate);
        let found = self.digests.iter().fold(Choice::from(0), |found, known| {
            found | known.ct_eq(&candidate)
        });
        found.into()
    }
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TokenSet({} tokens, [redacted])", self.digests.len())
    }
}

/// Middleware: authenticates a request, or answers `401`.
pub(crate) async fn authenticate(
    State(mode): State<Arc<AuthMode>>,
    mut request: Request,
    next: Next,
) -> Response {
    let outcome = mode.authenticate(request.headers()).await;
    // Whatever happens next, the credentials have served their purpose.
    request.headers_mut().remove(header::AUTHORIZATION);
    match outcome {
        Ok(user) => {
            if let Some(user) = user {
                request.extensions_mut().insert(user);
            }
            next.run(request).await
        }
        Err(challenge) => {
            tracing::debug!(?challenge, "rejected an unauthenticated request");
            challenge.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_A: &str = "a-token-of-sufficient-length-0000001";
    const TOKEN_B: &str = "b-token-of-sufficient-length-0000002";

    fn user() -> SteamId {
        SteamId::new(76_561_197_960_287_930).expect("valid id")
    }

    fn tokens() -> TokenSet {
        TokenSet::new(&[Secret::new(TOKEN_A), Secret::new(TOKEN_B)]).expect("tokens")
    }

    fn headers(authorization: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = authorization {
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(value).expect("header"),
            );
        }
        headers
    }

    #[test]
    fn token_sets_accept_only_their_tokens() {
        let set = tokens();
        assert_eq!(set.len(), 2);
        assert!(!set.is_empty());
        assert!(set.contains(TOKEN_A));
        assert!(set.contains(TOKEN_B));
        assert!(!set.contains("a-token-of-sufficient-length-0000002"));
        assert!(!set.contains(""));
        assert!(!set.contains(&TOKEN_A[..TOKEN_A.len() - 1]));
    }

    #[test]
    fn weak_or_malformed_tokens_are_refused_without_echoing_them() {
        assert_eq!(TokenSet::new(&[]).err(), Some(TokenError::Empty));
        let short = TokenSet::new(&[Secret::new(TOKEN_A), Secret::new("hunter2")]);
        assert_eq!(short.err(), Some(TokenError::TooShort { position: 2 }));
        let spaced = TokenSet::new(&[Secret::new("a token of sufficient length but with spaces")]);
        let error = spaced.expect_err("spaces are refused");
        assert_eq!(error, TokenError::BadCharacters { position: 1 });
        assert!(!error.to_string().contains("sufficient"));
    }

    #[test]
    fn parses_comma_separated_lists() {
        let list = Secret::new(format!(" {TOKEN_A} ,{TOKEN_B},"));
        let set = TokenSet::parse(&list).expect("tokens");
        assert_eq!(set.len(), 2);
        assert!(set.contains(TOKEN_B));
        assert_eq!(
            TokenSet::parse(&Secret::new(" , ")).err(),
            Some(TokenError::Empty)
        );
    }

    #[test]
    fn debug_output_has_no_token_material() {
        let mode = AuthMode::Token {
            tokens: tokens(),
            user: user(),
        };
        let printed = format!("{mode:?}");
        assert!(printed.contains("[redacted]"), "{printed}");
        assert!(!printed.contains("a-token"), "{printed}");
    }

    #[test]
    fn bearer_headers_are_parsed_leniently_on_scheme_case_only() {
        assert_eq!(
            bearer_token(&headers(Some(&format!("Bearer {TOKEN_A}")))),
            Ok(TOKEN_A)
        );
        assert_eq!(
            bearer_token(&headers(Some(&format!("bearer {TOKEN_A}")))),
            Ok(TOKEN_A)
        );
        for bad in [
            None,
            Some("Bearer"),
            Some("Bearer "),
            Some("Basic abc"),
            Some(TOKEN_A),
        ] {
            assert_eq!(
                bearer_token(&headers(bad)),
                Err(Challenge::MissingCredentials),
                "{bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn modes_decide_who_acts() {
        let none = AuthMode::None;
        assert!(!none.authenticates());
        assert_eq!(none.authenticate(&headers(None)).await, Ok(None));
        assert_eq!(none.identity(user()), Identity::single_user(user()));

        let token = AuthMode::Token {
            tokens: tokens(),
            user: user(),
        };
        assert!(token.authenticates());
        assert_eq!(token.identity(user()), Identity::authenticated_only());
        assert_eq!(
            token
                .authenticate(&headers(Some(&format!("Bearer {TOKEN_B}"))))
                .await,
            Ok(Some(AuthedUser { steam_id: user() }))
        );
        assert_eq!(
            token.authenticate(&headers(None)).await,
            Err(Challenge::MissingCredentials)
        );
        assert_eq!(
            token
                .authenticate(&headers(Some("Bearer wrong-wrong-wrong-wrong-wrong-wrong")))
                .await,
            Err(Challenge::InvalidToken)
        );
    }

    #[test]
    fn challenges_follow_rfc_6750() {
        let missing = Challenge::MissingCredentials.into_response();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            missing.headers()[header::WWW_AUTHENTICATE],
            "Bearer realm=\"mcp-server-steam\""
        );
        let invalid = Challenge::InvalidToken.into_response();
        assert_eq!(
            invalid.headers()[header::WWW_AUTHENTICATE],
            "Bearer realm=\"mcp-server-steam\", error=\"invalid_token\""
        );
    }

    /// What a handler behind the middleware gets to see.
    async fn seen_downstream(mode: AuthMode, authorization: Option<&str>) -> String {
        async fn report(request: Request) -> String {
            format!(
                "credentials={} user={:?}",
                request.headers().contains_key(header::AUTHORIZATION),
                request
                    .extensions()
                    .get::<AuthedUser>()
                    .map(|user| user.steam_id.as_u64())
            )
        }
        let app = axum::Router::new()
            .route("/", axum::routing::get(report))
            .layer(axum::middleware::from_fn_with_state(
                Arc::new(mode),
                authenticate,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let mut request = client.get(format!("http://{address}/"));
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        let response = request.send().await.expect("response");
        format!(
            "{} {}",
            response.status().as_u16(),
            response.text().await.expect("body")
        )
    }

    #[tokio::test]
    async fn credentials_stop_at_the_middleware() {
        let token_mode = || AuthMode::Token {
            tokens: tokens(),
            user: user(),
        };
        let bearer = format!("Bearer {TOKEN_A}");
        assert_eq!(
            seen_downstream(token_mode(), Some(&bearer)).await,
            "200 credentials=false user=Some(76561197960287930)"
        );
        assert!(
            seen_downstream(token_mode(), None)
                .await
                .starts_with("401 ")
        );
        // Without authentication a stray header is dropped all the same,
        // and nobody is made up.
        assert_eq!(
            seen_downstream(AuthMode::None, Some(&bearer)).await,
            "200 credentials=false user=None"
        );
    }
}
