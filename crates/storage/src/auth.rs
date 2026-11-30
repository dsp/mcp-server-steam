//! Persistence for the OAuth 2.1 authorization server embedded in HTTP mode.
//!
//! This module stores state; it does not implement the protocol. The server
//! crate validates requests (redirect URIs, PKCE, audiences), generates the
//! random secrets and ids, and decides lifetimes. What lives here are the
//! guarantees that only the store can give, because they need atomicity:
//!
//! - an authorization code is redeemed at most once, and a second attempt
//!   is recognised and revokes what the first one obtained;
//! - a refresh token is rotated at most once, and presenting a rotated
//!   token again revokes its whole family;
//! - an OpenID response nonce is accepted at most once;
//! - once a family is revoked, no request still in flight can add tokens
//!   to it.
//!
//! Secrets (codes and tokens) are only ever stored as [`SecretHash`].
//!
//! Something is valid while `expires_at > now`, with `now` taken from the
//! clock injected into the store, never from the system clock. Expiry is
//! final: the first lookup that finds a token, code or pending
//! authorization expired kills it, so it stays dead even if the clock is
//! later set back (an NTP correction, a restored virtual machine).
//!
//! # Limits
//!
//! Registration and `/authorize` are reachable without authentication, so
//! the store bounds what one request can make it keep: every text field of
//! every record has a maximum length (the `MAX_*` constants below, counted
//! in bytes of UTF-8), and a record that exceeds one is refused with
//! [`steam_mcp_core::Error::InvalidInput`]. The HTTP layer should validate
//! against the same constants first to give a better error.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::{Error, Result, SteamId};

use crate::secret::SecretHash;

#[cfg(any(test, feature = "testing"))]
pub(crate) mod memory;
pub(crate) mod sqlite;

/// Default cap on registered OAuth clients.
///
/// Dynamic Client Registration is an open, unauthenticated endpoint, so
/// the table needs a bound that does not depend on callers behaving. A
/// personal or small shared server sees a handful of real clients; a
/// thousand leaves ample room while bounding the table to a few hundred
/// kilobytes.
pub const DEFAULT_MAX_OAUTH_CLIENTS: usize = 1_000;

/// How long a client is safe from eviction after registering, whatever
/// else is true of it.
///
/// A client registers and then sends its user to `/authorize`; until that
/// request arrives nothing but its age tells it apart from a registration
/// nobody will use. Ten minutes covers a user who reads a "connect"
/// dialog before clicking.
pub const CLIENT_EVICTION_GRACE_SECONDS: u64 = 10 * 60;

/// How long a client that was used, but holds nothing live any more, is
/// kept before it may be evicted to make room.
///
/// Such a client has no valid token, code or pending authorization left,
/// so its user has to sign in again whatever happens; evicting it costs
/// one re-registration. The delay keeps a recently active client from
/// being displaced by a burst of registrations.
pub const CLIENT_IDLE_EVICTION_SECONDS: u64 = 30 * 24 * 60 * 60;

/// The `service` of the [`Error::RateLimited`] with which
/// [`AuthStore::insert_client`] refuses a registration while the client
/// table is full of clients that must not be evicted.
pub const CLIENT_REGISTRATION_SERVICE: &str = "OAuth client registration";

/// Longest server-generated identifier the store accepts: registered
/// client ids, pending authorization ids and token family ids. The server
/// generates them, so this only guards against a bug.
pub const MAX_ID_BYTES: usize = 128;

/// Longest OAuth `client_id` the store accepts in authorizations, codes
/// and tokens. Client ID Metadata Documents identify themselves by an
/// `https://` URL, which can be longer than a generated id.
pub const MAX_CLIENT_ID_BYTES: usize = 1_024;

/// Longest client name, in bytes. The name is untrusted display text;
/// 384 bytes comfortably holds 80 multi-byte Unicode characters plus an
/// ellipsis.
pub const MAX_CLIENT_NAME_BYTES: usize = 384;

/// Most redirect URIs one client may register.
pub const MAX_REDIRECT_URIS: usize = 10;

/// Longest redirect URI, in bytes.
pub const MAX_REDIRECT_URI_BYTES: usize = 2_048;

/// Longest OAuth `state` value, in bytes. Clients choose it freely and
/// some put encoded structures in it, hence the generous size.
pub const MAX_STATE_BYTES: usize = 4_096;

/// Longest `scope` string, in bytes.
pub const MAX_SCOPE_BYTES: usize = 1_024;

/// Longest RFC 8707 `resource` value, in bytes.
pub const MAX_RESOURCE_BYTES: usize = 2_048;

/// Longest PKCE code challenge, in bytes (RFC 7636 allows 43 to 128).
pub const MAX_CODE_CHALLENGE_BYTES: usize = 128;

/// Longest CSRF secret of a pending authorization, in bytes.
pub const MAX_CSRF_SECRET_BYTES: usize = 256;

/// Most rows of one table that a single [`AuthStore::purge_expired`] call
/// deletes. A call that reports this many for a table should be repeated.
pub const PURGE_BATCH_ROWS: usize = 10_000;

/// How long a revoked family stays blocked against new tokens.
///
/// The block only has to outlive requests that were already in flight when
/// the family was revoked (a code exchange between redeeming the code and
/// storing its tokens). A day is far beyond any request and still keeps
/// the table from growing without bound.
pub const REVOKED_FAMILY_RETENTION_SECONDS: u64 = 24 * 60 * 60;

/// An OAuth client to register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOAuthClient {
    /// Random identifier generated by the server.
    pub client_id: String,
    /// The name the client gave itself, if any. Untrusted display text.
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
}

/// A client registered through Dynamic Client Registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    pub created_at: UnixSeconds,
    /// When the client last took part in an authorization or token
    /// request; `None` if it registered and never came back.
    pub last_used_at: Option<UnixSeconds>,
}

/// An `/authorize` request to park while the user logs in and consents.
///
/// `Debug` shows neither the CSRF secret nor the client's `state` and PKCE
/// challenge, so the record can be logged.
#[derive(Clone, PartialEq, Eq)]
pub struct NewPendingAuthorization {
    /// Random identifier generated by the server; it travels through the
    /// browser to find the transaction again.
    pub id: String,
    pub client_id: String,
    /// What to call the client on the consent page.
    pub client_name: String,
    pub redirect_uri: String,
    /// The client's opaque `state`, echoed back on the redirect.
    pub state: Option<String>,
    /// PKCE S256 challenge.
    pub code_challenge: String,
    pub scope: String,
    /// The RFC 8707 resource the client asked a token for.
    pub resource: Option<String>,
    /// Secret bound to the user's browser session, to be compared with
    /// what the consent form submits.
    pub csrf_secret: String,
    pub expires_at: UnixSeconds,
}

/// A parked `/authorize` request. `Debug` redacts the same fields as
/// [`NewPendingAuthorization`].
#[derive(Clone, PartialEq, Eq)]
pub struct PendingAuthorization {
    pub id: String,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub code_challenge: String,
    pub scope: String,
    pub resource: Option<String>,
    pub csrf_secret: String,
    /// Who logged in through Steam; `None` until login finished.
    pub steam_id: Option<SteamId>,
    pub created_at: UnixSeconds,
    pub expires_at: UnixSeconds,
}

/// An authorization code to store. `Debug` redacts the PKCE challenge and
/// shows the code's hash as a short prefix only.
#[derive(Clone, PartialEq, Eq)]
pub struct NewAuthorizationCode {
    pub hash: SecretHash,
    /// The family that tokens issued for this code will belong to. Chosen
    /// when the code is created, so that a replay of the code can revoke
    /// those tokens without having to find them through the code.
    pub family_id: String,
    pub client_id: String,
    pub steam_id: SteamId,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: String,
    pub resource: Option<String>,
    pub expires_at: UnixSeconds,
}

/// What an authorization code stands for, handed out once on redemption.
/// `Debug` redacts the PKCE challenge.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorizationCode {
    pub family_id: String,
    pub client_id: String,
    pub steam_id: SteamId,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: String,
    pub resource: Option<String>,
    pub created_at: UnixSeconds,
    pub expires_at: UnixSeconds,
}

/// Result of [`AuthStore::take_code`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum CodeRedemption {
    /// First presentation of a valid code. The code is now spent, whether
    /// or not the caller goes on to issue tokens.
    Redeemed(AuthorizationCode),
    /// The code had been redeemed before. Either the client or an attacker
    /// holds a stolen code, so the store has already revoked the family;
    /// the caller must answer `invalid_grant`.
    Replayed { family_id: String },
    /// Unknown or expired.
    Invalid,
}

/// The two kinds of bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Access,
    Refresh,
}

/// A token to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewToken {
    pub hash: SecretHash,
    pub kind: TokenKind,
    /// Links all tokens descending from one authorization, so they can be
    /// revoked together.
    pub family_id: String,
    pub client_id: String,
    pub steam_id: SteamId,
    pub scope: String,
    /// The audience: the resource server this token is valid for.
    pub resource: Option<String>,
    pub expires_at: UnixSeconds,
}

/// A stored token that is currently usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRecord {
    pub kind: TokenKind,
    pub family_id: String,
    pub client_id: String,
    pub steam_id: SteamId,
    pub scope: String,
    pub resource: Option<String>,
    pub issued_at: UnixSeconds,
    pub expires_at: UnixSeconds,
}

/// Result of [`AuthStore::insert_tokens`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum TokenIssue {
    Stored,
    /// A family of the batch was revoked in the meantime (the code was
    /// replayed, or the user signed out everywhere). Nothing was stored;
    /// the caller must not hand the tokens out.
    FamilyRevoked,
}

/// Hash and lifetime of a token that replaces a rotated refresh token.
/// Everything else is inherited from the token being rotated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuccessorToken {
    pub hash: SecretHash,
    pub expires_at: UnixSeconds,
}

/// A request to exchange a refresh token for a new token pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshRotation {
    /// The refresh token the client presented.
    pub presented: SecretHash,
    /// The client making the request. Refresh tokens are bound to the
    /// client they were issued to.
    pub client_id: String,
    pub access: SuccessorToken,
    pub refresh: SuccessorToken,
}

/// Result of [`AuthStore::rotate_refresh_token`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum RotationOutcome {
    /// The presented token is spent and both successors are stored. They
    /// carry the family, client, user, scope and resource of the presented
    /// token; `access` is the record of the new access token, and the new
    /// refresh token differs from it only in kind and in the expiry the
    /// caller chose.
    Rotated { access: TokenRecord },
    /// The presented token had already been rotated. A refresh token is
    /// used once, so two parties hold it; the store has already revoked the
    /// whole family and the caller must answer `invalid_grant`.
    Reused { family_id: String },
    /// Unknown, expired, revoked, not a refresh token, or issued to a
    /// different client. Nothing changed.
    Invalid,
}

/// What [`AuthStore::purge_expired`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuthPurge {
    pub transactions: u64,
    pub codes: u64,
    pub tokens: u64,
    pub nonces: u64,
}

/// Stands in for a secret in `Debug` output.
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Shows whether an optional secret is present, not what it is.
fn redacted_option<T>(value: &Option<T>) -> Option<Redacted> {
    value.as_ref().map(|_| Redacted)
}

impl fmt::Debug for NewPendingAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewPendingAuthorization")
            .field("id", &self.id)
            .field("client_id", &self.client_id)
            .field("client_name", &self.client_name)
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &redacted_option(&self.state))
            .field("code_challenge", &Redacted)
            .field("scope", &self.scope)
            .field("resource", &self.resource)
            .field("csrf_secret", &Redacted)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl fmt::Debug for PendingAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingAuthorization")
            .field("id", &self.id)
            .field("client_id", &self.client_id)
            .field("client_name", &self.client_name)
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &redacted_option(&self.state))
            .field("code_challenge", &Redacted)
            .field("scope", &self.scope)
            .field("resource", &self.resource)
            .field("csrf_secret", &Redacted)
            .field("steam_id", &self.steam_id)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl fmt::Debug for NewAuthorizationCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewAuthorizationCode")
            .field("hash", &self.hash)
            .field("family_id", &self.family_id)
            .field("client_id", &self.client_id)
            .field("steam_id", &self.steam_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("code_challenge", &Redacted)
            .field("scope", &self.scope)
            .field("resource", &self.resource)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl fmt::Debug for AuthorizationCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizationCode")
            .field("family_id", &self.family_id)
            .field("client_id", &self.client_id)
            .field("steam_id", &self.steam_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("code_challenge", &Redacted)
            .field("scope", &self.scope)
            .field("resource", &self.resource)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Result of [`AuthStore::register_client`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ClientRegistration {
    Registered(OAuthClient),
    /// The table is full and every client in it is protected from
    /// eviction. Nothing was stored. The HTTP layer should answer 429 with
    /// `Retry-After: retry_after`, which is when the next client may
    /// become evictable.
    AtCapacity {
        retry_after: Duration,
    },
}

fn check_len(what: &str, value: &str, limit: usize) -> Result<()> {
    if value.len() > limit {
        return Err(Error::InvalidInput(format!(
            "{what} is longer than {limit} bytes"
        )));
    }
    Ok(())
}

fn check_optional_len(what: &str, value: Option<&str>, limit: usize) -> Result<()> {
    value.map_or(Ok(()), |value| check_len(what, value, limit))
}

impl NewOAuthClient {
    /// Checks the record against the store's limits. Every store calls
    /// this before anything is written.
    pub fn validate(&self) -> Result<()> {
        check_len("the client id", &self.client_id, MAX_ID_BYTES)?;
        check_optional_len(
            "the client name",
            self.client_name.as_deref(),
            MAX_CLIENT_NAME_BYTES,
        )?;
        if self.redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(Error::InvalidInput(format!(
                "a client may register at most {MAX_REDIRECT_URIS} redirect URIs"
            )));
        }
        for uri in &self.redirect_uris {
            check_len("a redirect URI", uri, MAX_REDIRECT_URI_BYTES)?;
        }
        Ok(())
    }
}

impl NewPendingAuthorization {
    /// Checks the record against the store's limits.
    pub fn validate(&self) -> Result<()> {
        check_len("the pending authorization id", &self.id, MAX_ID_BYTES)?;
        check_len("the client id", &self.client_id, MAX_CLIENT_ID_BYTES)?;
        check_len("the client name", &self.client_name, MAX_CLIENT_NAME_BYTES)?;
        check_len(
            "the redirect URI",
            &self.redirect_uri,
            MAX_REDIRECT_URI_BYTES,
        )?;
        check_optional_len("the state", self.state.as_deref(), MAX_STATE_BYTES)?;
        check_len(
            "the code challenge",
            &self.code_challenge,
            MAX_CODE_CHALLENGE_BYTES,
        )?;
        check_len("the scope", &self.scope, MAX_SCOPE_BYTES)?;
        check_optional_len("the resource", self.resource.as_deref(), MAX_RESOURCE_BYTES)?;
        check_len("the CSRF secret", &self.csrf_secret, MAX_CSRF_SECRET_BYTES)
    }
}

impl NewAuthorizationCode {
    /// Checks the record against the store's limits.
    pub fn validate(&self) -> Result<()> {
        check_len("the token family id", &self.family_id, MAX_ID_BYTES)?;
        check_len("the client id", &self.client_id, MAX_CLIENT_ID_BYTES)?;
        check_len(
            "the redirect URI",
            &self.redirect_uri,
            MAX_REDIRECT_URI_BYTES,
        )?;
        check_len(
            "the code challenge",
            &self.code_challenge,
            MAX_CODE_CHALLENGE_BYTES,
        )?;
        check_len("the scope", &self.scope, MAX_SCOPE_BYTES)?;
        check_optional_len("the resource", self.resource.as_deref(), MAX_RESOURCE_BYTES)
    }
}

impl NewToken {
    /// Checks the record against the store's limits.
    pub fn validate(&self) -> Result<()> {
        check_len("the token family id", &self.family_id, MAX_ID_BYTES)?;
        check_len("the client id", &self.client_id, MAX_CLIENT_ID_BYTES)?;
        check_len("the scope", &self.scope, MAX_SCOPE_BYTES)?;
        check_optional_len("the resource", self.resource.as_deref(), MAX_RESOURCE_BYTES)
    }
}

/// The error with which a registration is refused while the table is full
/// of protected clients.
pub(crate) fn registration_refused(retry_after_seconds: u64) -> Error {
    Error::RateLimited {
        service: CLIENT_REGISTRATION_SERVICE,
        retry_after: Some(Duration::from_secs(retry_after_seconds)),
    }
}

/// How long to tell a refused registrant to wait: until the oldest client
/// that only its age protects leaves the grace period, or the whole grace
/// period when there is no such client.
pub(crate) fn registration_retry_after(
    oldest_young_unused: Option<UnixSeconds>,
    now: UnixSeconds,
) -> u64 {
    oldest_young_unused
        .map(|created_at| {
            created_at
                .saturating_add_unsigned(CLIENT_EVICTION_GRACE_SECONDS)
                .saturating_sub(now)
        })
        .and_then(|seconds| u64::try_from(seconds).ok())
        .map_or(CLIENT_EVICTION_GRACE_SECONDS, |seconds| {
            seconds.clamp(1, CLIENT_EVICTION_GRACE_SECONDS)
        })
}

/// Persistence for the embedded authorization server.
///
/// Every method is atomic: concurrent calls behave as if they ran one
/// after another. Inserting an id or hash that already exists fails with
/// [`steam_mcp_core::Error::InvalidInput`], since the caller generates
/// them randomly and a duplicate can only be a bug.
#[async_trait]
pub trait AuthStore: Send + Sync {
    /// Registers a client.
    ///
    /// When the table is at its cap, room is made by evicting a client
    /// that nobody can be using. A client is protected, and never evicted,
    /// while any of these holds:
    ///
    /// - it has a live token (unexpired, not revoked, not rotated), an
    ///   unredeemed unexpired authorization code, or an unexpired pending
    ///   authorization;
    /// - it registered less than [`CLIENT_EVICTION_GRACE_SECONDS`] ago;
    /// - it was used ([`touch_client`](Self::touch_client)) less than
    ///   [`CLIENT_IDLE_EVICTION_SECONDS`] ago.
    ///
    /// Among the rest, clients that never came back after registering go
    /// first (oldest registration first), then the one unused for the
    /// longest time. A flood of registrations can therefore only displace
    /// its own stale entries, never a client that is signing in or that
    /// holds tokens.
    ///
    /// When nothing may be evicted the registration is refused with
    /// [`Error::RateLimited`] whose `service` is
    /// [`CLIENT_REGISTRATION_SERVICE`] and whose `retry_after` says when to
    /// try again; nothing is stored or evicted. Answer it with HTTP 429.
    /// [`register_client`](Self::register_client) reports the same thing
    /// as a value.
    ///
    /// Fails with [`Error::InvalidInput`] when the record exceeds the
    /// store's limits ([`NewOAuthClient::validate`]) or the id is taken.
    async fn insert_client(&self, client: NewOAuthClient) -> Result<OAuthClient>;

    /// [`insert_client`](Self::insert_client) with the "table is full"
    /// refusal as a value instead of an error, for callers that prefer to
    /// match on it.
    async fn register_client(&self, client: NewOAuthClient) -> Result<ClientRegistration> {
        match self.insert_client(client).await {
            Ok(client) => Ok(ClientRegistration::Registered(client)),
            Err(Error::RateLimited {
                service,
                retry_after,
            }) if service == CLIENT_REGISTRATION_SERVICE => Ok(ClientRegistration::AtCapacity {
                retry_after: retry_after
                    .unwrap_or(Duration::from_secs(CLIENT_EVICTION_GRACE_SECONDS)),
            }),
            Err(error) => Err(error),
        }
    }

    async fn get_client(&self, client_id: &str) -> Result<Option<OAuthClient>>;

    /// Records that a client was used just now. Call it only for requests
    /// that prove a user is behind the client (a completed sign-in, a token
    /// exchange), not for anything an anonymous caller can trigger: a used
    /// client is kept for [`CLIENT_IDLE_EVICTION_SECONDS`]. Returns `false`
    /// when the client does not exist.
    async fn touch_client(&self, client_id: &str) -> Result<bool>;

    /// Parks an authorization request.
    async fn put_transaction(
        &self,
        transaction: NewPendingAuthorization,
    ) -> Result<PendingAuthorization>;

    /// Reads a pending authorization without consuming it; `None` when it
    /// does not exist or has expired.
    async fn get_transaction(&self, id: &str) -> Result<Option<PendingAuthorization>>;

    /// Records who logged in for a pending authorization and returns the
    /// updated record. `None` when it does not exist, has expired, or
    /// already has a user: the user is bound exactly once, so a second
    /// login can never take over a transaction, not even for the same
    /// account. ([`get_transaction`](Self::get_transaction) tells the
    /// cases apart.)
    ///
    /// A dedicated operation rather than read-modify-write by the caller,
    /// which could resurrect a transaction that was taken in between.
    async fn set_transaction_user(
        &self,
        id: &str,
        steam_id: SteamId,
    ) -> Result<Option<PendingAuthorization>>;

    /// Removes and returns a pending authorization, so that a consent can
    /// be acted on only once; `None` when it does not exist or has expired.
    async fn take_transaction(&self, id: &str) -> Result<Option<PendingAuthorization>>;

    /// Stores an authorization code.
    async fn put_code(&self, code: NewAuthorizationCode) -> Result<()>;

    /// Redeems an authorization code.
    ///
    /// Of any number of concurrent calls for one code, exactly one gets
    /// [`CodeRedemption::Redeemed`]. The spent code stays behind as a
    /// tombstone until its `expires_at`, so later attempts are told apart
    /// from unknown codes and trigger revocation of the family.
    async fn take_code(&self, hash: &SecretHash) -> Result<CodeRedemption>;

    /// Stores tokens, all or none.
    ///
    /// Refuses with [`TokenIssue::FamilyRevoked`] when any of the families
    /// has been revoked. This closes the window in which a code is
    /// replayed after its first redemption but before the tokens of that
    /// redemption are stored: revoking found no tokens then, and without
    /// this check they would be issued afterwards and survive.
    async fn insert_tokens(&self, tokens: Vec<NewToken>) -> Result<TokenIssue>;

    /// Looks up a usable token of the given kind: `None` when it does not
    /// exist, is of the other kind, expired, was revoked, or is a refresh
    /// token that has been rotated.
    ///
    /// The kind is a parameter so that a refresh token can never pass as an
    /// access token because a caller forgot to check.
    ///
    /// For the refresh grant, do not treat `None` here as the final
    /// answer: only [`rotate_refresh_token`](Self::rotate_refresh_token)
    /// detects reuse, so it must be called with whatever was presented.
    async fn find_token(&self, hash: &SecretHash, kind: TokenKind) -> Result<Option<TokenRecord>>;

    /// Spends a refresh token and stores its successors in one step.
    ///
    /// Reuse is checked before anything else: a token that was already
    /// rotated revokes its family even if it has meanwhile expired or is
    /// presented by another client, because any second presentation means
    /// the token leaked.
    async fn rotate_refresh_token(&self, rotation: RefreshRotation) -> Result<RotationOutcome>;

    /// Revokes every token of a family and blocks the family against new
    /// tokens. Returns how many tokens changed from usable to revoked.
    async fn revoke_family(&self, family_id: &str) -> Result<u64>;

    /// Signs a user out everywhere: revokes all their tokens, blocks the
    /// families, and discards their unredeemed authorization codes and the
    /// pending authorizations they are signed in to (a consent page that
    /// is still open must not yield new tokens afterwards).
    /// Returns how many tokens changed from usable to revoked.
    async fn revoke_all_for_user(&self, steam_id: SteamId) -> Result<u64>;

    /// Deletes, rather than revokes, everything issued to a user: tokens,
    /// authorization codes and pending authorizations. Their families stay
    /// blocked so a request in flight cannot recreate tokens. Returns how
    /// many tokens were deleted.
    ///
    /// This is the auth half of "delete my data";
    /// [`Database::delete_user`](crate::Database::delete_user) combines it
    /// with the memories in one transaction.
    async fn delete_user(&self, steam_id: SteamId) -> Result<u64>;

    /// Remembers an OpenID response nonce until `expires_at`. Returns
    /// `false` when the nonce was already known, which means the signed
    /// login response is being replayed.
    ///
    /// A nonce stays known until it is purged, even past `expires_at`:
    /// answering "replay" for longer than necessary is the safe direction.
    async fn remember_nonce(&self, nonce: &str, expires_at: UnixSeconds) -> Result<bool>;

    /// Deletes everything that expired at or before `now`: pending
    /// authorizations, codes (including tombstones), tokens (including
    /// revoked and rotated ones), nonces, and family blocks older than
    /// [`REVOKED_FAMILY_RETENTION_SECONDS`]. Clients do not expire.
    ///
    /// Nothing calls this on its own; schedule it (every few minutes is
    /// plenty). One call is cheap and bounded: every table is reached
    /// through an index on its expiry and at most [`PURGE_BATCH_ROWS`]
    /// rows per table are deleted, so after a long pause call it again
    /// while any count comes back at that limit.
    async fn purge_expired(&self, now: UnixSeconds) -> Result<AuthPurge>;
}
