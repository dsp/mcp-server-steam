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
    AuthPurge, AuthStore, AuthorizationCode, CodeRedemption, DEFAULT_MAX_OAUTH_CLIENTS,
    NewAuthorizationCode, NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient,
    PendingAuthorization, REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome,
    TokenIssue, TokenKind, TokenRecord,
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
    connection
        .prepare_cached("DELETE FROM authorization_transactions WHERE steam_id = ?1")?
        .execute([steam_id_to_sql(user)])?;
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

fn is_family_blocked(connection: &Connection, family_id: &str) -> DbResult<bool> {
    Ok(connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM revoked_families WHERE family_id = ?1)")?
        .query_row([family_id], |row| row.get(0))?)
}

#[async_trait]
impl AuthStore for SqliteAuthStore {
    async fn insert_client(&self, client: NewOAuthClient) -> Result<OAuthClient> {
        let now = self.db.now();
        let max_clients = self.max_clients as i64;
        self.db
            .write("register client", move |tx| {
                let count: i64 = tx
                    .prepare_cached("SELECT COUNT(*) FROM oauth_clients")?
                    .query_row([], |row| row.get(0))?;
                let excess = count + 1 - max_clients;
                if excess > 0 {
                    // Never-used clients sort first (oldest registration
                    // first), then used ones by least recent use.
                    tx.prepare_cached(
                        "DELETE FROM oauth_clients WHERE rowid IN (
                             SELECT rowid FROM oauth_clients
                             ORDER BY last_used_at IS NOT NULL,
                                      COALESCE(last_used_at, created_at),
                                      rowid
                             LIMIT ?1)",
                    )?
                    .execute([excess])?;
                }

                let redirect_uris = serde_json::to_string(&client.redirect_uris).map_err(|_| {
                    Error::Storage("client redirect URIs could not be encoded".to_owned())
                })?;
                let inserted = tx
                    .prepare_cached(
                        "INSERT INTO oauth_clients
                             (client_id, client_name, redirect_uris, created_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (client_id) DO NOTHING",
                    )?
                    .execute(params![
                        client.client_id,
                        client.client_name,
                        redirect_uris,
                        now
                    ])?;
                if inserted == 0 {
                    return Err(duplicate("OAuth client id"));
                }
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
                query_transaction(
                    connection,
                    concat!(
                        "SELECT ",
                        transaction_columns!(),
                        " FROM authorization_transactions WHERE id = ?1 AND expires_at > ?2"
                    ),
                    params![id, now],
                )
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
                query_transaction(
                    tx,
                    concat!(
                        "UPDATE authorization_transactions SET steam_id = ?1
                         WHERE id = ?2 AND expires_at > ?3
                         RETURNING ",
                        transaction_columns!()
                    ),
                    params![steam_id_to_sql(steam_id), id, now],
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
                let mut statement = connection.prepare_cached(
                    "SELECT family_id, client_id, steam_id, scope, resource, issued_at, expires_at
                     FROM tokens
                     WHERE token_hash = ?1 AND kind = ?2 AND revoked = 0 AND used_at IS NULL
                       AND expires_at > ?3",
                )?;
                let mut rows = statement.query(params![hash.as_bytes(), kind_to_sql(kind), now])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                Ok(Some(TokenRecord {
                    kind,
                    family_id: row.get(0)?,
                    client_id: row.get(1)?,
                    steam_id: steam_id_from_sql(row.get(2)?)?,
                    scope: row.get(3)?,
                    resource: row.get(4)?,
                    issued_at: row.get(5)?,
                    expires_at: row.get(6)?,
                }))
            })
            .await
    }

    async fn rotate_refresh_token(&self, rotation: RefreshRotation) -> Result<RotationOutcome> {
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
                if presented.revoked
                    || presented.expires_at <= now
                    || presented.client_id != rotation.client_id
                {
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
                let delete = |sql: &'static str, before: UnixSeconds| -> DbResult<u64> {
                    Ok(tx.prepare_cached(sql)?.execute([before])? as u64)
                };
                let purge = AuthPurge {
                    transactions: delete(
                        "DELETE FROM authorization_transactions WHERE expires_at <= ?1",
                        now,
                    )?,
                    codes: delete(
                        "DELETE FROM authorization_codes WHERE expires_at <= ?1",
                        now,
                    )?,
                    tokens: delete("DELETE FROM tokens WHERE expires_at <= ?1", now)?,
                    nonces: delete("DELETE FROM openid_nonces WHERE expires_at <= ?1", now)?,
                };
                delete(
                    "DELETE FROM revoked_families WHERE revoked_at <= ?1",
                    now.saturating_sub_unsigned(REVOKED_FAMILY_RETENTION_SECONDS),
                )?;
                Ok(purge)
            })
            .await
    }
}
