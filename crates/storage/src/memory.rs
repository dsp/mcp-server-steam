//! [`MemoryStore`] on SQLite.
//!
//! The behaviour is defined by `steam_mcp_core::testing::InMemoryMemoryStore`;
//! the contract tests in `tests/suite/memory_contract.rs` run every scenario
//! against both stores, and `tests/suite/memory_differential.rs` replays a
//! long random history on both, so they cannot drift apart.
//!
//! # Replacing and shadowing
//!
//! Memories "on the same subject" share a key: the rule's dedup key, or
//! for a note its text compared without regard to ASCII case. Saving one:
//!
//! - A lasting memory (no expiry) replaces every older memory with its
//!   key, lasting or temporary.
//! - A temporary memory never replaces a lasting one, nor a temporary one
//!   that expires later. It is stored next to them and, being newer, takes
//!   precedence while it is live; when it expires the older one counts
//!   again. It does replace temporary memories that expire no later than
//!   it does, since those could never surface again.
//!
//! So "not in the mood for roguelikes today" cannot erase "I love
//! roguelikes". At most one lasting memory exists per key (a unique index
//! holds that), and `SavedMemory::replaced` only ever names a memory that
//! was really removed: the lasting one if there was one, otherwise the
//! temporary one that would have counted longest.

use async_trait::async_trait;
use rusqlite::{Connection, Params, Row, params};
use steam_mcp_core::memory::{
    MAX_MEMORIES_PER_USER, Memory, MemoryFilter, MemoryId, MemoryPatch, MemorySource, NewMemory,
    RecommendationLogEntry, RecommendationOutcome, Rule, SavedMemory, validate_text,
};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::MemoryStore;
use steam_mcp_core::{AppId, Error, Result, SteamId};

use crate::db::{Database, DbError, DbResult, corrupt, steam_id_to_sql};
use crate::id::new_memory_id;

const DAY_SECONDS: u64 = 24 * 60 * 60;

/// How long a memory stays stored after it expired, by default.
pub const DEFAULT_EXPIRED_MEMORY_GRACE_SECONDS: u64 = 30 * DAY_SECONDS;

/// How long a recommendation-log row is kept, by default: 200 days.
///
/// The advisor looks 180 days back to avoid repeating a suggestion the
/// user dismissed; older rows serve no purpose, and a record of what
/// somebody was shown should not be kept without one. The margin covers
/// the interval between purges.
pub const DEFAULT_RECOMMENDATION_LOG_RETENTION_SECONDS: u64 = 200 * DAY_SECONDS;

/// Largest rule, as stored JSON, that a memory may carry. Rules are small
/// structures; core validates their fields, and this bound keeps a caller
/// that skipped validation from storing an arbitrarily large row.
pub const MAX_MEMORY_RULE_BYTES: usize = 2_048;

/// A random 80-bit id colliding once is already beyond belief; a few more
/// attempts turn "practically never" into a bound on the loop.
const ID_ATTEMPTS: usize = 4;

/// The columns of [`Stored`], in the order [`stored_from_row`] reads them.
macro_rules! memory_columns {
    () => {
        "seq, id, text, rule, source, created_at, updated_at, expires_at"
    };
}

/// How long [`SqliteMemoryStore::purge`] keeps rows that are no longer in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryRetention {
    /// How long a memory stays stored after its `expires_at`. During this
    /// time it no longer steers advice but can still be listed with
    /// `include_expired`, so the user can see what lapsed and renew it.
    pub expired_memory_grace_seconds: u64,
    /// How far back the recommendation log reaches. Older rows no longer
    /// keep a game from being suggested again.
    pub recommendation_log_seconds: u64,
}

impl Default for MemoryRetention {
    fn default() -> Self {
        MemoryRetention {
            expired_memory_grace_seconds: DEFAULT_EXPIRED_MEMORY_GRACE_SECONDS,
            recommendation_log_seconds: DEFAULT_RECOMMENDATION_LOG_RETENTION_SECONDS,
        }
    }
}

/// What [`SqliteMemoryStore::purge`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryPurge {
    pub memories: u64,
    pub recommendations: u64,
}

/// User memories and the recommendation log, persisted in SQLite.
///
/// Every statement behind the [`MemoryStore`] port filters on the user's
/// Steam id, including lookups by memory id: an id that belongs to someone
/// else behaves exactly like an id that does not exist. Only
/// [`purge`](Self::purge), which is maintenance and not reachable from a
/// user's request, works across users.
#[derive(Debug, Clone)]
pub struct SqliteMemoryStore {
    db: Database,
    retention: MemoryRetention,
}

impl SqliteMemoryStore {
    pub fn new(db: Database) -> Self {
        SqliteMemoryStore {
            db,
            retention: MemoryRetention::default(),
        }
    }

    /// Overrides how long [`purge`](Self::purge) keeps lapsed rows.
    pub fn with_retention(mut self, retention: MemoryRetention) -> Self {
        self.retention = retention;
        self
    }

    /// Deletes, for all users, memories whose expiry lies further back than
    /// the grace period and recommendation-log rows older than the
    /// retention window. Meant to be called periodically with the current
    /// time (see also [`Database::purge_all`], which covers every table).
    /// Both deletions go through an index and remove at most
    /// [`PURGE_BATCH_ROWS`](crate::PURGE_BATCH_ROWS) rows per call.
    pub async fn purge(&self, now: UnixSeconds) -> Result<MemoryPurge> {
        let retention = self.retention;
        self.db
            .write("purge memories", move |tx| {
                purge_in(tx, now, retention, crate::auth::PURGE_BATCH_ROWS)
            })
            .await
    }
}

/// What [`SqliteMemoryStore::purge`] does, shared with
/// [`Database::purge_all`].
pub(crate) fn purge_in(
    connection: &Connection,
    now: UnixSeconds,
    retention: MemoryRetention,
    limit: usize,
) -> DbResult<MemoryPurge> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let memories_before = now.saturating_sub_unsigned(retention.expired_memory_grace_seconds);
    let log_before = now.saturating_sub_unsigned(retention.recommendation_log_seconds);
    let memories = connection
        .prepare_cached(PURGE_MEMORIES)?
        .execute(params![memories_before, limit])?;
    let recommendations = connection
        .prepare_cached(PURGE_RECOMMENDATIONS)?
        .execute(params![log_before, limit])?;
    Ok(MemoryPurge {
        memories: memories as u64,
        recommendations: recommendations as u64,
    })
}

// Cutoff as ?1, row limit as ?2; both find their rows through an index,
// which a test checks on the query plan.
const PURGE_MEMORIES: &str = "DELETE FROM memories WHERE seq IN (
     SELECT seq FROM memories WHERE expires_at IS NOT NULL AND expires_at <= ?1 LIMIT ?2)";
const PURGE_RECOMMENDATIONS: &str = "DELETE FROM recommendation_log WHERE seq IN (
     SELECT seq FROM recommendation_log WHERE at < ?1 LIMIT ?2)";

#[cfg(test)]
pub(crate) const PURGE_STATEMENTS: &[&str] = &[PURGE_MEMORIES, PURGE_RECOMMENDATIONS];

/// A memory together with its insertion sequence number, which addresses
/// the row in follow-up statements of the same transaction.
struct Stored {
    seq: i64,
    memory: Memory,
}

fn stored_from_row(row: &Row<'_>) -> DbResult<Stored> {
    let rule = match row.get::<_, Option<String>>(3)? {
        Some(json) => {
            Some(serde_json::from_str::<Rule>(&json).map_err(|_| corrupt("memory rule"))?)
        }
        None => None,
    };
    Ok(Stored {
        seq: row.get(0)?,
        memory: Memory {
            id: MemoryId(row.get(1)?),
            text: row.get(2)?,
            rule,
            source: source_from_sql(&row.get::<_, String>(4)?)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
            expires_at: row.get(7)?,
        },
    })
}

fn query_optional(
    connection: &Connection,
    sql: &'static str,
    params: impl Params,
) -> DbResult<Option<Stored>> {
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query(params)?;
    rows.next()?.map(stored_from_row).transpose()
}

fn query_all(
    connection: &Connection,
    sql: &'static str,
    params: impl Params,
) -> DbResult<Vec<Stored>> {
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query(params)?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        found.push(stored_from_row(row)?);
    }
    Ok(found)
}

fn rule_to_sql(rule: Option<&Rule>) -> DbResult<Option<String>> {
    let json = rule.map(serde_json::to_string).transpose().map_err(|_| {
        DbError::Domain(Error::Storage("a memory rule could not be encoded".into()))
    })?;
    if json
        .as_ref()
        .is_some_and(|json| json.len() > MAX_MEMORY_RULE_BYTES)
    {
        return Err(Error::InvalidInput(format!(
            "the memory's rule is larger than {MAX_MEMORY_RULE_BYTES} bytes"
        ))
        .into());
    }
    Ok(json)
}

// The enum names are spelled out instead of going through serde so that a
// rename in the wire format cannot silently change what is on disk, and so
// that a new variant fails to compile here until it has a stored form.

fn source_to_sql(source: MemorySource) -> &'static str {
    match source {
        MemorySource::Conversation => "conversation",
        MemorySource::Ui => "ui",
        MemorySource::Import => "import",
    }
}

fn source_from_sql(raw: &str) -> DbResult<MemorySource> {
    match raw {
        "conversation" => Ok(MemorySource::Conversation),
        "ui" => Ok(MemorySource::Ui),
        "import" => Ok(MemorySource::Import),
        _ => Err(corrupt("memory source")),
    }
}

fn outcome_to_sql(outcome: RecommendationOutcome) -> &'static str {
    match outcome {
        RecommendationOutcome::Shown => "shown",
        RecommendationOutcome::Dismissed => "dismissed",
        RecommendationOutcome::Accepted => "accepted",
    }
}

fn outcome_from_sql(raw: &str) -> DbResult<RecommendationOutcome> {
    match raw {
        "shown" => Ok(RecommendationOutcome::Shown),
        "dismissed" => Ok(RecommendationOutcome::Dismissed),
        "accepted" => Ok(RecommendationOutcome::Accepted),
        _ => Err(corrupt("recommendation outcome")),
    }
}

/// Deletes all memories and the recommendation log of one user and
/// returns how many rows of each were removed. Shared with
/// [`Database::delete_user`], which runs it in a larger transaction.
pub(crate) fn delete_all_in(connection: &Connection, user: SteamId) -> DbResult<(u64, u64)> {
    let recommendations = connection
        .prepare_cached("DELETE FROM recommendation_log WHERE steam_id = ?1")?
        .execute([steam_id_to_sql(user)])?;
    let memories = connection
        .prepare_cached("DELETE FROM memories WHERE steam_id = ?1")?
        .execute([steam_id_to_sql(user)])?;
    Ok((memories as u64, recommendations as u64))
}

#[async_trait]
impl MemoryStore for SqliteMemoryStore {
    async fn list(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        let now = self.db.now();
        let include_expired = filter.include_expired;
        let kind = filter.kind;
        let needle = filter.query.as_ref().map(|q| q.to_lowercase());
        self.db
            .read("list memories", move |connection| {
                let mut statement = connection.prepare_cached(concat!(
                    "SELECT ",
                    memory_columns!(),
                    " FROM memories
                     WHERE steam_id = ?1 AND (?2 OR expires_at IS NULL OR expires_at > ?3)
                     ORDER BY updated_at DESC, seq DESC"
                ))?;
                let mut rows =
                    statement.query(params![steam_id_to_sql(user), include_expired, now])?;
                let mut memories = Vec::new();
                while let Some(row) = rows.next()? {
                    let memory = stored_from_row(row)?.memory;
                    // Kind and text are matched here rather than in SQL.
                    // The kind is derived from the rule JSON, and SQLite's
                    // LIKE and lower() fold ASCII only and treat `%` and `_`
                    // as wildcards, while the contract is a literal,
                    // Unicode-aware substring match. A user has at most
                    // MAX_MEMORIES_PER_USER rows, so this costs nothing.
                    let kind_matches = kind.is_none_or(|k| memory.kind() == k);
                    let text_matches = needle
                        .as_ref()
                        .is_none_or(|needle| memory.text.to_lowercase().contains(needle));
                    if kind_matches && text_matches {
                        memories.push(memory);
                    }
                }
                Ok(memories)
            })
            .await
    }

    async fn get(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        let id = id.0.clone();
        self.db
            .read("get memory", move |connection| {
                let stored = query_optional(
                    connection,
                    concat!(
                        "SELECT ",
                        memory_columns!(),
                        " FROM memories WHERE steam_id = ?1 AND id = ?2"
                    ),
                    params![steam_id_to_sql(user), id],
                )?;
                Ok(stored.map(|s| s.memory))
            })
            .await
    }

    async fn save(&self, user: SteamId, new: NewMemory) -> Result<SavedMemory> {
        let text = validate_text(&new.text)?;
        let now = self.db.now();
        self.db
            .write("save memory", move |tx| {
                let dedup_key = new.rule.as_ref().map(Rule::dedup_key);
                let rule_json = rule_to_sql(new.rule.as_ref())?;
                // Every memory on the same subject, oldest first.
                let same_subject = match &dedup_key {
                    Some(key) => query_all(
                        tx,
                        concat!(
                            "SELECT ",
                            memory_columns!(),
                            " FROM memories WHERE steam_id = ?1 AND dedup_key = ?2 ORDER BY seq"
                        ),
                        params![steam_id_to_sql(user), key],
                    )?,
                    // Notes have no key; the same sentence is the same
                    // subject. NOCASE folds exactly the ASCII letters, like
                    // the reference store does.
                    None => query_all(
                        tx,
                        concat!(
                            "SELECT ",
                            memory_columns!(),
                            " FROM memories
                             WHERE steam_id = ?1 AND rule IS NULL AND text = ?2 COLLATE NOCASE
                             ORDER BY seq"
                        ),
                        params![steam_id_to_sql(user), text],
                    )?,
                };
                // A lasting memory supersedes all of them. A temporary one
                // supersedes only temporary ones that expire no later than
                // it does; the rest stay and count again once it expired.
                let superseded: Vec<Stored> = same_subject
                    .into_iter()
                    .filter(|old| match new.expires_at {
                        None => true,
                        Some(expires_at) => old
                            .memory
                            .expires_at
                            .is_some_and(|old_expiry| old_expiry <= expires_at),
                    })
                    .collect();
                for old in &superseded {
                    tx.prepare_cached("DELETE FROM memories WHERE seq = ?1 AND steam_id = ?2")?
                        .execute(params![old.seq, steam_id_to_sql(user)])?;
                }
                // Reported as replaced: the lasting one if there was one,
                // otherwise the temporary one that would have counted
                // longest (the later save among equals).
                let replaced = superseded
                    .into_iter()
                    .max_by_key(|old| (old.memory.expires_at.is_none(), old.memory.expires_at))
                    .map(|old| old.memory);

                if replaced.is_none() {
                    // Only memories that still count are held against the
                    // limit: lapsed ones are invisible to the user, who
                    // could not make room by forgetting them.
                    let (total, live): (i64, i64) = tx
                        .prepare_cached(
                            "SELECT COUNT(*),
                                    COALESCE(SUM(expires_at IS NULL OR expires_at > ?2), 0)
                             FROM memories WHERE steam_id = ?1",
                        )?
                        .query_row(params![steam_id_to_sql(user), now], |row| {
                            Ok((row.get(0)?, row.get(1)?))
                        })?;
                    if live >= MAX_MEMORIES_PER_USER as i64 {
                        return Err(Error::InvalidInput(format!(
                            "memory limit of {MAX_MEMORIES_PER_USER} reached; forget some first"
                        ))
                        .into());
                    }
                    // The rows of one user never exceed the limit either:
                    // when lapsed memories fill it, they go now instead of
                    // waiting for the purge.
                    if total >= MAX_MEMORIES_PER_USER as i64 {
                        tx.prepare_cached(
                            "DELETE FROM memories
                             WHERE steam_id = ?1 AND expires_at IS NOT NULL AND expires_at <= ?2",
                        )?
                        .execute(params![steam_id_to_sql(user), now])?;
                    }
                }

                let created_at = replaced.as_ref().map_or(now, |old| old.created_at);
                let mut insert = tx.prepare_cached(
                    "INSERT INTO memories
                         (id, steam_id, text, rule, dedup_key, source, created_at, updated_at,
                          expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT (id) DO NOTHING",
                )?;
                for _ in 0..ID_ATTEMPTS {
                    let id = new_memory_id()?;
                    let inserted = insert.execute(params![
                        id.0,
                        steam_id_to_sql(user),
                        text,
                        rule_json,
                        dedup_key,
                        source_to_sql(new.source),
                        created_at,
                        now,
                        new.expires_at,
                    ])?;
                    if inserted == 1 {
                        return Ok(SavedMemory {
                            memory: Memory {
                                id,
                                text,
                                rule: new.rule,
                                source: new.source,
                                created_at,
                                updated_at: now,
                                expires_at: new.expires_at,
                            },
                            replaced,
                        });
                    }
                }
                Err(Error::Storage("could not allocate a unique memory id".to_owned()).into())
            })
            .await
    }

    async fn update(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>> {
        let id = id.0.clone();
        let now = self.db.now();
        self.db
            .write("update memory", move |tx| {
                let Some(Stored { seq, mut memory }) = query_optional(
                    tx,
                    concat!(
                        "SELECT ",
                        memory_columns!(),
                        " FROM memories WHERE steam_id = ?1 AND id = ?2"
                    ),
                    params![steam_id_to_sql(user), id],
                )?
                else {
                    return Ok(None);
                };

                if let Some(text) = patch.text {
                    memory.text = validate_text(&text)?;
                }
                if let Some(rule) = patch.rule {
                    memory.rule = rule;
                }
                if let Some(expires_at) = patch.expires_at {
                    memory.expires_at = expires_at;
                }
                memory.updated_at = now;

                let dedup_key = memory.rule.as_ref().map(Rule::dedup_key);
                let rule_json = rule_to_sql(memory.rule.as_ref())?;
                if let Some(key) = dedup_key.as_ref().filter(|_| memory.expires_at.is_none()) {
                    // Unlike `save`, an update never replaces: silently
                    // deleting a different memory as a side effect of
                    // editing this one would surprise the user. Only one
                    // lasting memory may exist per subject (temporary ones
                    // may sit next to it). The unique index would reject
                    // the write too; asking first turns that into an
                    // actionable error.
                    let clash: bool = tx
                        .prepare_cached(
                            "SELECT EXISTS (
                                 SELECT 1 FROM memories
                                 WHERE steam_id = ?1 AND dedup_key = ?2 AND seq <> ?3
                                   AND expires_at IS NULL)",
                        )?
                        .query_row(params![steam_id_to_sql(user), key, seq], |row| row.get(0))?;
                    if clash {
                        return Err(Error::InvalidInput(
                            "another memory already covers this subject; update or forget that one"
                                .into(),
                        )
                        .into());
                    }
                }

                tx.prepare_cached(
                    "UPDATE memories
                     SET text = ?1, rule = ?2, dedup_key = ?3, updated_at = ?4, expires_at = ?5
                     WHERE seq = ?6 AND steam_id = ?7",
                )?
                .execute(params![
                    memory.text,
                    rule_json,
                    dedup_key,
                    memory.updated_at,
                    memory.expires_at,
                    seq,
                    steam_id_to_sql(user),
                ])?;
                Ok(Some(memory))
            })
            .await
    }

    async fn delete(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        let id = id.0.clone();
        self.db
            .write("delete memory", move |tx| {
                let deleted = query_optional(
                    tx,
                    concat!(
                        "DELETE FROM memories WHERE steam_id = ?1 AND id = ?2 RETURNING ",
                        memory_columns!()
                    ),
                    params![steam_id_to_sql(user), id],
                )?;
                Ok(deleted.map(|s| s.memory))
            })
            .await
    }

    async fn delete_all(&self, user: SteamId) -> Result<u64> {
        self.db
            .write("delete all memories", move |tx| {
                let (memories, _recommendations) = delete_all_in(tx, user)?;
                Ok(memories)
            })
            .await
    }

    async fn log_recommendations(
        &self,
        user: SteamId,
        entries: &[RecommendationLogEntry],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let entries = entries.to_vec();
        self.db
            .write("log recommendations", move |tx| {
                let mut insert = tx.prepare_cached(
                    "INSERT INTO recommendation_log (steam_id, app_id, at, outcome)
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                for entry in &entries {
                    insert.execute(params![
                        steam_id_to_sql(user),
                        entry.app_id.0,
                        entry.at,
                        outcome_to_sql(entry.outcome),
                    ])?;
                }
                Ok(())
            })
            .await
    }

    async fn recommendations_since(
        &self,
        user: SteamId,
        since: UnixSeconds,
    ) -> Result<Vec<RecommendationLogEntry>> {
        self.db
            .read("read recommendation log", move |connection| {
                // Entries of the same second come back in the order they
                // were logged, matching the reference store's stable sort.
                let mut statement = connection.prepare_cached(
                    "SELECT app_id, at, outcome FROM recommendation_log
                     WHERE steam_id = ?1 AND at >= ?2
                     ORDER BY at DESC, seq ASC",
                )?;
                let mut rows = statement.query(params![steam_id_to_sql(user), since])?;
                let mut entries = Vec::new();
                while let Some(row) = rows.next()? {
                    entries.push(RecommendationLogEntry {
                        app_id: AppId(row.get(0)?),
                        at: row.get(1)?,
                        outcome: outcome_from_sql(&row.get::<_, String>(2)?)?,
                    });
                }
                Ok(entries)
            })
            .await
    }
}
