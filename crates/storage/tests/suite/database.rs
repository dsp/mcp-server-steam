//! What only the SQLite implementation has: a file, a schema, maintenance.

use std::path::Path;
use std::sync::Arc;

use steam_mcp_core::memory::{
    Memory, MemoryFilter, MemoryPatch, NewMemory, RecommendationLogEntry, RecommendationOutcome,
    Rule, Sentiment,
};
use steam_mcp_core::ports::{KeyValueCache, MemoryStore};
use steam_mcp_core::testing::FixedClock;
use steam_mcp_core::{AppId, Error};
use steam_mcp_storage::{
    AuthPurge, AuthStore, CodeRedemption, DEFAULT_CACHE_PURGE_GRACE_SECONDS,
    DEFAULT_EXPIRED_MEMORY_GRACE_SECONDS, DEFAULT_RECOMMENDATION_LOG_RETENTION_SECONDS, Database,
    DeletedUser, MAX_CACHE_KEY_BYTES, MAX_CACHE_VALUE_BYTES, MAX_MEMORY_RULE_BYTES, MemoryPurge,
    MemoryRetention, NewAuthorizationCode, NewOAuthClient, NewPendingAuthorization, NewToken,
    PurgePolicy, PurgeReport, REVOKED_FAMILY_RETENTION_SECONDS, SCHEMA_VERSION, SecretHash,
    SqliteAuthStore, SqliteCache, SqliteMemoryStore, TokenIssue, TokenKind,
};
use tempfile::TempDir;

use crate::support::{
    T0, alice, assert_invalid_input, bob, budget_rule, clock, everything, in_memory_db, note,
    taste, with_rule,
};

fn temp_dir() -> TempDir {
    tempfile::tempdir().expect("create temporary directory")
}

async fn open(path: &Path, clock: &Arc<FixedClock>) -> Database {
    Database::open(path, clock.clone())
        .await
        .expect("open database")
}

/// Runs one pragma on a separate, plain connection to the file.
fn pragma<T: rusqlite::types::FromSql>(path: &Path, name: &str) -> T {
    rusqlite::Connection::open(path)
        .expect("open raw connection")
        .pragma_query_value(None, name, |row| row.get(0))
        .expect("read pragma")
}

fn storage_message<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
    match result {
        Err(Error::Storage(message)) => message,
        other => panic!("expected a storage error, got {other:?}"),
    }
}

fn token(
    secret: &str,
    kind: TokenKind,
    family_id: &str,
    user: steam_mcp_core::SteamId,
) -> NewToken {
    NewToken {
        hash: SecretHash::of(secret),
        kind,
        family_id: family_id.to_owned(),
        client_id: "client-1".to_owned(),
        steam_id: user,
        scope: "steam".to_owned(),
        resource: None,
        expires_at: T0 + 86_400,
    }
}

fn shown(app_id: u32, at: i64) -> RecommendationLogEntry {
    RecommendationLogEntry {
        app_id: AppId(app_id),
        at,
        outcome: RecommendationOutcome::Shown,
    }
}

#[tokio::test]
async fn a_new_database_is_created_with_its_directories_and_migrated() {
    let dir = temp_dir();
    let path = dir.path().join("data").join("nested").join("steam.db");

    let db = open(&path, &clock()).await;
    assert!(path.is_file());
    assert_eq!(db.schema_version().await.expect("version"), SCHEMA_VERSION);

    // It is usable straight away.
    let memories = SqliteMemoryStore::new(db.clone());
    memories.save(alice(), note("hello")).await.expect("save");

    assert_eq!(pragma::<String>(&path, "journal_mode"), "wal");
    assert_eq!(pragma::<u32>(&path, "user_version"), SCHEMA_VERSION);
}

#[cfg(unix)]
#[tokio::test]
async fn new_files_and_directories_are_private_to_the_owner() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };

    let dir = temp_dir();
    let path = dir.path().join("data").join("nested").join("steam.db");
    let db = open(&path, &clock()).await;
    SqliteMemoryStore::new(db.clone())
        .save(alice(), note("personal"))
        .await
        .expect("save");

    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&dir.path().join("data")), 0o700);
    assert_eq!(mode(&dir.path().join("data").join("nested")), 0o700);
    // The write-ahead log holds the same data as the main file.
    let wal = path.with_file_name("steam.db-wal");
    assert!(wal.is_file(), "a write in WAL mode creates the -wal file");
    assert_eq!(mode(&wal), 0o600);
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o7777
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

/// A database that already exists with lax permissions (created by an
/// older build, copied from a backup, or pre-created by someone else) must
/// not stay readable by other users.
#[cfg(unix)]
#[tokio::test]
async fn an_existing_database_and_its_companions_are_made_private() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    let wal = dir.path().join("steam.db-wal");
    let shm = dir.path().join("steam.db-shm");
    {
        let db = open(&path, &clock()).await;
        SqliteMemoryStore::new(db.clone())
            .save(alice(), note("personal"))
            .await
            .expect("save");
        // Copied while `db` keeps the connection open, then put back after
        // it closed: what a crash leaves behind, the log holding the row.
        std::fs::copy(&wal, dir.path().join("wal.copy")).expect("copy");
        std::fs::copy(&shm, dir.path().join("shm.copy")).expect("copy");
    }
    std::fs::copy(dir.path().join("wal.copy"), &wal).expect("restore");
    std::fs::copy(dir.path().join("shm.copy"), &shm).expect("restore");
    for file in [&path, &wal, &shm] {
        set_mode(file, 0o666);
    }

    let db = open(&path, &clock()).await;
    for file in [&path, &wal, &shm] {
        if file.exists() {
            assert_eq!(mode_of(file), 0o600, "{}", file.display());
        }
    }
    assert_eq!(mode_of(&path), 0o600);
    // The data is still there.
    let listed = SqliteMemoryStore::new(db)
        .list(alice(), &MemoryFilter::default())
        .await
        .expect("list");
    assert_eq!(listed.len(), 1);
}

/// An empty, world-writable file planted where the
/// database is going to be.
#[cfg(unix)]
#[tokio::test]
async fn a_precreated_world_writable_file_is_made_private() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    std::fs::write(&path, b"").expect("create");
    set_mode(&path, 0o666);

    drop(open(&path, &clock()).await);
    assert_eq!(mode_of(&path), 0o600);
}

#[cfg(unix)]
#[tokio::test]
async fn an_existing_data_directory_is_made_private() {
    let dir = temp_dir();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).expect("mkdir");
    set_mode(&data, 0o755);

    drop(open(&data.join("steam.db"), &clock()).await);
    assert_eq!(mode_of(&data), 0o700);
}

/// A shared directory such as `/tmp` must not be closed to its other
/// users; the database inside is private all the same.
#[cfg(unix)]
#[tokio::test]
async fn a_shared_sticky_directory_is_left_as_it_is() {
    let dir = temp_dir();
    let shared = dir.path().join("shared");
    std::fs::create_dir(&shared).expect("mkdir");
    set_mode(&shared, 0o1777);

    let path = shared.join("steam.db");
    drop(open(&path, &clock()).await);
    assert_eq!(mode_of(&shared), 0o1777);
    assert_eq!(mode_of(&path), 0o600);
}

/// A link planted at the database path would make the server write its
/// data wherever the link points.
#[cfg(unix)]
#[tokio::test]
async fn a_symbolic_link_at_the_database_path_is_refused() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");

    // Dangling: following it would create the database at the target.
    let elsewhere = dir.path().join("attacker-readable.db");
    std::os::unix::fs::symlink(&elsewhere, &path).expect("symlink");
    let message = storage_message(Database::open(&path, clock()).await);
    assert!(message.contains("symbolic link"), "{message}");
    assert!(message.contains("steam.db"), "{message}");
    assert!(
        !elsewhere.exists(),
        "the database was created at the target"
    );

    // Pointing at an existing file: it must be neither opened nor chmod-ed.
    std::fs::write(&elsewhere, b"").expect("create");
    set_mode(&elsewhere, 0o644);
    let message = storage_message(Database::open(&path, clock()).await);
    assert!(message.contains("symbolic link"), "{message}");
    assert_eq!(std::fs::read(&elsewhere).expect("read"), b"");
    assert_eq!(mode_of(&elsewhere), 0o644);

    // Without the link the same path opens.
    std::fs::remove_file(&path).expect("unlink");
    drop(open(&path, &clock()).await);
    assert!(path.is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn a_symbolic_link_at_a_companion_path_is_refused() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    let elsewhere = dir.path().join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, dir.path().join("steam.db-wal")).expect("symlink");

    let message = storage_message(Database::open(&path, clock()).await);
    assert!(message.contains("symbolic link"), "{message}");
    assert!(!elsewhere.exists());
}

/// Only the last component must be a real file: a data directory reached
/// through a link (a mounted volume, `/var` on macOS) is ordinary.
#[cfg(unix)]
#[tokio::test]
async fn a_data_directory_reached_through_a_link_still_opens() {
    let dir = temp_dir();
    let real = dir.path().join("volume");
    std::fs::create_dir(&real).expect("mkdir");
    let link = dir.path().join("data");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");

    let db = open(&link.join("nested").join("steam.db"), &clock()).await;
    SqliteMemoryStore::new(db)
        .save(alice(), note("hello"))
        .await
        .expect("save");
    assert!(real.join("nested").join("steam.db").is_file());
}

#[tokio::test]
async fn a_bare_file_name_opens_in_the_current_directory() {
    // Relative to the working directory of the test, which cargo sets to
    // the crate; the name is unique so parallel runs cannot collide.
    let name = format!("bare-name-test-{}.db", std::process::id());
    let db = Database::open(&name, clock()).await;
    let created = Path::new(&name).is_file();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{name}{suffix}"));
    }
    drop(db.expect("open"));
    assert!(created);
}

/// Two MCP hosts, or two sessions of one, start the stdio server at the
/// same moment on a data directory that does not exist yet. Every one of
/// them must come up; none may fail because another was migrating.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn simultaneous_first_starts_on_a_fresh_directory_all_succeed() {
    const STARTERS: usize = 12;
    const ROUNDS: usize = 25;
    for round in 0..ROUNDS {
        let dir = temp_dir();
        let path = dir.path().join("fresh").join("steam.db");
        let barrier = Arc::new(tokio::sync::Barrier::new(STARTERS));
        let mut starters = tokio::task::JoinSet::new();
        for starter in 0..STARTERS {
            let path = path.clone();
            let barrier = barrier.clone();
            starters.spawn(async move {
                barrier.wait().await;
                // Each starter has its own connection, like its own process.
                let db = Database::open(&path, clock())
                    .await
                    .unwrap_or_else(|error| panic!("round {round} starter {starter}: {error}"));
                let version = db.schema_version().await.expect("version");
                SqliteMemoryStore::new(db.clone())
                    .save(alice(), note(&format!("starter {starter}")))
                    .await
                    .unwrap_or_else(|error| panic!("round {round} starter {starter}: {error}"));
                (db, version)
            });
        }
        let started =
            tokio::time::timeout(std::time::Duration::from_secs(120), starters.join_all())
                .await
                .expect("the starters did not finish in time");
        assert!(
            started
                .iter()
                .all(|(_, version)| *version == SCHEMA_VERSION)
        );
        let (db, _) = &started[0];
        let saved = SqliteMemoryStore::new(db.clone())
            .list(alice(), &MemoryFilter::default())
            .await
            .expect("list");
        assert_eq!(saved.len(), STARTERS, "round {round}");
    }
}

#[tokio::test]
async fn data_survives_close_and_reopen() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    let code_hash = SecretHash::of("the-code");

    let (roguelike, weekend): (Memory, Memory) = {
        let clock = clock();
        let db = open(&path, &clock).await;
        let memories = SqliteMemoryStore::new(db.clone());
        let cache = SqliteCache::new(db.clone());
        let auth = SqliteAuthStore::new(db.clone());

        let roguelike = memories
            .save(alice(), taste("Roguelike", Sentiment::Love))
            .await
            .expect("save")
            .memory;
        clock.advance(10);
        let weekend = memories
            .save(
                alice(),
                NewMemory {
                    expires_at: Some(T0 + 5_000),
                    ..note("only on weekends — 週末だけ")
                },
            )
            .await
            .expect("save")
            .memory;
        memories
            .log_recommendations(alice(), &[shown(620, T0)])
            .await
            .expect("log");
        cache
            .put("app", "620", r#"{"name":"Portal 2"}"#, 3_600)
            .await
            .expect("put");
        auth.insert_client(NewOAuthClient {
            client_id: "client-1".to_owned(),
            client_name: Some("Claude".to_owned()),
            redirect_uris: vec!["https://claude.ai/api/mcp/auth_callback".to_owned()],
        })
        .await
        .expect("insert client");
        let issued = auth
            .insert_tokens(vec![token(
                "refresh",
                TokenKind::Refresh,
                "family-1",
                alice(),
            )])
            .await
            .expect("insert tokens");
        assert_eq!(issued, TokenIssue::Stored);
        auth.put_code(NewAuthorizationCode {
            hash: code_hash,
            family_id: "family-2".to_owned(),
            client_id: "client-1".to_owned(),
            steam_id: alice(),
            redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
            code_challenge: "challenge".to_owned(),
            scope: "steam".to_owned(),
            resource: None,
            expires_at: T0 + 600,
        })
        .await
        .expect("put code");
        assert!(matches!(
            auth.take_code(&code_hash).await.expect("take code"),
            CodeRedemption::Redeemed(_)
        ));
        assert!(
            auth.remember_nonce("nonce-1", T0 + 600)
                .await
                .expect("nonce")
        );
        (roguelike, weekend)
    };

    // Everything above is dropped: the connection is closed. A later
    // process start opens the same file.
    let clock = clock();
    clock.advance(100);
    let db = open(&path, &clock).await;
    assert_eq!(db.schema_version().await.expect("version"), SCHEMA_VERSION);
    let memories = SqliteMemoryStore::new(db.clone());
    let cache = SqliteCache::new(db.clone());
    let auth = SqliteAuthStore::new(db.clone());

    assert_eq!(
        memories.list(alice(), &everything()).await.expect("list"),
        [weekend, roguelike.clone()]
    );
    assert_eq!(
        memories
            .recommendations_since(alice(), 0)
            .await
            .expect("log"),
        [shown(620, T0)]
    );
    let cached = cache.get("app", "620").await.expect("get").expect("entry");
    assert_eq!(cached.value, r#"{"name":"Portal 2"}"#);
    assert_eq!((cached.stored_at, cached.expires_at), (T0 + 10, T0 + 3_610));
    let client = auth
        .get_client("client-1")
        .await
        .expect("get client")
        .expect("exists");
    assert_eq!(client.client_name.as_deref(), Some("Claude"));
    let refresh = auth
        .find_token(&SecretHash::of("refresh"), TokenKind::Refresh)
        .await
        .expect("find token")
        .expect("exists");
    assert_eq!(refresh.steam_id, alice());

    // Guarantees that depend on stored state hold across the restart: the
    // code stays spent, the nonce stays seen, the subject stays taken.
    assert!(matches!(
        auth.take_code(&code_hash).await.expect("take code"),
        CodeRedemption::Replayed { .. }
    ));
    assert!(
        !auth
            .remember_nonce("nonce-1", T0 + 600)
            .await
            .expect("nonce")
    );
    let replaced = memories
        .save(alice(), taste("rogue-like", Sentiment::Avoid))
        .await
        .expect("save");
    assert_eq!(replaced.replaced, Some(roguelike));
    assert_eq!(replaced.memory.created_at, T0);
}

#[tokio::test]
async fn a_database_from_a_newer_schema_is_refused_and_left_untouched() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    let newer = SCHEMA_VERSION + 1;
    {
        let db = open(&path, &clock()).await;
        SqliteMemoryStore::new(db)
            .save(alice(), note("written by the future"))
            .await
            .expect("save");
    }
    rusqlite::Connection::open(&path)
        .expect("open raw connection")
        .pragma_update(None, "user_version", newer)
        .expect("set version");

    let message = storage_message(Database::open(&path, clock()).await);
    assert!(
        message.contains(&format!("schema version {newer}")),
        "{message}"
    );
    assert!(message.contains("newer"), "{message}");

    assert_eq!(pragma::<u32>(&path, "user_version"), newer);
    let rows: i64 = rusqlite::Connection::open(&path)
        .expect("open raw connection")
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .expect("count");
    assert_eq!(rows, 1);

    // Once the version matches again the file opens as before.
    rusqlite::Connection::open(&path)
        .expect("open raw connection")
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .expect("set version");
    let db = open(&path, &clock()).await;
    let listed = SqliteMemoryStore::new(db)
        .list(alice(), &MemoryFilter::default())
        .await
        .expect("list");
    assert_eq!(listed.len(), 1);
}

#[tokio::test]
async fn refusing_a_newer_schema_does_not_even_switch_the_journal_mode() {
    let dir = temp_dir();
    let path = dir.path().join("foreign.db");
    rusqlite::Connection::open(&path)
        .expect("create raw database")
        .execute_batch("CREATE TABLE future (x); PRAGMA user_version = 999;")
        .expect("initialise");
    assert_eq!(pragma::<String>(&path, "journal_mode"), "delete");

    storage_message(Database::open(&path, clock()).await);
    assert_eq!(pragma::<String>(&path, "journal_mode"), "delete");
    assert_eq!(pragma::<u32>(&path, "user_version"), 999);
}

#[tokio::test]
async fn a_file_that_is_not_a_database_is_rejected_and_left_untouched() {
    let dir = temp_dir();
    let path = dir.path().join("notes.txt");
    let content = "These are my private notes, not a database. ".repeat(40);
    std::fs::write(&path, &content).expect("write");

    let message = storage_message(Database::open(&path, clock()).await);
    assert!(!message.contains("private notes"), "{message}");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), content);
}

#[tokio::test]
async fn an_unusable_path_is_a_storage_error() {
    let dir = temp_dir();
    let file = dir.path().join("occupied");
    std::fs::write(&file, "x").expect("write");
    // The parent "directory" is a regular file.
    let message = storage_message(Database::open(file.join("steam.db"), clock()).await);
    assert!(message.contains("occupied"), "{message}");
}

#[tokio::test]
async fn delete_user_removes_everything_of_exactly_one_user() {
    let clock = clock();
    let db = in_memory_db(&clock).await;
    let memories = SqliteMemoryStore::new(db.clone());
    let cache = SqliteCache::new(db.clone());
    let auth = SqliteAuthStore::new(db.clone());

    for (user, name) in [(alice(), "alice"), (bob(), "bob")] {
        memories.save(user, note("a note")).await.expect("save");
        memories
            .save(user, with_rule("at most 20", budget_rule(2_000)))
            .await
            .expect("save");
        memories
            .log_recommendations(user, &[shown(620, T0), shown(400, T0)])
            .await
            .expect("log");
        let issued = auth
            .insert_tokens(vec![
                token(&format!("{name}-access"), TokenKind::Access, name, user),
                token(&format!("{name}-refresh"), TokenKind::Refresh, name, user),
            ])
            .await
            .expect("insert tokens");
        assert_eq!(issued, TokenIssue::Stored);
        auth.put_transaction(NewPendingAuthorization {
            id: format!("tx-{name}"),
            client_id: "client-1".to_owned(),
            client_name: "Claude".to_owned(),
            redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
            state: None,
            code_challenge: "challenge".to_owned(),
            scope: "steam".to_owned(),
            resource: None,
            csrf_secret: "csrf".to_owned(),
            expires_at: T0 + 600,
        })
        .await
        .expect("put transaction");
        auth.set_transaction_user(&format!("tx-{name}"), user)
            .await
            .expect("set user")
            .expect("exists");
    }
    cache
        .put("app", "620", "public data", 600)
        .await
        .expect("put");

    let deleted = db.delete_user(alice()).await.expect("delete user");
    assert_eq!(
        deleted,
        DeletedUser {
            memories: 2,
            recommendations: 2,
            tokens: 2,
        }
    );

    assert!(
        memories
            .list(alice(), &everything())
            .await
            .expect("list")
            .is_empty()
    );
    assert!(
        memories
            .recommendations_since(alice(), 0)
            .await
            .expect("log")
            .is_empty()
    );
    for (secret, kind) in [
        ("alice-access", TokenKind::Access),
        ("alice-refresh", TokenKind::Refresh),
    ] {
        let found = auth
            .find_token(&SecretHash::of(secret), kind)
            .await
            .expect("find token");
        assert_eq!(found, None, "{secret}");
    }
    assert_eq!(auth.get_transaction("tx-alice").await.expect("get"), None);

    // The other user and the shared cache are exactly as they were.
    assert_eq!(
        memories
            .list(bob(), &everything())
            .await
            .expect("list")
            .len(),
        2
    );
    assert_eq!(
        memories
            .recommendations_since(bob(), 0)
            .await
            .expect("log")
            .len(),
        2
    );
    assert!(
        auth.find_token(&SecretHash::of("bob-access"), TokenKind::Access)
            .await
            .expect("find token")
            .is_some()
    );
    assert!(auth.get_transaction("tx-bob").await.expect("get").is_some());
    assert!(cache.get("app", "620").await.expect("get").is_some());

    assert_eq!(
        db.delete_user(alice()).await.expect("delete user"),
        DeletedUser::default()
    );
    // Deleting is not a ban: the user can start over.
    memories
        .save(alice(), note("back again"))
        .await
        .expect("save");
}

#[tokio::test]
async fn purge_removes_lapsed_memories_and_old_log_rows() {
    let clock = clock();
    let db = in_memory_db(&clock).await;
    let store = SqliteMemoryStore::new(db).with_retention(MemoryRetention {
        expired_memory_grace_seconds: 100,
        recommendation_log_seconds: 1_000,
    });
    let expiring = |text: &str, at| NewMemory {
        expires_at: Some(at),
        ..note(text)
    };

    store.save(alice(), note("forever")).await.expect("save");
    store
        .save(alice(), expiring("expired long ago", T0 + 10))
        .await
        .expect("save");
    store
        .save(
            bob(),
            expiring("expired exactly a grace period ago", T0 + 400),
        )
        .await
        .expect("save");
    store
        .save(alice(), expiring("expired, still in grace", T0 + 401))
        .await
        .expect("save");
    store
        .save(alice(), expiring("not expired", T0 + 9_000))
        .await
        .expect("save");
    store
        .log_recommendations(
            alice(),
            &[shown(1, T0 - 501), shown(2, T0 - 500), shown(3, T0)],
        )
        .await
        .expect("log");
    store
        .log_recommendations(bob(), &[shown(4, T0 - 10_000)])
        .await
        .expect("log");

    // Purging takes the instant it is given; the clock plays no part.
    let now = T0 + 500;
    assert_eq!(
        store.purge(now).await.expect("purge"),
        MemoryPurge {
            memories: 2,
            recommendations: 2,
        }
    );
    assert_eq!(
        store.purge(now).await.expect("purge"),
        MemoryPurge::default()
    );

    let mut remaining: Vec<String> = store
        .list(alice(), &everything())
        .await
        .expect("list")
        .into_iter()
        .map(|m| m.text)
        .collect();
    remaining.sort();
    assert_eq!(
        remaining,
        ["expired, still in grace", "forever", "not expired"]
    );
    assert!(
        store
            .list(bob(), &everything())
            .await
            .expect("list")
            .is_empty()
    );
    assert_eq!(
        store
            .recommendations_since(alice(), i64::MIN)
            .await
            .expect("log"),
        [shown(3, T0), shown(2, T0 - 500)]
    );
    assert!(
        store
            .recommendations_since(bob(), i64::MIN)
            .await
            .expect("log")
            .is_empty()
    );
}

fn transaction(id: &str, expires_at: i64) -> NewPendingAuthorization {
    NewPendingAuthorization {
        id: id.to_owned(),
        client_id: "client-1".to_owned(),
        client_name: "Claude".to_owned(),
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        state: None,
        code_challenge: "challenge".to_owned(),
        scope: "steam".to_owned(),
        resource: None,
        csrf_secret: "csrf".to_owned(),
        expires_at,
    }
}

fn code(secret: &str, expires_at: i64) -> NewAuthorizationCode {
    NewAuthorizationCode {
        hash: SecretHash::of(secret),
        family_id: format!("family-of-{secret}"),
        client_id: "client-1".to_owned(),
        steam_id: alice(),
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        code_challenge: "challenge".to_owned(),
        scope: "steam".to_owned(),
        resource: None,
        expires_at,
    }
}

fn expiring_token(secret: &str, expires_at: i64) -> NewToken {
    NewToken {
        expires_at,
        ..token(
            secret,
            TokenKind::Access,
            &format!("family-of-{secret}"),
            alice(),
        )
    }
}

fn rows(path: &Path, table: &str) -> i64 {
    rusqlite::Connection::open(path)
        .expect("open raw connection")
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count")
}

/// One call clears what has expired in every table that holds rows with a
/// lifetime, and leaves everything that is still needed.
#[tokio::test]
async fn purge_all_covers_every_table_that_holds_expiring_rows() {
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    let clock = clock();
    let db = open(&path, &clock).await;
    let memories = SqliteMemoryStore::new(db.clone());
    let cache = SqliteCache::new(db.clone());
    let auth = SqliteAuthStore::new(db.clone());

    // Each table gets one row that will be due and one that will not.
    for (name, expires_at) in [("due", T0 + 100), ("kept", T0 + 1_000_000_000)] {
        auth.put_transaction(transaction(&format!("tx-{name}"), expires_at))
            .await
            .expect("transaction");
        auth.put_code(code(&format!("code-{name}"), expires_at))
            .await
            .expect("code");
        let issued = auth
            .insert_tokens(vec![expiring_token(&format!("token-{name}"), expires_at)])
            .await
            .expect("token");
        assert_eq!(issued, TokenIssue::Stored);
        assert!(
            auth.remember_nonce(&format!("nonce-{name}"), expires_at)
                .await
                .expect("nonce")
        );
        memories
            .save(
                alice(),
                NewMemory {
                    expires_at: Some(expires_at),
                    ..note(&format!("memory {name}"))
                },
            )
            .await
            .expect("memory");
    }
    cache.put("app", "due", "{}", 100).await.expect("cache");
    cache
        .put("app", "kept", "{}", 1_000_000_000)
        .await
        .expect("cache");
    memories
        .log_recommendations(alice(), &[shown(1, T0), shown(2, T0 + 900_000_000)])
        .await
        .expect("log");
    auth.revoke_family("family-due").await.expect("revoke");

    // Nothing is due yet.
    assert_eq!(
        db.purge_all(T0 + 99).await.expect("purge"),
        PurgeReport::default()
    );

    // Past every retention period of the rows that expire at T0 + 100.
    let longest = DEFAULT_EXPIRED_MEMORY_GRACE_SECONDS
        .max(DEFAULT_RECOMMENDATION_LOG_RETENTION_SECONDS)
        .max(DEFAULT_CACHE_PURGE_GRACE_SECONDS)
        .max(REVOKED_FAMILY_RETENTION_SECONDS) as i64;
    let later = T0 + 101 + longest;
    clock.set(later);
    auth.revoke_family("family-kept").await.expect("revoke");
    let report = db.purge_all(later).await.expect("purge");
    assert_eq!(
        report,
        PurgeReport {
            auth: AuthPurge {
                transactions: 1,
                codes: 1,
                tokens: 1,
                nonces: 1,
            },
            revoked_families: 1,
            memories: MemoryPurge {
                memories: 1,
                recommendations: 1,
            },
            cache_entries: 1,
            more: false,
        }
    );
    for table in [
        "authorization_transactions",
        "authorization_codes",
        "tokens",
        "openid_nonces",
        "revoked_families",
        "memories",
        "recommendation_log",
        "cache",
    ] {
        assert_eq!(rows(&path, table), 1, "{table}");
    }
    assert_eq!(
        db.purge_all(later).await.expect("purge"),
        PurgeReport::default()
    );
}

/// A purge after a long time without one must not hold the write lock
/// while it deletes a whole table: it works in batches and says when more
/// is waiting.
#[tokio::test]
async fn purge_all_deletes_in_bounded_batches() {
    let clock = clock();
    let db = in_memory_db(&clock).await;
    let cache = SqliteCache::new(db.clone());
    let auth = SqliteAuthStore::new(db.clone());
    for n in 0..25 {
        cache
            .put("app", &n.to_string(), "{}", 10)
            .await
            .expect("put");
        assert!(
            auth.remember_nonce(&format!("nonce-{n}"), T0 + 10)
                .await
                .expect("nonce")
        );
    }
    for n in 0..7 {
        auth.put_transaction(transaction(&format!("tx-{n}"), T0 + 10))
            .await
            .expect("transaction");
    }

    let policy = PurgePolicy {
        cache_grace_seconds: 0,
        max_rows_per_table: 10,
        ..PurgePolicy::default()
    };
    let now = T0 + 10;
    let first = db.purge_all_with(now, policy).await.expect("purge");
    assert_eq!(
        (
            first.cache_entries,
            first.auth.nonces,
            first.auth.transactions
        ),
        (10, 10, 7)
    );
    assert!(first.more);
    let second = db.purge_all_with(now, policy).await.expect("purge");
    assert_eq!((second.cache_entries, second.auth.nonces), (10, 10));
    assert!(second.more);
    let third = db.purge_all_with(now, policy).await.expect("purge");
    assert_eq!((third.cache_entries, third.auth.nonces), (5, 5));
    assert!(!third.more);
    assert_eq!(
        db.purge_all_with(now, policy).await.expect("purge"),
        PurgeReport::default()
    );

    // The single-store purges are bounded in the same way by default and
    // still remove everything that is due when it fits in one batch.
    for n in 0..25 {
        assert!(
            auth.remember_nonce(&format!("again-{n}"), T0 + 20)
                .await
                .expect("nonce")
        );
    }
    assert_eq!(auth.purge_expired(T0 + 20).await.expect("purge").nonces, 25);
}

/// Expired rows are only ever removed by a purge: a year of them is gone
/// after one call, and what they blocked or served is free again.
#[tokio::test]
async fn a_year_of_expired_rows_is_removed_by_one_purge() {
    let clock = clock();
    let db = in_memory_db(&clock).await;
    let cache = SqliteCache::new(db.clone());
    let auth = SqliteAuthStore::new(db.clone());
    for n in 0..500 {
        cache
            .put("steam.app.v1", &format!("US:english:{n}"), "{}", 900)
            .await
            .expect("put");
        assert!(
            auth.remember_nonce(&format!("nonce-{n}"), T0 + 600)
                .await
                .expect("nonce")
        );
    }

    clock.advance(365 * 86_400);
    // Until someone purges, the rows are all still there.
    assert!(
        cache
            .get("steam.app.v1", "US:english:0")
            .await
            .expect("get")
            .is_some()
    );
    assert!(
        !auth
            .remember_nonce("nonce-0", T0 + 600)
            .await
            .expect("nonce")
    );

    let report = db.purge_all(T0 + 365 * 86_400).await.expect("purge");
    assert_eq!(report.cache_entries, 500);
    assert_eq!(report.auth.nonces, 500);
    assert!(!report.more);
    assert_eq!(
        cache
            .get("steam.app.v1", "US:english:0")
            .await
            .expect("get"),
        None
    );
}

/// Rows of absurd size are refused instead of stored: one bug or one
/// hostile upstream must not be able to fill the disk through a single row.
#[tokio::test]
async fn oversized_cache_entries_and_rules_are_refused() {
    let clock = clock();
    let db = in_memory_db(&clock).await;
    let cache = SqliteCache::new(db.clone());
    let memories = SqliteMemoryStore::new(db.clone());

    let long_key = "k".repeat(MAX_CACHE_KEY_BYTES + 1);
    let big_value = "v".repeat(MAX_CACHE_VALUE_BYTES + 1);
    assert_invalid_input(cache.put("app", &long_key, "{}", 60).await);
    assert_invalid_input(cache.put(&long_key, "620", "{}", 60).await);
    assert_invalid_input(cache.put("app", "620", &big_value, 60).await);
    // One bad entry refuses the whole batch.
    assert_invalid_input(
        cache
            .put_many(
                "app",
                &[
                    ("400".to_owned(), "{}".to_owned()),
                    ("620".to_owned(), big_value),
                ],
                60,
            )
            .await,
    );
    assert_invalid_input(
        cache
            .put_many("app", &[(long_key, "{}".to_owned())], 60)
            .await,
    );
    assert_eq!(cache.get("app", "400").await.expect("get"), None);
    assert_eq!(cache.get("app", "620").await.expect("get"), None);

    // The limits themselves are accepted.
    let key = "k".repeat(MAX_CACHE_KEY_BYTES);
    let value = "v".repeat(MAX_CACHE_VALUE_BYTES);
    cache.put(&key, &key, &value, 60).await.expect("put");
    assert_eq!(
        cache
            .get(&key, &key)
            .await
            .expect("get")
            .expect("stored")
            .value
            .len(),
        MAX_CACHE_VALUE_BYTES
    );

    // A rule is stored as JSON next to its text; the text has its own
    // limit in the core, the rule has one here.
    let huge = Rule::Taste {
        subject: "x".repeat(MAX_MEMORY_RULE_BYTES),
        sentiment: Sentiment::Like,
    };
    assert_invalid_input(
        memories
            .save(alice(), with_rule("likes x", huge.clone()))
            .await,
    );
    let saved = memories
        .save(alice(), taste("Puzzle", Sentiment::Like))
        .await
        .expect("save")
        .memory;
    assert_invalid_input(
        memories
            .update(
                alice(),
                &saved.id,
                MemoryPatch {
                    rule: Some(Some(huge)),
                    ..MemoryPatch::default()
                },
            )
            .await,
    );
    assert_eq!(
        memories.list(alice(), &everything()).await.expect("list"),
        [saved]
    );
}

#[tokio::test]
async fn memory_ids_are_random_lowercase_base32() {
    let clock = clock();
    let store = SqliteMemoryStore::new(in_memory_db(&clock).await);
    let mut ids = std::collections::HashSet::new();
    for i in 0..200 {
        let id = store
            .save(alice(), note(&format!("note {i}")))
            .await
            .expect("save")
            .memory
            .id
            .0;
        let random = id.strip_prefix("mem_").expect("prefix");
        // 16 symbols of 5 bits: 80 bits.
        assert_eq!(random.len(), 16, "{id}");
        assert!(
            random
                .chars()
                .all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c)),
            "{id}"
        );
        assert!(ids.insert(id));
    }
    // Replacing a memory gives it a new id rather than reusing the old one.
    let first = store
        .save(alice(), taste("Puzzle", Sentiment::Like))
        .await
        .expect("save");
    let second = store
        .save(alice(), taste("Puzzle", Sentiment::Love))
        .await
        .expect("save");
    assert_ne!(first.memory.id, second.memory.id);
}

#[tokio::test]
async fn purge_with_zero_limit_does_not_report_more() {
    let clock = clock();
    let db = in_memory_db(&clock).await;
    let report = db
        .purge_all_with(
            T0,
            steam_mcp_storage::PurgePolicy {
                max_rows_per_table: 0,
                ..steam_mcp_storage::PurgePolicy::default()
            },
        )
        .await
        .expect("purge");
    assert!(!report.more);
}

#[tokio::test]
async fn sqlite_auth_store_handles_usize_max_client_cap() {
    let clock = clock();
    let store = steam_mcp_storage::SqliteAuthStore::new(in_memory_db(&clock).await)
        .with_max_clients(usize::MAX);
    store
        .insert_client(steam_mcp_storage::NewOAuthClient {
            client_id: "unlimited-client".to_owned(),
            client_name: None,
            redirect_uris: vec!["https://client.example/cb".to_owned()],
        })
        .await
        .expect("usize::MAX cap must not wrap negative");
}
