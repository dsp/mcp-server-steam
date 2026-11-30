//! [`AuthStore`] in process memory, for tests of code that needs an auth
//! store but not a database.
//!
//! It follows the same rules as the SQLite store; `tests/suite/auth_contract.rs`
//! runs every scenario against both.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;
use steam_mcp_core::{Error, Result, SteamId};

use super::{
    AuthPurge, AuthStore, AuthorizationCode, CLIENT_EVICTION_GRACE_SECONDS,
    CLIENT_IDLE_EVICTION_SECONDS, CodeRedemption, DEFAULT_MAX_OAUTH_CLIENTS, NewAuthorizationCode,
    NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient, PURGE_BATCH_ROWS,
    PendingAuthorization, REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome,
    TokenIssue, TokenKind, TokenRecord, registration_refused, registration_retry_after,
};
use crate::secret::SecretHash;

struct ClientEntry {
    client: OAuthClient,
    /// Registration order, the tie-break between clients of the same second.
    seq: u64,
}

struct CodeEntry {
    code: AuthorizationCode,
    redeemed: bool,
}

struct TokenEntry {
    record: TokenRecord,
    used: bool,
    revoked: bool,
}

#[derive(Default)]
struct State {
    clients: HashMap<String, ClientEntry>,
    next_client_seq: u64,
    transactions: HashMap<String, PendingAuthorization>,
    codes: HashMap<SecretHash, CodeEntry>,
    tokens: HashMap<SecretHash, TokenEntry>,
    /// Blocked families and when they were blocked.
    revoked_families: HashMap<String, UnixSeconds>,
    /// Nonces and their expiry.
    nonces: HashMap<String, UnixSeconds>,
}

impl State {
    fn revoke_family(&mut self, family_id: &str, now: UnixSeconds) -> u64 {
        let mut revoked = 0;
        for entry in self.tokens.values_mut() {
            if entry.record.family_id == family_id && !entry.revoked {
                entry.revoked = true;
                revoked += 1;
            }
        }
        self.revoked_families
            .entry(family_id.to_owned())
            .or_insert(now);
        revoked
    }

    /// Whether the client still holds a token, code or pending
    /// authorization that could be used.
    fn has_live_grant(&self, client: &OAuthClient, now: UnixSeconds) -> bool {
        let client_id = client.client_id.as_str();
        let initial_window_end = client
            .created_at
            .saturating_add_unsigned(CLIENT_EVICTION_GRACE_SECONDS);
        self.tokens.values().any(|entry| {
            entry.record.client_id == client_id
                && !entry.revoked
                && !entry.used
                && entry.record.expires_at > now
        }) || self.codes.values().any(|entry| {
            entry.code.client_id == client_id && !entry.redeemed && entry.code.expires_at > now
        }) || self.transactions.values().any(|transaction| {
            transaction.client_id == client_id
                && transaction.expires_at > now
                && (transaction.steam_id.is_some()
                    || client.last_used_at.is_some()
                    || transaction.created_at <= initial_window_end)
        })
    }

    /// The clients that may be evicted, least valuable first. The rules
    /// are those documented on [`AuthStore::insert_client`].
    fn evictable_clients(&self, now: UnixSeconds) -> Vec<String> {
        let young_after = now.saturating_sub_unsigned(CLIENT_EVICTION_GRACE_SECONDS);
        let idle_before = now.saturating_sub_unsigned(CLIENT_IDLE_EVICTION_SECONDS);
        let mut candidates: Vec<&ClientEntry> = self
            .clients
            .values()
            .filter(|entry| {
                let client = &entry.client;
                client.created_at <= young_after
                    && client.last_used_at.is_none_or(|used| used <= idle_before)
                    && !self.has_live_grant(client, now)
            })
            .collect();
        candidates.sort_by_key(|entry| {
            let client = &entry.client;
            (
                client.last_used_at.is_some(),
                client.last_used_at.unwrap_or(client.created_at),
                entry.seq,
            )
        });
        candidates
            .into_iter()
            .map(|entry| entry.client.client_id.clone())
            .collect()
    }

    fn block_families_of_user(&mut self, user: SteamId, now: UnixSeconds) {
        let token_families = self
            .tokens
            .values()
            .filter(|entry| entry.record.steam_id == user)
            .map(|entry| &entry.record.family_id);
        let code_families = self
            .codes
            .values()
            .filter(|entry| entry.code.steam_id == user)
            .map(|entry| &entry.code.family_id);
        for family_id in token_families.chain(code_families) {
            self.revoked_families
                .entry(family_id.clone())
                .or_insert(now);
        }
    }
}

fn duplicate(what: &str) -> Error {
    Error::InvalidInput(format!("{what} already exists"))
}

/// Removes the entries `expired` selects and returns how many there were.
fn purge<K, V>(map: &mut HashMap<K, V>, expired: impl Fn(&V) -> bool) -> u64 {
    purge_at_most(map, usize::MAX, expired)
}

/// Like [`purge`], removing at most `limit` entries.
fn purge_at_most<K, V>(map: &mut HashMap<K, V>, limit: usize, expired: impl Fn(&V) -> bool) -> u64 {
    let mut removed = 0;
    map.retain(|_, value| {
        if removed < limit && expired(value) {
            removed += 1;
            false
        } else {
            true
        }
    });
    removed as u64
}

/// An [`AuthStore`] that forgets everything when dropped.
pub struct InMemoryAuthStore {
    clock: Arc<dyn Clock>,
    max_clients: usize,
    state: Mutex<State>,
}

impl InMemoryAuthStore {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        InMemoryAuthStore {
            clock,
            max_clients: DEFAULT_MAX_OAUTH_CLIENTS,
            state: Mutex::new(State::default()),
        }
    }

    /// Overrides the cap on registered clients; at least one is always allowed.
    pub fn with_max_clients(mut self, max_clients: usize) -> Self {
        self.max_clients = max_clients.max(1);
        self
    }

    /// Every method takes this one lock for its whole duration, which is
    /// what makes the operations atomic. No method panics while holding
    /// it, so a poisoned lock still guards consistent state.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl AuthStore for InMemoryAuthStore {
    async fn insert_client(&self, client: NewOAuthClient) -> Result<OAuthClient> {
        client.validate()?;
        let now = self.clock.now();
        let mut state = self.state();
        if state.clients.contains_key(&client.client_id) {
            return Err(duplicate("OAuth client id"));
        }
        let excess = (state.clients.len() + 1).saturating_sub(self.max_clients);
        if excess > 0 {
            let evictable = state.evictable_clients(now);
            if evictable.len() < excess {
                let young_after = now.saturating_sub_unsigned(CLIENT_EVICTION_GRACE_SECONDS);
                let oldest_young = state
                    .clients
                    .values()
                    .map(|entry| &entry.client)
                    .filter(|client| {
                        client.last_used_at.is_none() && client.created_at > young_after
                    })
                    .map(|client| client.created_at)
                    .min();
                return Err(registration_refused(registration_retry_after(
                    oldest_young,
                    now,
                )));
            }
            for victim in evictable.iter().take(excess) {
                state.clients.remove(victim);
            }
        }

        let stored = OAuthClient {
            client_id: client.client_id,
            client_name: client.client_name,
            redirect_uris: client.redirect_uris,
            created_at: now,
            last_used_at: None,
        };
        let seq = state.next_client_seq;
        state.next_client_seq += 1;
        state.clients.insert(
            stored.client_id.clone(),
            ClientEntry {
                client: stored.clone(),
                seq,
            },
        );
        Ok(stored)
    }

    async fn get_client(&self, client_id: &str) -> Result<Option<OAuthClient>> {
        Ok(self
            .state()
            .clients
            .get(client_id)
            .map(|entry| entry.client.clone()))
    }

    async fn touch_client(&self, client_id: &str) -> Result<bool> {
        let now = self.clock.now();
        match self.state().clients.get_mut(client_id) {
            Some(entry) => {
                entry.client.last_used_at = Some(now);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn put_transaction(
        &self,
        transaction: NewPendingAuthorization,
    ) -> Result<PendingAuthorization> {
        transaction.validate()?;
        let now = self.clock.now();
        let mut state = self.state();
        if state.transactions.contains_key(&transaction.id) {
            return Err(duplicate("pending authorization id"));
        }
        let stored = PendingAuthorization {
            id: transaction.id,
            client_id: transaction.client_id,
            client_name: transaction.client_name,
            redirect_uri: transaction.redirect_uri,
            state: transaction.state,
            code_challenge: transaction.code_challenge,
            scope: transaction.scope,
            resource: transaction.resource,
            csrf_secret: transaction.csrf_secret,
            steam_id: None,
            created_at: now,
            expires_at: transaction.expires_at,
        };
        state.transactions.insert(stored.id.clone(), stored.clone());
        Ok(stored)
    }

    async fn get_transaction(&self, id: &str) -> Result<Option<PendingAuthorization>> {
        let now = self.clock.now();
        let mut state = self.state();
        if state
            .transactions
            .get(id)
            .is_some_and(|transaction| transaction.expires_at <= now)
        {
            // Expiry is final, whatever the clock says later.
            state.transactions.remove(id);
        }
        Ok(state.transactions.get(id).cloned())
    }

    async fn set_transaction_user(
        &self,
        id: &str,
        steam_id: SteamId,
    ) -> Result<Option<PendingAuthorization>> {
        let now = self.clock.now();
        let mut state = self.state();
        if state
            .transactions
            .get(id)
            .is_some_and(|transaction| transaction.expires_at <= now)
        {
            state.transactions.remove(id);
        }
        Ok(state
            .transactions
            .get_mut(id)
            .filter(|transaction| transaction.steam_id.is_none())
            .map(|transaction| {
                transaction.steam_id = Some(steam_id);
                transaction.clone()
            }))
    }

    async fn take_transaction(&self, id: &str) -> Result<Option<PendingAuthorization>> {
        let now = self.clock.now();
        Ok(self
            .state()
            .transactions
            .remove(id)
            .filter(|transaction| transaction.expires_at > now))
    }

    async fn put_code(&self, code: NewAuthorizationCode) -> Result<()> {
        code.validate()?;
        let now = self.clock.now();
        let mut state = self.state();
        if state.codes.contains_key(&code.hash) {
            return Err(duplicate("authorization code"));
        }
        state.codes.insert(
            code.hash,
            CodeEntry {
                code: AuthorizationCode {
                    family_id: code.family_id,
                    client_id: code.client_id,
                    steam_id: code.steam_id,
                    redirect_uri: code.redirect_uri,
                    code_challenge: code.code_challenge,
                    scope: code.scope,
                    resource: code.resource,
                    created_at: now,
                    expires_at: code.expires_at,
                },
                redeemed: false,
            },
        );
        Ok(())
    }

    async fn take_code(&self, hash: &SecretHash) -> Result<CodeRedemption> {
        let now = self.clock.now();
        let mut state = self.state();
        let Some(entry) = state.codes.get_mut(hash) else {
            return Ok(CodeRedemption::Invalid);
        };
        if entry.redeemed {
            let family_id = entry.code.family_id.clone();
            state.revoke_family(&family_id, now);
            return Ok(CodeRedemption::Replayed { family_id });
        }
        if entry.code.expires_at <= now {
            // Expiry is final, whatever the clock says later.
            state.codes.remove(hash);
            return Ok(CodeRedemption::Invalid);
        }
        entry.redeemed = true;
        Ok(CodeRedemption::Redeemed(entry.code.clone()))
    }

    async fn insert_tokens(&self, tokens: Vec<NewToken>) -> Result<TokenIssue> {
        for token in &tokens {
            token.validate()?;
        }
        let now = self.clock.now();
        let mut state = self.state();
        if tokens
            .iter()
            .any(|token| state.revoked_families.contains_key(&token.family_id))
        {
            return Ok(TokenIssue::FamilyRevoked);
        }
        // Checked for the whole batch before anything is stored, so that a
        // duplicate leaves nothing behind, like a rolled-back transaction.
        let mut hashes = HashSet::new();
        if tokens
            .iter()
            .any(|token| state.tokens.contains_key(&token.hash) || !hashes.insert(token.hash))
        {
            return Err(duplicate("token"));
        }
        for token in tokens {
            state.tokens.insert(
                token.hash,
                TokenEntry {
                    record: TokenRecord {
                        kind: token.kind,
                        family_id: token.family_id,
                        client_id: token.client_id,
                        steam_id: token.steam_id,
                        scope: token.scope,
                        resource: token.resource,
                        issued_at: now,
                        expires_at: token.expires_at,
                    },
                    used: false,
                    revoked: false,
                },
            );
        }
        Ok(TokenIssue::Stored)
    }

    async fn find_token(&self, hash: &SecretHash, kind: TokenKind) -> Result<Option<TokenRecord>> {
        let now = self.clock.now();
        let mut state = self.state();
        let Some(entry) = state
            .tokens
            .get_mut(hash)
            .filter(|entry| entry.record.kind == kind && !entry.revoked && !entry.used)
        else {
            return Ok(None);
        };
        if entry.record.expires_at <= now {
            // Expiry is final: marked dead so that a clock set back
            // cannot make the token valid again.
            entry.revoked = true;
            return Ok(None);
        }
        Ok(Some(entry.record.clone()))
    }

    async fn rotate_refresh_token(&self, rotation: RefreshRotation) -> Result<RotationOutcome> {
        let now = self.clock.now();
        let mut state = self.state();
        let Some(presented) = state
            .tokens
            .get(&rotation.presented)
            .filter(|entry| entry.record.kind == TokenKind::Refresh)
        else {
            return Ok(RotationOutcome::Invalid);
        };
        if presented.used {
            let family_id = presented.record.family_id.clone();
            state.revoke_family(&family_id, now);
            return Ok(RotationOutcome::Reused { family_id });
        }
        if presented.revoked {
            return Ok(RotationOutcome::Invalid);
        }
        if presented.record.expires_at <= now {
            // Expiry is final, as in `find_token`.
            if let Some(presented) = state.tokens.get_mut(&rotation.presented) {
                presented.revoked = true;
            }
            return Ok(RotationOutcome::Invalid);
        }
        if presented.record.client_id != rotation.client_id {
            return Ok(RotationOutcome::Invalid);
        }
        if rotation.access.hash == rotation.refresh.hash
            || state.tokens.contains_key(&rotation.access.hash)
            || state.tokens.contains_key(&rotation.refresh.hash)
        {
            return Err(duplicate("token"));
        }

        let successor = |kind, expires_at| TokenRecord {
            kind,
            issued_at: now,
            expires_at,
            ..presented.record.clone()
        };
        let access = successor(TokenKind::Access, rotation.access.expires_at);
        let refresh = successor(TokenKind::Refresh, rotation.refresh.expires_at);

        if let Some(presented) = state.tokens.get_mut(&rotation.presented) {
            presented.used = true;
        }
        for (hash, record) in [
            (rotation.access.hash, access.clone()),
            (rotation.refresh.hash, refresh),
        ] {
            state.tokens.insert(
                hash,
                TokenEntry {
                    record,
                    used: false,
                    revoked: false,
                },
            );
        }
        Ok(RotationOutcome::Rotated { access })
    }

    async fn revoke_family(&self, family_id: &str) -> Result<u64> {
        let now = self.clock.now();
        Ok(self.state().revoke_family(family_id, now))
    }

    async fn revoke_all_for_user(&self, steam_id: SteamId) -> Result<u64> {
        let now = self.clock.now();
        let mut state = self.state();
        state.block_families_of_user(steam_id, now);
        let mut revoked = 0;
        for entry in state.tokens.values_mut() {
            if entry.record.steam_id == steam_id && !entry.revoked {
                entry.revoked = true;
                revoked += 1;
            }
        }
        state
            .codes
            .retain(|_, entry| entry.code.steam_id != steam_id || entry.redeemed);
        purge(&mut state.transactions, |transaction| {
            transaction.steam_id == Some(steam_id)
        });
        Ok(revoked)
    }

    async fn delete_user(&self, steam_id: SteamId) -> Result<u64> {
        let now = self.clock.now();
        let mut state = self.state();
        state.block_families_of_user(steam_id, now);
        let tokens = purge(&mut state.tokens, |entry| entry.record.steam_id == steam_id);
        purge(&mut state.codes, |entry| entry.code.steam_id == steam_id);
        purge(&mut state.transactions, |transaction| {
            transaction.steam_id == Some(steam_id)
        });
        Ok(tokens)
    }

    async fn remember_nonce(&self, nonce: &str, expires_at: UnixSeconds) -> Result<bool> {
        let mut state = self.state();
        if state.nonces.contains_key(nonce) {
            return Ok(false);
        }
        state.nonces.insert(nonce.to_owned(), expires_at);
        Ok(true)
    }

    async fn purge_expired(&self, now: UnixSeconds) -> Result<AuthPurge> {
        let mut state = self.state();
        let limit = PURGE_BATCH_ROWS;
        let removed = AuthPurge {
            transactions: purge_at_most(&mut state.transactions, limit, |t| t.expires_at <= now),
            codes: purge_at_most(&mut state.codes, limit, |entry| {
                entry.code.expires_at <= now
            }),
            tokens: purge_at_most(&mut state.tokens, limit, |entry| {
                entry.record.expires_at <= now
            }),
            nonces: purge_at_most(&mut state.nonces, limit, |expires_at| *expires_at <= now),
        };
        let blocked_before = now.saturating_sub_unsigned(REVOKED_FAMILY_RETENTION_SECONDS);
        purge_at_most(&mut state.revoked_families, limit, |revoked_at| {
            *revoked_at <= blocked_before
        });
        Ok(removed)
    }
}
