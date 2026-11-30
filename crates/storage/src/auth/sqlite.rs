//! [`AuthStore`] on SQLite.
//!
//! Each trait method is one `IMMEDIATE` transaction on the single
//! connection, which is what makes "take", "rotate" and "remember" atomic
//! both within the process and against another process on the same file.

use async_trait::async_trait;
use rusqlite::{Connection, Params, Row, params};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::{Error, Result, SteamId};

use super::{
    AuthPurge, AuthStore, AuthorizationCode, CLIENT_EVICTION_GRACE_SECONDS,
    CLIENT_IDLE_EVICTION_SECONDS, CodeRedemption, DEFAULT_MAX_OAUTH_CLIENTS, NewAuthorizationCode,
    NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient, PURGE_BATCH_ROWS,
    PendingAuthorization, REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome,
    TokenIssue, TokenKind, TokenRecord, registration_refused, registration_retry_after,
};
use crate::db::{Database, DbError, DbResult, corrupt, steam_id_from_sql, steam_id_to_sql};
use crate::secret::SecretHash;

macro_rules! transaction_columns {
    () => {
        "id, client_id, client_name, redirect_uri, state, code_challenge, scope, resource, \
         csrf_secret, steam_id, created_at, expires_at"
    };
}

/// The embedded authorization server's state, persisted in SQLite.
#[derive(Debug, Clone)]
pub struct SqliteAuthStore {
    db: Database,
    max_clients: usize,
}

impl SqliteAuthStore {
    pub fn new(db: Database) -> Self {
        SqliteAuthStore {
            db,
            max_clients: DEFAULT_MAX_OAUTH_CLIENTS,
        }
    }

    /// Overrides the cap on registered clients. At least one client is
    /// always allowed, otherwise nothing could ever register.
    pub fn with_max_clients(mut self, max_clients: usize) -> Self {
        self.max_clients = max_clients.max(1);
        self
    }
}

fn duplicate(what: &'static str) -> DbError {
    DbError::Domain(Error::InvalidInput(format!("{what} already exists")))
}

fn kind_to_sql(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Access => "access",
        TokenKind::Refresh => "refresh",
    }
}

fn optional_steam_id(raw: Option<i64>) -> DbResult<Option<SteamId>> {
    raw.map(steam_id_from_sql).transpose()
}

fn client_from_row(row: &Row<'_>) -> DbResult<OAuthClient> {
    let redirect_uris: String = row.get(2)?;
    Ok(OAuthClient {
        client_id: row.get(0)?,
        client_name: row.get(1)?,
        redirect_uris: serde_json::from_str(&redirect_uris)
            .map_err(|_| corrupt("client redirect URIs"))?,
        created_at: row.get(3)?,
        last_used_at: row.get(4)?,
    })
}

fn transaction_from_row(row: &Row<'_>) -> DbResult<PendingAuthorization> {
    Ok(PendingAuthorization {
        id: row.get(0)?,
        client_id: row.get(1)?,
        client_name: row.get(2)?,
        redirect_uri: row.get(3)?,
        state: row.get(4)?,
        code_challenge: row.get(5)?,
        scope: row.get(6)?,
        resource: row.get(7)?,
        csrf_secret: row.get(8)?,
        steam_id: optional_steam_id(row.get(9)?)?,
        created_at: row.get(10)?,
        expires_at: row.get(11)?,
    })
}

fn query_transaction(
    connection: &Connection,
    sql: &'static str,
    params: impl Params,
) -> DbResult<Option<PendingAuthorization>> {
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query(params)?;
    rows.next()?.map(transaction_from_row).transpose()
}

/// Marks a family's tokens revoked and blocks the family against new ones.
/// Returns how many tokens were still usable.
fn revoke_family_in(connection: &Connection, family_id: &str, now: UnixSeconds) -> DbResult<u64> {
    let revoked = connection
        .prepare_cached("UPDATE tokens SET revoked = 1 WHERE family_id = ?1 AND revoked = 0")?
        .execute([family_id])?;
    connection
        .prepare_cached(
            "INSERT INTO revoked_families (family_id, revoked_at) VALUES (?1, ?2)
             ON CONFLICT (family_id) DO NOTHING",
        )?
        .execute(params![family_id, now])?;
    Ok(revoked as u64)
}

/// Deletes one pending authorization. Used when a lookup finds it expired:
/// expiry is final, whatever the clock says later.
fn delete_transaction(connection: &Connection, id: &str) -> DbResult<()> {
    connection
        .prepare_cached("DELETE FROM authorization_transactions WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Deletes the pending authorizations a user is signed in to.
fn delete_transactions_of_user(connection: &Connection, user: SteamId) -> DbResult<()> {
    connection
        .prepare_cached("DELETE FROM authorization_transactions WHERE steam_id = ?1")?
        .execute([steam_id_to_sql(user)])?;
    Ok(())
}

/// What [`AuthStore::purge_expired`] does, as a function so that
/// [`Database::purge_all`] can run it too. Every statement finds its rows
/// through the index on the expiry column and deletes at most `limit` of
/// them. Returns the counts and how many family blocks were lifted.
pub(crate) fn purge_expired_in(
    connection: &Connection,
    now: UnixSeconds,
    limit: usize,
) -> DbResult<(AuthPurge, u64)> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let delete = |sql: &'static str, before: UnixSeconds| -> DbResult<u64> {
        Ok(connection
            .prepare_cached(sql)?
            .execute(params![before, limit])? as u64)
    };
    let purge = AuthPurge {
        transactions: delete(PURGE_TRANSACTIONS, now)?,
        codes: delete(PURGE_CODES, now)?,
        tokens: delete(PURGE_TOKENS, now)?,
        nonces: delete(PURGE_NONCES, now)?,
    };
    let families = delete(
        PURGE_REVOKED_FAMILIES,
        now.saturating_sub_unsigned(REVOKED_FAMILY_RETENTION_SECONDS),
    )?;
    Ok((purge, families))
}

// Each purge statement takes the cutoff as ?1 and the row limit as ?2, and
// finds its rows through the index on the expiry column. A test checks the
// query plan of every one of them.
const PURGE_TRANSACTIONS: &str = "DELETE FROM authorization_transactions WHERE id IN (
     SELECT id FROM authorization_transactions WHERE expires_at <= ?1 LIMIT ?2)";
const PURGE_CODES: &str = "DELETE FROM authorization_codes WHERE code_hash IN (
     SELECT code_hash FROM authorization_codes WHERE expires_at <= ?1 LIMIT ?2)";
const PURGE_TOKENS: &str = "DELETE FROM tokens WHERE token_hash IN (
     SELECT token_hash FROM tokens WHERE expires_at <= ?1 LIMIT ?2)";
const PURGE_NONCES: &str = "DELETE FROM openid_nonces WHERE nonce_hash IN (
     SELECT nonce_hash FROM openid_nonces WHERE expires_at <= ?1 LIMIT ?2)";
const PURGE_REVOKED_FAMILIES: &str = "DELETE FROM revoked_families WHERE family_id IN (
     SELECT family_id FROM revoked_families WHERE revoked_at <= ?1 LIMIT ?2)";

#[cfg(test)]
pub(crate) const PURGE_STATEMENTS: &[&str] = &[
    PURGE_TRANSACTIONS,
    PURGE_CODES,
    PURGE_TOKENS,
    PURGE_NONCES,
    PURGE_REVOKED_FAMILIES,
];

/// Blocks every family the user has tokens or codes in. Codes are included
/// because a redeemed code whose tokens are not stored yet is exactly the
/// request in flight that the block exists for.
fn block_families_of_user(
    connection: &Connection,
    user: SteamId,
    now: UnixSeconds,
) -> DbResult<()> {
    connection
        .prepare_cached(
            "INSERT OR IGNORE INTO revoked_families (family_id, revoked_at)
             SELECT family_id, ?2 FROM tokens WHERE steam_id = ?1
             UNION
             SELECT family_id, ?2 FROM authorization_codes WHERE steam_id = ?1",
        )?
        .execute(params![steam_id_to_sql(user), now])?;
    Ok(())
}

/// Deletes everything issued to one user and returns the number of tokens
/// removed. Shared with [`Database::delete_user`], which runs it in the
/// same transaction as the deletion of the memories.
pub(crate) fn delete_user_in(
    connection: &Connection,
    user: SteamId,
    now: UnixSeconds,
) -> DbResult<u64> {
    block_families_of_user(connection, user, now)?;
    let tokens = connection
        .prepare_cached("DELETE FROM tokens WHERE steam_id = ?1")?
        .execute([steam_id_to_sql(user)])?;
    connection
        .prepare_cached("DELETE FROM authorization_codes WHERE steam_id = ?1")?
        .execute([steam_id_to_sql(user)])?;
    delete_transactions_of_user(connection, user)?;
    Ok(tokens as u64)
}

/// The fields of a token row that are not its hash, kind or lifetime.
struct TokenGrant<'a> {
    family_id: &'a str,
    client_id: &'a str,
    steam_id: SteamId,
    scope: &'a str,
    resource: Option<&'a str>,
}

fn insert_token(
    connection: &Connection,
    hash: &SecretHash,
    kind: TokenKind,
    grant: &TokenGrant<'_>,
    issued_at: UnixSeconds,
    expires_at: UnixSeconds,
) -> DbResult<TokenRecord> {
    let inserted = connection
        .prepare_cached(
            "INSERT INTO tokens
                 (token_hash, kind, family_id, client_id, steam_id, scope, resource, issued_at,
                  expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (token_hash) DO NOTHING",
        )?
        .execute(params![
            hash.as_bytes(),
            kind_to_sql(kind),
            grant.family_id,
            grant.client_id,
            steam_id_to_sql(grant.steam_id),
            grant.scope,
            grant.resource,
            issued_at,
            expires_at,
        ])?;
    if inserted == 0 {
        return Err(duplicate("token"));
    }
    Ok(TokenRecord {
        kind,
        family_id: grant.family_id.to_owned(),
        client_id: grant.client_id.to_owned(),
        steam_id: grant.steam_id,
        scope: grant.scope.to_owned(),
        resource: grant.resource.map(str::to_owned),
        issued_at,
        expires_at,
    })
}

/// Marks one token as no longer usable, for good.
fn kill_token(connection: &Connection, hash: &SecretHash) -> DbResult<()> {
    connection
        .prepare_cached("UPDATE tokens SET revoked = 1 WHERE token_hash = ?1")?
        .execute([hash.as_bytes()])?;
    Ok(())
}

fn is_family_blocked(connection: &Connection, family_id: &str) -> DbResult<bool> {
    Ok(connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM revoked_families WHERE family_id = ?1)")?
        .query_row([family_id], |row| row.get(0))?)
}

#[async_trait]
impl AuthStore for SqliteAuthStore {
    async fn insert_client(&self, client: NewOAuthClient) -> Result<OAuthClient> {
        client.validate()?;
        let now = self.db.now();
        let max_clients = i64::try_from(self.max_clients).unwrap_or(i64::MAX);
        self.db
            .write("register client", move |tx| {
                // Checked first, so that a registration that is going to
                // be rejected anyway costs nobody their place.
                let taken: bool = tx
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM oauth_clients WHERE client_id = ?1)",
                    )?
                    .query_row([&client.client_id], |row| row.get(0))?;
                if taken {
                    return Err(duplicate("OAuth client id"));
                }

                let count: i64 = tx
                    .prepare_cached("SELECT COUNT(*) FROM oauth_clients")?
                    .query_row([], |row| row.get(0))?;
                let excess = count.saturating_add(1).saturating_sub(max_clients);
                if excess > 0 {
                    let young_after = now.saturating_sub_unsigned(CLIENT_EVICTION_GRACE_SECONDS);
                    let idle_before = now.saturating_sub_unsigned(CLIENT_IDLE_EVICTION_SECONDS);
                    let grace = i64::try_from(CLIENT_EVICTION_GRACE_SECONDS).unwrap_or(i64::MAX);
                    // Only clients that hold nothing live, are past the
                    // grace period and were not used lately. Never-used
                    // ones sort first (oldest registration first), then
                    // used ones by least recent use. The table is capped,
                    // so the scan is bounded, and each NOT EXISTS is one
                    // probe of an index on `client_id`.
                    //
                    // An unauthenticated `/authorize` (steam_id IS NULL)
                    // protects a never-used client only when started during
                    // its initial registration grace window, so an attacker
                    // cannot keep pinning unused clients indefinitely.
                    let evicted = tx
                        .prepare_cached(
                            "DELETE FROM oauth_clients WHERE rowid IN (
                                 SELECT c.rowid FROM oauth_clients AS c
                                 WHERE c.created_at <= ?1
                                   AND (c.last_used_at IS NULL OR c.last_used_at <= ?2)
                                   AND NOT EXISTS (
                                       SELECT 1 FROM tokens AS t
                                       WHERE t.client_id = c.client_id AND t.revoked = 0
                                         AND t.used_at IS NULL AND t.expires_at > ?3)
                                   AND NOT EXISTS (
                                       SELECT 1 FROM authorization_codes AS a
                                       WHERE a.client_id = c.client_id
                                         AND a.redeemed_at IS NULL AND a.expires_at > ?3)
                                   AND NOT EXISTS (
                                       SELECT 1 FROM authorization_transactions AS p
                                       WHERE p.client_id = c.client_id
                                         AND p.expires_at > ?3
                                         AND (p.steam_id IS NOT NULL
                                              OR c.last_used_at IS NOT NULL
                                              OR p.created_at <= c.created_at + ?5))
                                 ORDER BY c.last_used_at IS NOT NULL,
                                          COALESCE(c.last_used_at, c.created_at),
                                          c.rowid
                                 LIMIT ?4)",
                        )?
                        .execute(params![young_after, idle_before, now, excess, grace])?;
                    if (evicted as i64) < excess {
                        // Returning an error rolls the evictions back: a
                        // refused registration changes nothing.
                        let oldest_young: Option<UnixSeconds> = tx
                            .prepare_cached(
                                "SELECT MIN(created_at) FROM oauth_clients
                                 WHERE last_used_at IS NULL AND created_at > ?1",
                            )?
                            .query_row([young_after], |row| row.get(0))?;
                        return Err(registration_refused(registration_retry_after(
                            oldest_young,
                            now,
                        ))
                        .into());
                    }
                }

                let redirect_uris = serde_json::to_string(&client.redirect_uris).map_err(|_| {
                    Error::Storage("client redirect URIs could not be encoded".to_owned())
                })?;
                tx.prepare_cached(
                    "INSERT INTO oauth_clients (client_id, client_name, redirect_uris, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                )?
                .execute(params![
                    client.client_id,
                    client.client_name,
                    redirect_uris,
                    now
                ])?;
                Ok(OAuthClient {
                    client_id: client.client_id,
                    client_name: client.client_name,
                    redirect_uris: client.redirect_uris,
                    created_at: now,
                    last_used_at: None,
                })
            })
            .await
    }

    async fn get_client(&self, client_id: &str) -> Result<Option<OAuthClient>> {
        let client_id = client_id.to_owned();
        self.db
            .read("read client", move |connection| {
                let mut statement = connection.prepare_cached(
                    "SELECT client_id, client_name, redirect_uris, created_at, last_used_at
                     FROM oauth_clients WHERE client_id = ?1",
                )?;
                let mut rows = statement.query([client_id])?;
                rows.next()?.map(client_from_row).transpose()
            })
            .await
    }

    async fn touch_client(&self, client_id: &str) -> Result<bool> {
        let client_id = client_id.to_owned();
        let now = self.db.now();
        self.db
            .write("touch client", move |tx| {
                let updated = tx
                    .prepare_cached(
                        "UPDATE oauth_clients SET last_used_at = ?1 WHERE client_id = ?2",
                    )?
                    .execute(params![now, client_id])?;
                Ok(updated == 1)
            })
            .await
    }

    async fn put_transaction(
        &self,
        transaction: NewPendingAuthorization,
    ) -> Result<PendingAuthorization> {
        transaction.validate()?;
        let now = self.db.now();
        self.db
            .write("store pending authorization", move |tx| {
                let inserted = tx
                    .prepare_cached(
                        "INSERT INTO authorization_transactions
                             (id, client_id, client_name, redirect_uri, state, code_challenge,
                              scope, resource, csrf_secret, created_at, expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                         ON CONFLICT (id) DO NOTHING",
                    )?
                    .execute(params![
                        transaction.id,
                        transaction.client_id,
                        transaction.client_name,
                        transaction.redirect_uri,
                        transaction.state,
                        transaction.code_challenge,
                        transaction.scope,
                        transaction.resource,
                        transaction.csrf_secret,
                        now,
                        transaction.expires_at,
                    ])?;
                if inserted == 0 {
                    return Err(duplicate("pending authorization id"));
                }
                Ok(PendingAuthorization {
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
                })
            })
            .await
    }

    async fn get_transaction(&self, id: &str) -> Result<Option<PendingAuthorization>> {
        let id = id.to_owned();
        let now = self.db.now();
        self.db
            .read("read pending authorization", move |connection| {
                let found = query_transaction(
                    connection,
                    concat!(
                        "SELECT ",
                        transaction_columns!(),
                        " FROM authorization_transactions WHERE id = ?1"
                    ),
                    [&id],
                )?;
                match found {
                    Some(transaction) if transaction.expires_at > now => Ok(Some(transaction)),
                    Some(_) => {
                        delete_transaction(connection, &id)?;
                        Ok(None)
                    }
                    None => Ok(None),
                }
            })
            .await
    }

    async fn set_transaction_user(
        &self,
        id: &str,
        steam_id: SteamId,
    ) -> Result<Option<PendingAuthorization>> {
        let id = id.to_owned();
        let now = self.db.now();
        self.db
            .write("record login on pending authorization", move |tx| {
                tx.prepare_cached(
                    "DELETE FROM authorization_transactions WHERE id = ?1 AND expires_at <= ?2",
                )?
                .execute(params![id, now])?;
                // `steam_id IS NULL` makes the binding happen once: the
                // second of two logins for one transaction changes nothing.
                query_transaction(
                    tx,
                    concat!(
                        "UPDATE authorization_transactions SET steam_id = ?1
                         WHERE id = ?2 AND steam_id IS NULL
                         RETURNING ",
                        transaction_columns!()
                    ),
                    params![steam_id_to_sql(steam_id), id],
                )
            })
            .await
    }

    async fn take_transaction(&self, id: &str) -> Result<Option<PendingAuthorization>> {
        let id = id.to_owned();
        let now = self.db.now();
        self.db
            .write("take pending authorization", move |tx| {
                // An expired row is deleted as well, it is of no further use.
                let taken = query_transaction(
                    tx,
                    concat!(
                        "DELETE FROM authorization_transactions WHERE id = ?1 RETURNING ",
                        transaction_columns!()
                    ),
                    [id],
                )?;
                Ok(taken.filter(|transaction| transaction.expires_at > now))
            })
            .await
    }

    async fn put_code(&self, code: NewAuthorizationCode) -> Result<()> {
        code.validate()?;
        let now = self.db.now();
        self.db
            .write("store authorization code", move |tx| {
                let inserted = tx
                    .prepare_cached(
                        "INSERT INTO authorization_codes
                             (code_hash, family_id, client_id, steam_id, redirect_uri,
                              code_challenge, scope, resource, created_at, expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                         ON CONFLICT (code_hash) DO NOTHING",
                    )?
                    .execute(params![
                        code.hash.as_bytes(),
                        code.family_id,
                        code.client_id,
                        steam_id_to_sql(code.steam_id),
                        code.redirect_uri,
                        code.code_challenge,
                        code.scope,
                        code.resource,
                        now,
                        code.expires_at,
                    ])?;
                if inserted == 0 {
                    return Err(duplicate("authorization code"));
                }
                Ok(())
            })
            .await
    }

    async fn take_code(&self, hash: &SecretHash) -> Result<CodeRedemption> {
        let hash = *hash;
        // Avoid opening a BEGIN IMMEDIATE write transaction for forged or
        // unknown codes (which can arrive in unauthenticated `/token` floods).
        let exists = self
            .db
            .read("check authorization code", move |connection| {
                let found: bool = connection
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM authorization_codes WHERE code_hash = ?1)",
                    )?
                    .query_row([hash.as_bytes()], |row| row.get(0))?;
                Ok(found)
            })
            .await?;
        if !exists {
            return Ok(CodeRedemption::Invalid);
        }
        let now = self.db.now();
        self.db
            .write("redeem authorization code", move |tx| {
                let found = {
                    let mut statement = tx.prepare_cached(
                        "SELECT family_id, client_id, steam_id, redirect_uri, code_challenge,
                                scope, resource, created_at, expires_at, redeemed_at
                         FROM authorization_codes WHERE code_hash = ?1",
                    )?;
                    let mut rows = statement.query([hash.as_bytes()])?;
                    match rows.next()? {
                        Some(row) => {
                            let code = AuthorizationCode {
                                family_id: row.get(0)?,
                                client_id: row.get(1)?,
                                steam_id: steam_id_from_sql(row.get(2)?)?,
                                redirect_uri: row.get(3)?,
                                code_challenge: row.get(4)?,
                                scope: row.get(5)?,
                                resource: row.get(6)?,
                                created_at: row.get(7)?,
                                expires_at: row.get(8)?,
                            };
                            let redeemed_at: Option<UnixSeconds> = row.get(9)?;
                            Some((code, redeemed_at))
                        }
                        None => None,
                    }
                };
                let Some((code, redeemed_at)) = found else {
                    return Ok(CodeRedemption::Invalid);
                };
                if redeemed_at.is_some() {
                    revoke_family_in(tx, &code.family_id, now)?;
                    return Ok(CodeRedemption::Replayed {
                        family_id: code.family_id,
                    });
                }
                if code.expires_at <= now {
                    // Expiry is final: the row goes, so the code cannot
                    // come back to life if the clock is set back.
                    tx.prepare_cached("DELETE FROM authorization_codes WHERE code_hash = ?1")?
                        .execute([hash.as_bytes()])?;
                    return Ok(CodeRedemption::Invalid);
                }
                tx.prepare_cached(
                    "UPDATE authorization_codes SET redeemed_at = ?1 WHERE code_hash = ?2",
                )?
                .execute(params![now, hash.as_bytes()])?;
                Ok(CodeRedemption::Redeemed(code))
            })
            .await
    }

    async fn insert_tokens(&self, tokens: Vec<NewToken>) -> Result<TokenIssue> {
        for token in &tokens {
            token.validate()?;
        }
        let now = self.db.now();
        self.db
            .write("store tokens", move |tx| {
                for token in &tokens {
                    if is_family_blocked(tx, &token.family_id)? {
                        return Ok(TokenIssue::FamilyRevoked);
                    }
                }
                for token in &tokens {
                    let grant = TokenGrant {
                        family_id: &token.family_id,
                        client_id: &token.client_id,
                        steam_id: token.steam_id,
                        scope: &token.scope,
                        resource: token.resource.as_deref(),
                    };
                    insert_token(tx, &token.hash, token.kind, &grant, now, token.expires_at)?;
                }
                Ok(TokenIssue::Stored)
            })
            .await
    }

    async fn find_token(&self, hash: &SecretHash, kind: TokenKind) -> Result<Option<TokenRecord>> {
        let hash = *hash;
        let now = self.db.now();
        self.db
            .read("look up token", move |connection| {
                let record = {
                    let mut statement = connection.prepare_cached(
                        "SELECT family_id, client_id, steam_id, scope, resource, issued_at,
                                expires_at
                         FROM tokens
                         WHERE token_hash = ?1 AND kind = ?2 AND revoked = 0 AND used_at IS NULL",
                    )?;
                    let mut rows = statement.query(params![hash.as_bytes(), kind_to_sql(kind)])?;
                    let Some(row) = rows.next()? else {
                        return Ok(None);
                    };
                    TokenRecord {
                        kind,
                        family_id: row.get(0)?,
                        client_id: row.get(1)?,
                        steam_id: steam_id_from_sql(row.get(2)?)?,
                        scope: row.get(3)?,
                        resource: row.get(4)?,
                        issued_at: row.get(5)?,
                        expires_at: row.get(6)?,
                    }
                };
                if record.expires_at > now {
                    return Ok(Some(record));
                }
                // Expiry is final. Without this write the token would be
                // accepted again whenever the clock is set back before a
                // purge removed it. The row stays until then, marked dead.
                kill_token(connection, &hash)?;
                Ok(None)
            })
            .await
    }

    async fn rotate_refresh_token(&self, rotation: RefreshRotation) -> Result<RotationOutcome> {
        // Avoid opening a BEGIN IMMEDIATE write transaction when the
        // presented token does not exist at all.
        let presented = rotation.presented;
        let exists = self
            .db
            .read("check refresh token", move |connection| {
                let found: bool = connection
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM tokens WHERE token_hash = ?1 AND kind = 'refresh')",
                    )?
                    .query_row([presented.as_bytes()], |row| row.get(0))?;
                Ok(found)
            })
            .await?;
        if !exists {
            return Ok(RotationOutcome::Invalid);
        }
        let now = self.db.now();
        self.db
            .write("rotate refresh token", move |tx| {
                struct Presented {
                    family_id: String,
                    client_id: String,
                    steam_id: SteamId,
                    scope: String,
                    resource: Option<String>,
                    expires_at: UnixSeconds,
                    used: bool,
                    revoked: bool,
                }
                let found = {
                    let mut statement = tx.prepare_cached(
                        "SELECT family_id, client_id, steam_id, scope, resource, expires_at,
                                used_at IS NOT NULL, revoked
                         FROM tokens WHERE token_hash = ?1 AND kind = 'refresh'",
                    )?;
                    let mut rows = statement.query([rotation.presented.as_bytes()])?;
                    match rows.next()? {
                        Some(row) => Some(Presented {
                            family_id: row.get(0)?,
                            client_id: row.get(1)?,
                            steam_id: steam_id_from_sql(row.get(2)?)?,
                            scope: row.get(3)?,
                            resource: row.get(4)?,
                            expires_at: row.get(5)?,
                            used: row.get(6)?,
                            revoked: row.get(7)?,
                        }),
                        None => None,
                    }
                };
                let Some(presented) = found else {
                    return Ok(RotationOutcome::Invalid);
                };
                if presented.used {
                    revoke_family_in(tx, &presented.family_id, now)?;
                    return Ok(RotationOutcome::Reused {
                        family_id: presented.family_id,
                    });
                }
                if presented.revoked {
                    return Ok(RotationOutcome::Invalid);
                }
                if presented.expires_at <= now {
                    // Expiry is final, as in `find_token`.
                    kill_token(tx, &rotation.presented)?;
                    return Ok(RotationOutcome::Invalid);
                }
                if presented.client_id != rotation.client_id {
                    return Ok(RotationOutcome::Invalid);
                }

                tx.prepare_cached("UPDATE tokens SET used_at = ?1 WHERE token_hash = ?2")?
                    .execute(params![now, rotation.presented.as_bytes()])?;
                let grant = TokenGrant {
                    family_id: &presented.family_id,
                    client_id: &presented.client_id,
                    steam_id: presented.steam_id,
                    scope: &presented.scope,
                    resource: presented.resource.as_deref(),
                };
                let access = insert_token(
                    tx,
                    &rotation.access.hash,
                    TokenKind::Access,
                    &grant,
                    now,
                    rotation.access.expires_at,
                )?;
                insert_token(
                    tx,
                    &rotation.refresh.hash,
                    TokenKind::Refresh,
                    &grant,
                    now,
                    rotation.refresh.expires_at,
                )?;
                Ok(RotationOutcome::Rotated { access })
            })
            .await
    }

    async fn revoke_family(&self, family_id: &str) -> Result<u64> {
        let family_id = family_id.to_owned();
        let now = self.db.now();
        self.db
            .write("revoke token family", move |tx| {
                revoke_family_in(tx, &family_id, now)
            })
            .await
    }

    async fn revoke_all_for_user(&self, steam_id: SteamId) -> Result<u64> {
        let now = self.db.now();
        self.db
            .write("revoke tokens of user", move |tx| {
                block_families_of_user(tx, steam_id, now)?;
                let revoked = tx
                    .prepare_cached(
                        "UPDATE tokens SET revoked = 1 WHERE steam_id = ?1 AND revoked = 0",
                    )?
                    .execute([steam_id_to_sql(steam_id)])?;
                // Redeemed codes stay as tombstones so a replay is still
                // recognised; unredeemed ones must simply stop working.
                tx.prepare_cached(
                    "DELETE FROM authorization_codes WHERE steam_id = ?1 AND redeemed_at IS NULL",
                )?
                .execute([steam_id_to_sql(steam_id)])?;
                // A consent page that is still open for this user must not
                // turn into a fresh family after the sign-out.
                delete_transactions_of_user(tx, steam_id)?;
                Ok(revoked as u64)
            })
            .await
    }

    async fn delete_user(&self, steam_id: SteamId) -> Result<u64> {
        let now = self.db.now();
        self.db
            .write("delete auth data of user", move |tx| {
                delete_user_in(tx, steam_id, now)
            })
            .await
    }

    async fn remember_nonce(&self, nonce: &str, expires_at: UnixSeconds) -> Result<bool> {
        // Stored as a hash: the nonce is chosen by whoever sends the login
        // response, and hashing gives every row the same small size no
        // matter what was sent. It never has to be read back.
        let hash = SecretHash::of(nonce);
        self.db
            .write("remember login nonce", move |tx| {
                let inserted = tx
                    .prepare_cached(
                        "INSERT INTO openid_nonces (nonce_hash, expires_at) VALUES (?1, ?2)
                         ON CONFLICT (nonce_hash) DO NOTHING",
                    )?
                    .execute(params![hash.as_bytes(), expires_at])?;
                Ok(inserted == 1)
            })
            .await
    }

    async fn purge_expired(&self, now: UnixSeconds) -> Result<AuthPurge> {
        self.db
            .write("purge auth data", move |tx| {
                let (purge, _families) = purge_expired_in(tx, now, PURGE_BATCH_ROWS)?;
                Ok(purge)
            })
            .await
    }
}
