//! Removing what has expired.
//!
//! Nothing in storage deletes lapsed rows on its own: reads simply ignore
//! them. Without this task the database of a long-running server grows for
//! ever with expired sign-in transactions, codes, tokens, cache entries and
//! old log rows. [`Maintenance::spawn`] runs the three purges at startup
//! and then once per [`INTERVAL`]; a process that does not live long (the
//! stdio transport) calls [`Maintenance::run_once`] when it starts.

use std::sync::Arc;
use std::time::Duration;

use steam_mcp_core::ports::{Clock, KeyValueCache};
use steam_mcp_storage::{AuthStore, SqliteMemoryStore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Time between two runs.
pub const INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How long an expired cache entry is kept. Expired entries are still
/// served when Steam cannot be reached, so they are worth keeping for a
/// while; after a week they are too old to be shown to anyone.
pub const CACHE_GRACE_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Everything that accumulates expired rows.
#[derive(Clone)]
pub struct Maintenance {
    /// OAuth transactions, codes, tokens and OpenID nonces.
    pub auth_store: Arc<dyn AuthStore>,
    /// Expired memories and the recommendation log.
    pub memory_store: Arc<SqliteMemoryStore>,
    /// Cached store data.
    pub cache: Arc<dyn KeyValueCache>,
    pub clock: Arc<dyn Clock>,
}

/// How many rows one run removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Purged {
    /// Sign-in transactions, codes, tokens and nonces.
    pub auth: u64,
    /// Memories past their expiry and old recommendation log rows.
    pub memories: u64,
    pub cache: u64,
    /// Purges that failed. They are logged and retried on the next run.
    pub failures: u8,
}

impl Maintenance {
    /// Runs every purge once. A purge that fails is logged and does not
    /// keep the others from running.
    pub async fn run_once(&self) -> Purged {
        let now = self.clock.now();
        let mut purged = Purged::default();
        match self.auth_store.purge_expired(now).await {
            Ok(removed) => {
                purged.auth =
                    removed.transactions + removed.codes + removed.tokens + removed.nonces;
            }
            Err(error) => {
                purged.failures += 1;
                tracing::warn!(%error, "could not purge expired sign-in data");
            }
        }
        match self.memory_store.purge(now).await {
            Ok(removed) => purged.memories = removed.memories + removed.recommendations,
            Err(error) => {
                purged.failures += 1;
                tracing::warn!(%error, "could not purge expired memories");
            }
        }
        match self.cache.purge_expired(CACHE_GRACE_SECONDS).await {
            Ok(removed) => purged.cache = removed,
            Err(error) => {
                purged.failures += 1;
                tracing::warn!(%error, "could not purge the cache");
            }
        }
        if purged.auth + purged.memories + purged.cache > 0 {
            tracing::info!(
                auth = purged.auth,
                memories = purged.memories,
                cache = purged.cache,
                "removed expired rows"
            );
        } else {
            tracing::debug!("nothing expired to remove");
        }
        purged
    }

    /// Runs now and then every `interval`, until `shutdown` is cancelled.
    pub fn spawn(self, interval: Duration, shutdown: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = self.run_once() => {}
                    () = shutdown.cancelled() => return,
                }
                tokio::select! {
                    () = tokio::time::sleep(interval) => {}
                    () = shutdown.cancelled() => return,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use steam_mcp_core::SteamId;
    use steam_mcp_core::memory::{MemoryFilter, MemorySource, NewMemory};
    use steam_mcp_core::ports::MemoryStore;
    use steam_mcp_core::testing::FixedClock;
    use steam_mcp_storage::{Database, NewPendingAuthorization, SqliteAuthStore, SqliteCache};

    use super::*;

    const T0: i64 = 1_800_000_000;

    struct Rig {
        maintenance: Maintenance,
        clock: Arc<FixedClock>,
        _dir: tempfile::TempDir,
    }

    async fn rig() -> Rig {
        let dir = tempfile::tempdir().expect("temp dir");
        let clock = Arc::new(FixedClock::new(T0));
        let database = Database::open(dir.path().join("steam.db"), clock.clone())
            .await
            .expect("database");
        Rig {
            maintenance: Maintenance {
                auth_store: Arc::new(SqliteAuthStore::new(database.clone())),
                memory_store: Arc::new(SqliteMemoryStore::new(database.clone())),
                cache: Arc::new(SqliteCache::new(database)),
                clock: clock.clone(),
            },
            clock,
            _dir: dir,
        }
    }

    fn user() -> SteamId {
        SteamId::new(76_561_197_960_287_930).expect("id")
    }

    fn transaction(id: &str, expires_at: i64) -> NewPendingAuthorization {
        NewPendingAuthorization {
            id: id.to_owned(),
            client_id: "client".to_owned(),
            client_name: "Client".to_owned(),
            redirect_uri: "https://client.example/callback".to_owned(),
            state: None,
            code_challenge: "challenge".to_owned(),
            scope: "steam".to_owned(),
            resource: None,
            csrf_secret: "hash".to_owned(),
            expires_at,
        }
    }

    /// Fills every store with one row that expires soon and one that stays.
    async fn fill(rig: &Rig) {
        let Maintenance {
            auth_store,
            memory_store,
            cache,
            ..
        } = &rig.maintenance;
        auth_store
            .put_transaction(transaction("short", T0 + 100))
            .await
            .expect("transaction");
        auth_store
            .put_transaction(transaction("long", T0 + 10_000_000))
            .await
            .expect("transaction");
        let memory = |text: &str, expires_at| NewMemory {
            text: text.to_owned(),
            rule: None,
            source: MemorySource::Conversation,
            expires_at,
        };
        memory_store
            .save(user(), memory("for now", Some(T0 + 100)))
            .await
            .expect("memory");
        memory_store
            .save(user(), memory("for ever", None))
            .await
            .expect("memory");
        cache.put("app", "short", "{}", 100).await.expect("cache");
        cache
            .put("app", "long", "{}", 100_000_000)
            .await
            .expect("cache");
    }

    #[tokio::test]
    async fn a_run_removes_expired_rows_from_every_store() {
        let rig = rig().await;
        fill(&rig).await;

        // Nothing has expired yet.
        assert_eq!(rig.maintenance.run_once().await, Purged::default());

        // Far enough ahead for the short-lived rows of every store,
        // including the grace periods of memories and cache entries.
        rig.clock.advance(5_000_000);
        let purged = rig.maintenance.run_once().await;
        assert_eq!(purged.auth, 1, "{purged:?}");
        assert_eq!(purged.memories, 1, "{purged:?}");
        assert_eq!(purged.cache, 1, "{purged:?}");
        assert_eq!(purged.failures, 0);

        // The rows are gone, the others are still there.
        let Maintenance {
            auth_store,
            memory_store,
            cache,
            ..
        } = &rig.maintenance;
        assert!(
            auth_store
                .get_transaction("short")
                .await
                .expect("get")
                .is_none()
        );
        assert!(
            auth_store
                .get_transaction("long")
                .await
                .expect("get")
                .is_some()
        );
        assert!(cache.get("app", "short").await.expect("get").is_none());
        assert!(cache.get("app", "long").await.expect("get").is_some());
        let everything = MemoryFilter {
            include_expired: true,
            ..MemoryFilter::default()
        };
        let left = memory_store.list(user(), &everything).await.expect("list");
        assert_eq!(left.len(), 1);
        assert_eq!(rig.maintenance.run_once().await, Purged::default());
    }

    #[tokio::test]
    async fn the_task_runs_at_startup_then_periodically_and_stops_on_shutdown() {
        let rig = rig().await;
        fill(&rig).await;
        rig.clock.advance(5_000_000);
        let shutdown = CancellationToken::new();
        let task = rig
            .maintenance
            .clone()
            .spawn(Duration::from_millis(20), shutdown.clone());

        // The first run happens at once, without waiting for an interval.
        let cache = rig.maintenance.cache.clone();
        wait_until(|| {
            let cache = cache.clone();
            async move { cache.get("app", "short").await.expect("get").is_none() }
        })
        .await;

        // Later runs pick up what expires while the server is running.
        cache.put("app", "later", "{}", 10).await.expect("cache");
        rig.clock.advance(CACHE_GRACE_SECONDS as i64 + 11);
        wait_until(|| {
            let cache = cache.clone();
            async move { cache.get("app", "later").await.expect("get").is_none() }
        })
        .await;

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task stops on shutdown")
            .expect("the task did not panic");
    }

    async fn wait_until<F, Fut>(condition: F)
    where
        F: Fn() -> Fut,
        Fut: Future<Output = bool>,
    {
        for _ in 0..500 {
            if condition().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition never became true");
    }
}
