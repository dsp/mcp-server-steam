//! Many tasks at once: nothing deadlocks, nothing is lost, and the
//! "exactly once" guarantees hold under a real race.
//!
//! These run on a multi-threaded runtime so that the tasks truly overlap,
//! and under a timeout so that a deadlock fails the test instead of
//! hanging it.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use steam_mcp_core::AppId;
use steam_mcp_core::memory::{
    MemoryFilter, MemoryKind, RecommendationLogEntry, RecommendationOutcome, Sentiment,
};
use steam_mcp_core::ports::{KeyValueCache, MemoryStore};
use steam_mcp_storage::{
    AuthStore, CodeRedemption, Database, InMemoryAuthStore, NewAuthorizationCode, NewToken,
    RefreshRotation, RotationOutcome, SecretHash, SqliteAuthStore, SqliteCache, SqliteMemoryStore,
    SuccessorToken, TokenIssue, TokenKind,
};
use tokio::sync::Barrier;
use tokio::task::JoinSet;

use crate::support::{T0, alice, bob, clock, in_memory_db, note, taste};

const TIMEOUT: Duration = Duration::from_secs(60);

async fn within_timeout<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(TIMEOUT, work)
        .await
        .expect("the tasks did not finish in time: deadlock?")
}

/// Runs `racers` copies of a task that all start at the same moment and
/// returns their results.
async fn race<T, F, Fut>(racers: usize, task: F) -> Vec<T>
where
    T: Send + 'static,
    F: Fn(usize) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
{
    let barrier = Arc::new(Barrier::new(racers));
    let mut tasks = JoinSet::new();
    for index in 0..racers {
        let barrier = barrier.clone();
        let work = task(index);
        tasks.spawn(async move {
            barrier.wait().await;
            work.await
        });
    }
    within_timeout(tasks.join_all()).await
}

/// Two independent connections to one file, as two server processes
/// sharing a database would have.
async fn two_connections(dir: &tempfile::TempDir) -> (Database, Database) {
    let path = dir.path().join("shared.db");
    let first = Database::open(&path, clock()).await.expect("open first");
    let second = Database::open(&path, clock()).await.expect("open second");
    (first, second)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_saves_neither_deadlock_nor_lose_writes() {
    const TASKS: usize = 8;
    const SAVES_PER_TASK: usize = 30;

    let clock = clock();
    let store = Arc::new(SqliteMemoryStore::new(in_memory_db(&clock).await));
    let users = [alice(), bob()];

    let ids = race(TASKS, |task| {
        let store = store.clone();
        let user = users[task % 2];
        async move {
            let mut ids = Vec::new();
            for i in 0..SAVES_PER_TASK {
                let saved = store
                    .save(user, note(&format!("task {task} note {i}")))
                    .await
                    .expect("save note");
                ids.push(saved.memory.id);
                // Every task also fights over one subject...
                store
                    .save(user, taste("Roguelike", Sentiment::Like))
                    .await
                    .expect("save taste");
                // ...reads while others write...
                store
                    .list(user, &MemoryFilter::default())
                    .await
                    .expect("list");
                // ...and appends to the log.
                let entry = RecommendationLogEntry {
                    app_id: AppId((task * 1_000 + i) as u32),
                    at: T0,
                    outcome: RecommendationOutcome::Shown,
                };
                store
                    .log_recommendations(user, &[entry])
                    .await
                    .expect("log");
            }
            ids
        }
    })
    .await;

    let unique: HashSet<_> = ids.iter().flatten().collect();
    assert_eq!(unique.len(), TASKS * SAVES_PER_TASK, "ids are unique");

    for user in users {
        let all = store
            .list(user, &MemoryFilter::default())
            .await
            .expect("list");
        let notes = all.iter().filter(|m| m.kind() == MemoryKind::Note).count();
        let tastes = all.iter().filter(|m| m.kind() == MemoryKind::Taste).count();
        assert_eq!(notes, TASKS / 2 * SAVES_PER_TASK, "no note was lost");
        assert_eq!(tastes, 1, "the contested subject exists exactly once");
        // Each of this user's notes is individually retrievable.
        for id in ids.iter().flatten() {
            if let Some(memory) = store.get(user, id).await.expect("get") {
                assert!(all.contains(&memory));
            }
        }
        let logged = store.recommendations_since(user, 0).await.expect("log");
        assert_eq!(
            logged.len(),
            TASKS / 2 * SAVES_PER_TASK,
            "no log row was lost"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_connections_to_one_file_do_not_lose_writes() {
    const TASKS: usize = 8;
    const SAVES_PER_TASK: usize = 25;

    let dir = tempfile::tempdir().expect("temporary directory");
    let (first, second) = two_connections(&dir).await;
    let stores = [
        Arc::new(SqliteMemoryStore::new(first.clone())),
        Arc::new(SqliteMemoryStore::new(second.clone())),
    ];
    let caches = [
        Arc::new(SqliteCache::new(first)),
        Arc::new(SqliteCache::new(second)),
    ];

    race(TASKS, |task| {
        let store = stores[task % 2].clone();
        let cache = caches[task % 2].clone();
        async move {
            for i in 0..SAVES_PER_TASK {
                // A writer on the other connection may hold the lock; the
                // busy timeout must absorb that instead of failing.
                store
                    .save(alice(), note(&format!("task {task} note {i}")))
                    .await
                    .expect("save");
                store
                    .save(alice(), taste("Roguelike", Sentiment::Like))
                    .await
                    .expect("save taste");
                cache
                    .put("app", &format!("{task}-{i}"), "value", 600)
                    .await
                    .expect("put");
            }
        }
    })
    .await;

    // Both connections see the complete result.
    for store in &stores {
        let all = store
            .list(alice(), &MemoryFilter::default())
            .await
            .expect("list");
        assert_eq!(all.len(), TASKS * SAVES_PER_TASK + 1);
    }
    let keys: Vec<String> = (0..TASKS)
        .flat_map(|task| (0..SAVES_PER_TASK).map(move |i| format!("{task}-{i}")))
        .collect();
    for cache in &caches {
        let found = cache.get_many("app", &keys).await.expect("get many");
        assert_eq!(found.len(), keys.len());
    }
}

fn code(secret: &str, family_id: &str) -> NewAuthorizationCode {
    NewAuthorizationCode {
        hash: SecretHash::of(secret),
        family_id: family_id.to_owned(),
        client_id: "client-1".to_owned(),
        steam_id: alice(),
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        code_challenge: "challenge".to_owned(),
        scope: "steam".to_owned(),
        resource: None,
        expires_at: T0 + 600,
    }
}

fn token(secret: &str, kind: TokenKind, family_id: &str) -> NewToken {
    NewToken {
        hash: SecretHash::of(secret),
        kind,
        family_id: family_id.to_owned(),
        client_id: "client-1".to_owned(),
        steam_id: alice(),
        scope: "steam".to_owned(),
        resource: None,
        expires_at: T0 + 86_400,
    }
}

const ROUNDS: usize = 25;
const RACERS: usize = 8;

/// Races code redemption, refresh rotation and nonce acceptance. `stores`
/// are handles onto the same underlying state; racers are spread over them.
async fn exactly_once_guarantees_hold(stores: Vec<Arc<dyn AuthStore>>) {
    let pick = |index: usize| stores[index % stores.len()].clone();

    for round in 0..ROUNDS {
        // One authorization code, presented by all racers at once.
        let secret = format!("code-{round}");
        let family = format!("code-family-{round}");
        stores[0]
            .put_code(code(&secret, &family))
            .await
            .expect("put code");
        let outcomes = race(RACERS, |index| {
            let store = pick(index);
            let hash = SecretHash::of(&secret);
            async move { store.take_code(&hash).await.expect("take code") }
        })
        .await;
        let redeemed = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, CodeRedemption::Redeemed(_)))
            .count();
        assert_eq!(redeemed, 1, "round {round}: {outcomes:?}");
        let replayed = CodeRedemption::Replayed {
            family_id: family.clone(),
        };
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == replayed)
                .count(),
            RACERS - 1,
            "round {round}: every loser must learn it was a replay"
        );
        // The losers revoked the family, so the winner cannot issue tokens.
        let issued = stores[0]
            .insert_tokens(vec![token(
                &format!("late-{round}"),
                TokenKind::Access,
                &family,
            )])
            .await
            .expect("insert tokens");
        assert_eq!(issued, TokenIssue::FamilyRevoked);

        // One refresh token, rotated by all racers at once.
        let family = format!("refresh-family-{round}");
        let refresh = format!("refresh-{round}");
        let issued = stores[0]
            .insert_tokens(vec![token(&refresh, TokenKind::Refresh, &family)])
            .await
            .expect("insert tokens");
        assert_eq!(issued, TokenIssue::Stored);
        let outcomes = race(RACERS, |index| {
            let store = pick(index);
            let request = RefreshRotation {
                presented: SecretHash::of(&refresh),
                client_id: "client-1".to_owned(),
                access: SuccessorToken {
                    hash: SecretHash::of(format!("access-{round}-{index}")),
                    expires_at: T0 + 3_600,
                },
                refresh: SuccessorToken {
                    hash: SecretHash::of(format!("refresh-{round}-{index}")),
                    expires_at: T0 + 86_400,
                },
            };
            async move { store.rotate_refresh_token(request).await.expect("rotate") }
        })
        .await;
        let rotated = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, RotationOutcome::Rotated { .. }))
            .count();
        assert_eq!(rotated, 1, "round {round}: {outcomes:?}");
        let reused = RotationOutcome::Reused {
            family_id: family.clone(),
        };
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == reused)
                .count(),
            RACERS - 1,
            "round {round}"
        );
        // Reuse was detected, so not even the winner's successors survive.
        for index in 0..RACERS {
            for (name, kind) in [
                ("access", TokenKind::Access),
                ("refresh", TokenKind::Refresh),
            ] {
                let hash = SecretHash::of(format!("{name}-{round}-{index}"));
                let found = stores[0].find_token(&hash, kind).await.expect("find token");
                assert_eq!(found, None, "round {round}, racer {index}, {name}");
            }
        }

        // One login nonce, replayed by all racers at once.
        let nonce = format!("nonce-{round}");
        let outcomes = race(RACERS, |index| {
            let store = pick(index);
            let nonce = nonce.clone();
            async move {
                store
                    .remember_nonce(&nonce, T0 + 300)
                    .await
                    .expect("remember nonce")
            }
        })
        .await;
        let accepted = outcomes.iter().filter(|accepted| **accepted).count();
        assert_eq!(accepted, 1, "round {round}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_exactly_once_guarantees_hold_under_concurrency() {
    let clock = clock();
    let store = SqliteAuthStore::new(in_memory_db(&clock).await);
    exactly_once_guarantees_hold(vec![Arc::new(store)]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_exactly_once_guarantees_hold_across_two_connections() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let (first, second) = two_connections(&dir).await;
    exactly_once_guarantees_hold(vec![
        Arc::new(SqliteAuthStore::new(first)),
        Arc::new(SqliteAuthStore::new(second)),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_memory_exactly_once_guarantees_hold_under_concurrency() {
    let store = InMemoryAuthStore::new(clock());
    exactly_once_guarantees_hold(vec![Arc::new(store)]).await;
}
