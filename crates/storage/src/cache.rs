//! [`KeyValueCache`] on SQLite.

use std::collections::HashMap;

use async_trait::async_trait;
use rusqlite::{Connection, params, params_from_iter};
use steam_mcp_core::Result;
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::{CacheEntry, KeyValueCache};

use crate::db::{Database, DbResult};

/// Keys per `IN (...)` list. SQLite caps the number of bound parameters in
/// one statement (999 in older builds, 32766 in current ones); staying well
/// below the smaller limit keeps this correct against any SQLite the crate
/// might be linked with.
const KEYS_PER_QUERY: usize = 500;

const UPSERT: &str = "INSERT INTO cache (namespace, key, value, stored_at, expires_at)
     VALUES (?1, ?2, ?3, ?4, ?5)
     ON CONFLICT (namespace, key) DO UPDATE SET
         value = excluded.value,
         stored_at = excluded.stored_at,
         expires_at = excluded.expires_at";

/// The shared cache of public store data, persisted in SQLite so a restart
/// does not have to refetch every store page.
#[derive(Debug, Clone)]
pub struct SqliteCache {
    db: Database,
}

impl SqliteCache {
    pub fn new(db: Database) -> Self {
        SqliteCache { db }
    }
}

fn expiry(now: UnixSeconds, ttl_seconds: u64) -> UnixSeconds {
    now.saturating_add_unsigned(ttl_seconds)
}

fn select_chunk(
    connection: &Connection,
    namespace: &str,
    keys: &[String],
    found: &mut HashMap<String, CacheEntry>,
) -> DbResult<()> {
    // Only the number of placeholders varies; every value is bound.
    let placeholders = vec!["?"; keys.len()].join(", ");
    let sql = format!(
        "SELECT key, value, stored_at, expires_at FROM cache
         WHERE namespace = ?1 AND key IN ({placeholders})"
    );
    // Not cached: the text differs per chunk size, and hundreds of shapes
    // would evict the statements of the hot paths from the cache.
    let mut statement = connection.prepare(&sql)?;
    let parameters = std::iter::once(namespace).chain(keys.iter().map(String::as_str));
    let mut rows = statement.query(params_from_iter(parameters))?;
    while let Some(row) = rows.next()? {
        found.insert(
            row.get(0)?,
            CacheEntry {
                value: row.get(1)?,
                stored_at: row.get(2)?,
                expires_at: row.get(3)?,
            },
        );
    }
    Ok(())
}

#[async_trait]
impl KeyValueCache for SqliteCache {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<CacheEntry>> {
        let namespace = namespace.to_owned();
        let key = key.to_owned();
        self.db
            .read("read cache entry", move |connection| {
                let mut statement = connection.prepare_cached(
                    "SELECT value, stored_at, expires_at FROM cache
                     WHERE namespace = ?1 AND key = ?2",
                )?;
                let mut rows = statement.query(params![namespace, key])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                Ok(Some(CacheEntry {
                    value: row.get(0)?,
                    stored_at: row.get(1)?,
                    expires_at: row.get(2)?,
                }))
            })
            .await
    }

    async fn get_many(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<Vec<(String, CacheEntry)>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_owned();
        let keys = keys.to_vec();
        self.db
            .call("read cache entries", move |connection| {
                // One read transaction, so all chunks see the same snapshot
                // even if another process writes in between.
                let tx = connection.transaction()?;
                let mut found = HashMap::with_capacity(keys.len());
                for chunk in keys.chunks(KEYS_PER_QUERY) {
                    select_chunk(&tx, &namespace, chunk, &mut found)?;
                }
                tx.commit()?;
                // Answer in the order the keys were asked for, like the
                // reference cache, so callers can rely on it.
                Ok(keys
                    .into_iter()
                    .filter_map(|key| {
                        let entry = found.get(&key).cloned()?;
                        Some((key, entry))
                    })
                    .collect())
            })
            .await
    }

    async fn put(&self, namespace: &str, key: &str, value: &str, ttl_seconds: u64) -> Result<()> {
        let namespace = namespace.to_owned();
        let key = key.to_owned();
        let value = value.to_owned();
        let now = self.db.now();
        self.db
            .write("write cache entry", move |tx| {
                tx.prepare_cached(UPSERT)?.execute(params![
                    namespace,
                    key,
                    value,
                    now,
                    expiry(now, ttl_seconds)
                ])?;
                Ok(())
            })
            .await
    }

    async fn put_many(
        &self,
        namespace: &str,
        entries: &[(String, String)],
        ttl_seconds: u64,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let namespace = namespace.to_owned();
        let entries = entries.to_vec();
        let now = self.db.now();
        self.db
            .write("write cache entries", move |tx| {
                // One transaction means one fsync for the whole batch
                // instead of one per entry.
                let mut upsert = tx.prepare_cached(UPSERT)?;
                let expires_at = expiry(now, ttl_seconds);
                for (key, value) in &entries {
                    upsert.execute(params![namespace, key, value, now, expires_at])?;
                }
                Ok(())
            })
            .await
    }

    async fn purge_expired(&self, grace_seconds: u64) -> Result<u64> {
        let cutoff = self.db.now().saturating_sub_unsigned(grace_seconds);
        self.db
            .write("purge cache", move |tx| {
                let removed = tx
                    .prepare_cached("DELETE FROM cache WHERE expires_at <= ?1")?
                    .execute([cutoff])?;
                Ok(removed as u64)
            })
            .await
    }
}
