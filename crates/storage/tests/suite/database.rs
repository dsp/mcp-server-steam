//! What only the SQLite implementation has: a file, a schema, maintenance.

use std::path::Path;
use std::sync::Arc;

use steam_mcp_core::memory::{
    Memory, MemoryFilter, NewMemory, RecommendationLogEntry, RecommendationOutcome, Sentiment,
};
use steam_mcp_core::ports::{KeyValueCache, MemoryStore};
use steam_mcp_core::testing::FixedClock;
use steam_mcp_core::{AppId, Error};
use steam_mcp_storage::{
    AuthStore, CodeRedemption, Database, DeletedUser, MemoryPurge, MemoryRetention,
    NewAuthorizationCode, NewOAuthClient, NewPendingAuthorization, NewToken, SCHEMA_VERSION,
    SecretHash, SqliteAuthStore, SqliteCache, SqliteMemoryStore, TokenIssue, TokenKind,
};
use tempfile::TempDir;

use crate::support::{
    T0, alice, bob, budget_rule, clock, everything, in_memory_db, note, taste, with_rule,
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
#[tokio::test]
async fn permissions_of_an_existing_file_are_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir();
    let path = dir.path().join("steam.db");
    drop(open(&path, &clock()).await);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");

    drop(open(&path, &clock()).await);
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o640);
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
