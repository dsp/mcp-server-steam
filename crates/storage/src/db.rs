//! The SQLite connection: how it is opened, configured, migrated and shared.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;
use steam_mcp_core::{Error, Result, SteamId};

/// Schema migrations in order; entry `i` upgrades version `i` to `i + 1`.
///
/// Forward-only: a released entry is never edited, a schema change is a
/// new entry. Otherwise two installations at the "same" version could
/// differ.
const MIGRATIONS: &[&str] = &[include_str!("migrations/0001_initial.sql")];

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// How long a statement waits for another process holding the write lock
/// before it gives up. The stdio and the HTTP server may share one file,
/// and every transaction here is a handful of point writes, so real waits
/// are milliseconds; the limit only bounds a pathological stall.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The stores use about fifty distinct statements. Keeping all of them
/// prepared avoids re-parsing SQL on the hot paths.
const STATEMENT_CACHE_CAPACITY: usize = 96;

/// A failure inside a blocking database closure.
///
/// Closures return this instead of [`Error`] so that `?` works on rusqlite
/// calls, while the translation into a user-visible error happens in one
/// place ([`storage_error`]) that never forwards SQLite's own text.
#[derive(Debug)]
pub(crate) enum DbError {
    Sqlite(rusqlite::Error),
    Domain(Error),
}

impl From<rusqlite::Error> for DbError {
    fn from(error: rusqlite::Error) -> Self {
        DbError::Sqlite(error)
    }
}

impl From<Error> for DbError {
    fn from(error: Error) -> Self {
        DbError::Domain(error)
    }
}

pub(crate) type DbResult<T> = std::result::Result<T, DbError>;

/// Shorthand for a stored value that this build cannot interpret.
pub(crate) fn corrupt(what: &'static str) -> DbError {
    DbError::Domain(Error::Storage(format!("stored {what} is not readable")))
}

/// A steamid64 as SQLite stores it. SQLite integers are signed 64-bit;
/// [`SteamId`] only admits individual account ids, which all lie far below
/// `i64::MAX`, so the conversion cannot change the value.
pub(crate) fn steam_id_to_sql(id: SteamId) -> i64 {
    id.as_u64() as i64
}

/// Reads a steamid64 column, rejecting values that are not account ids so
/// a damaged row cannot impersonate a user.
pub(crate) fn steam_id_from_sql(raw: i64) -> DbResult<SteamId> {
    u64::try_from(raw)
        .ok()
        .and_then(SteamId::new)
        .ok_or_else(|| corrupt("Steam id"))
}

/// Turns a rusqlite error into the error handed to callers.
///
/// Only the error class and SQLite's numeric code are kept. rusqlite's
/// `Display` can include the statement text and SQLite's message, and
/// although every statement in this crate binds its values, an error
/// message is the wrong place to rely on that: tool errors are shown to
/// the model and end up in logs.
fn storage_error(operation: &str, error: &rusqlite::Error) -> Error {
    let detail = match error {
        rusqlite::Error::SqliteFailure(failure, _) => {
            format!("{:?} (sqlite code {})", failure.code, failure.extended_code)
        }
        rusqlite::Error::SqlInputError { error: failure, .. } => {
            format!("{:?} (sqlite code {})", failure.code, failure.extended_code)
        }
        rusqlite::Error::QueryReturnedNoRows => "a row that must exist is missing".to_owned(),
        rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::Utf8Error(..) => "a stored value has an unexpected type".to_owned(),
        rusqlite::Error::ToSqlConversionFailure(..) => "a value does not fit its column".to_owned(),
        _ => "unexpected database error".to_owned(),
    };
    tracing::warn!(operation, detail, "sqlite operation failed");
    Error::Storage(format!("{operation} failed: {detail}"))
}

fn into_error(operation: &str, error: DbError) -> Error {
    match error {
        DbError::Sqlite(error) => storage_error(operation, &error),
        DbError::Domain(error) => error,
    }
}

struct Shared {
    connection: Mutex<Connection>,
    clock: Arc<dyn Clock>,
}

/// What [`Database::delete_user`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeletedUser {
    pub memories: u64,
    pub recommendations: u64,
    pub tokens: u64,
}

/// A handle to one SQLite database, cheap to clone and shared by all stores.
///
/// # Concurrency
///
/// There is exactly one connection, behind a mutex, and every operation
/// runs on tokio's blocking pool while it holds the lock. That is a
/// deliberate choice over a connection pool:
///
/// - SQLite allows a single writer at a time anyway, so a pool would only
///   add parallel readers. The queries here are indexed point lookups and
///   per-user scans of at most a few hundred rows; they finish in
///   microseconds and do not benefit.
/// - Serializing everything makes read-modify-write sequences (replace a
///   memory by dedup key, redeem a code, rotate a refresh token) atomic
///   within the process without any retry logic. They still run in
///   `BEGIN IMMEDIATE` transactions so they are atomic across processes and
///   crashes too.
/// - An in-memory database exists per connection, so tests need the single
///   connection regardless.
///
/// SQLite calls block on file I/O and on the busy handler, so they must not
/// run on an async worker thread; `spawn_blocking` moves them off. A
/// dropped future does not abort its closure: once started, an operation
/// runs to its commit or rollback.
#[derive(Clone)]
pub struct Database {
    shared: Arc<Shared>,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database").finish_non_exhaustive()
    }
}

impl Database {
    /// Opens the database file at `path`, creating and migrating it as needed.
    ///
    /// A missing parent directory is created. On unix a new file is created
    /// with mode `0600` and a new directory with `0700`, because the file
    /// holds personal preferences and token hashes; SQLite gives its `-wal`
    /// and `-shm` companions the same mode as the main file. Permissions of
    /// an existing file are left alone.
    ///
    /// Fails with [`Error::Storage`] when the file was written by a newer
    /// schema version than [`SCHEMA_VERSION`]: an older build cannot know
    /// what the newer one relies on, so it must not write to it.
    pub async fn open(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Database> {
        let path = path.as_ref().to_path_buf();
        let connection = run_blocking(move || open_file(&path)).await?;
        Ok(Database::from_connection(connection, clock))
    }

    /// Opens a private in-memory database that is lost when the last clone
    /// of the handle is dropped. Meant for tests.
    pub async fn open_in_memory(clock: Arc<dyn Clock>) -> Result<Database> {
        let connection = run_blocking(|| {
            let mut connection = Connection::open_in_memory()
                .map_err(|e| storage_error("open in-memory database", &e))?;
            prepare(&mut connection, MIGRATIONS)
                .map_err(|e| into_error("prepare in-memory database", e))?;
            Ok(connection)
        })
        .await?;
        Ok(Database::from_connection(connection, clock))
    }

    fn from_connection(connection: Connection, clock: Arc<dyn Clock>) -> Database {
        Database {
            shared: Arc::new(Shared {
                connection: Mutex::new(connection),
                clock,
            }),
        }
    }

    /// The schema version stored in the database.
    pub async fn schema_version(&self) -> Result<u32> {
        self.read("read schema version", |connection| {
            Ok(read_user_version(connection)?)
        })
        .await
    }

    /// Removes everything stored about one user in a single transaction:
    /// memories, the recommendation log, and every token, authorization
    /// code and pending authorization issued to them. This is the "delete
    /// my data" operation; either all of it happens or none.
    ///
    /// The shared cache is untouched because it only holds public store data.
    pub async fn delete_user(&self, user: SteamId) -> Result<DeletedUser> {
        let now = self.now();
        self.write("delete user data", move |tx| {
            let (memories, recommendations) = crate::memory::delete_all_in(tx, user)?;
            let tokens = crate::auth::sqlite::delete_user_in(tx, user, now)?;
            Ok(DeletedUser {
                memories,
                recommendations,
                tokens,
            })
        })
        .await
    }

    /// The injected clock's current time. Stores read it before entering
    /// the blocking closure, so one operation sees one instant.
    pub(crate) fn now(&self) -> UnixSeconds {
        self.shared.clock.now()
    }

    /// Runs `work` with exclusive use of the connection, off the async runtime.
    pub(crate) async fn call<T, F>(&self, operation: &'static str, work: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> DbResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let shared = Arc::clone(&self.shared);
        run_blocking(move || {
            // A panic in an earlier closure poisons the mutex but cannot
            // leave the connection half-written: its transaction rolled
            // back when it was dropped during unwinding. Carrying on is
            // therefore safe, and better than failing every later call.
            let mut connection = shared
                .connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            work(&mut connection).map_err(|e| into_error(operation, e))
        })
        .await
    }

    /// Runs a single read statement.
    pub(crate) async fn read<T, F>(&self, operation: &'static str, work: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.call(operation, move |connection| work(connection))
            .await
    }

    /// Runs `work` in a transaction that commits when it returns `Ok` and
    /// rolls back otherwise.
    ///
    /// The transaction is `IMMEDIATE`: it takes the write lock up front. A
    /// deferred transaction that reads first and writes later fails with
    /// `SQLITE_BUSY` without consulting the busy timeout when another
    /// process wrote in between, which would surface as spurious errors.
    pub(crate) async fn write<T, F>(&self, operation: &'static str, work: F) -> Result<T>
    where
        F: FnOnce(&Transaction<'_>) -> DbResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.call(operation, move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = work(&tx)?;
            tx.commit()?;
            Ok(value)
        })
        .await
    }
}

/// Runs blocking work on tokio's blocking pool and flattens the join error.
async fn run_blocking<T, F>(work: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::Storage("the database task did not complete".to_owned()))?
}

fn open_file(path: &Path) -> Result<Connection> {
    let io_error = |action: &str, target: &Path, error: std::io::Error| {
        Error::Storage(format!("cannot {action} {}: {error}", target.display()))
    };

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir(parent).map_err(|e| io_error("create directory", parent, e))?;
    }
    create_private_file(path).map_err(|e| io_error("create database file", path, e))?;

    // No SQLITE_OPEN_URI: the path is configuration and must be taken
    // literally, not parsed for `file:` URIs with query parameters.
    // NO_MUTEX because our own mutex already serializes all access.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let describe = |operation: &str| format!("{operation} {}", path.display());
    let mut connection = Connection::open_with_flags(path, flags)
        .map_err(|e| storage_error(&describe("open database"), &e))?;
    prepare(&mut connection, MIGRATIONS)
        .map_err(|e| into_error(&describe("prepare database"), e))?;
    Ok(connection)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Creates the database file before SQLite does, because SQLite would
/// create it with the process umask (typically world-readable).
#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map(drop)
}

/// Other platforms have no portable equivalent of a file mode; the file
/// inherits the access rules of its directory.
#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Configures a fresh connection and brings its schema up to date.
fn prepare(connection: &mut Connection, migrations: &[&str]) -> DbResult<()> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);

    // Checked before anything is written: switching the journal mode
    // already modifies a file that a newer build may own.
    refuse_newer_schema(read_user_version(connection)?, migrations)?;

    // WAL lets a second process read while this one writes, and makes
    // commits a sequential append. With WAL, synchronous=NORMAL keeps the
    // database consistent across power loss and may only lose the last
    // commits, which is acceptable for preferences and tokens and avoids
    // an fsync per write.
    let journal_mode: String =
        connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !matches!(journal_mode.as_str(), "wal" | "memory") {
        tracing::warn!(
            journal_mode,
            "the filesystem does not support WAL; continuing with a rollback journal"
        );
    }
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.pragma_update(None, "foreign_keys", true)?;

    migrate(connection, migrations)
}

fn read_user_version(connection: &Connection) -> rusqlite::Result<u32> {
    connection.pragma_query_value(None, "user_version", |row| row.get(0))
}

fn refuse_newer_schema(found: u32, migrations: &[&str]) -> DbResult<()> {
    let supported = migrations.len() as u32;
    if found > supported {
        return Err(DbError::Domain(Error::Storage(format!(
            "the database has schema version {found} but this build only supports up to \
             {supported}; it was written by a newer release, upgrade to open it"
        ))));
    }
    Ok(())
}

/// Applies all pending migrations in one transaction.
///
/// The version is read again inside the transaction: two processes that
/// start together both see the old version, and the one that gets the
/// write lock second must find the work already done instead of repeating
/// it. `user_version` lives in the database header and is covered by the
/// transaction, so a failed migration leaves schema and version unchanged.
fn migrate(connection: &mut Connection, migrations: &[&str]) -> DbResult<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found = read_user_version(&tx)?;
    refuse_newer_schema(found, migrations)?;
    for (index, sql) in migrations.iter().enumerate().skip(found as usize) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", index as u32 + 1)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "CREATE TABLE one (a INTEGER) STRICT;";
    const SECOND: &str = "CREATE TABLE two (b INTEGER) STRICT; INSERT INTO two VALUES (7);";
    const BROKEN: &str = "CREATE TABLE three (c INTEGER) STRICT; INSERT INTO missing VALUES (1);";

    fn table_exists(connection: &Connection, name: &str) -> bool {
        connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get::<_, i64>(0),
            )
            .expect("query schema")
            == 1
    }

    #[test]
    fn connections_are_configured_and_fully_migrated() {
        let mut connection = Connection::open_in_memory().expect("open");
        prepare(&mut connection, MIGRATIONS).expect("prepare");

        let pragma = |name: &str| -> i64 {
            connection
                .pragma_query_value(None, name, |row| row.get(0))
                .expect("read pragma")
        };
        assert_eq!(pragma("foreign_keys"), 1);
        assert_eq!(pragma("synchronous"), 1, "1 is NORMAL");
        assert_eq!(pragma("busy_timeout"), BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(pragma("user_version"), i64::from(SCHEMA_VERSION));
        for table in [
            "memories",
            "recommendation_log",
            "cache",
            "oauth_clients",
            "authorization_transactions",
            "authorization_codes",
            "tokens",
            "revoked_families",
            "openid_nonces",
        ] {
            assert!(table_exists(&connection, table), "{table}");
        }
    }

    #[test]
    fn steam_ids_survive_the_signed_column() {
        let lowest = SteamId::new(0x0110_0001_0000_0000).expect("lowest account id");
        let highest = SteamId::new(0x0110_0001_FFFF_FFFF).expect("highest account id");
        for id in [lowest, highest] {
            let stored = steam_id_to_sql(id);
            assert!(stored > 0);
            assert_eq!(steam_id_from_sql(stored).expect("valid"), id);
        }
        assert!(steam_id_from_sql(-1).is_err());
        assert!(steam_id_from_sql(42).is_err());
    }

    #[test]
    fn migrations_apply_incrementally_and_only_once() {
        let mut connection = Connection::open_in_memory().expect("open");
        migrate(&mut connection, &[FIRST]).expect("first migration");
        assert_eq!(read_user_version(&connection).expect("version"), 1);

        migrate(&mut connection, &[FIRST, SECOND]).expect("second migration");
        assert_eq!(read_user_version(&connection).expect("version"), 2);

        // Running again must not re-run SECOND, which would insert a second row.
        migrate(&mut connection, &[FIRST, SECOND]).expect("no-op");
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM two", [], |row| row.get(0))
            .expect("count");
        assert_eq!(rows, 1);
    }

    #[test]
    fn a_failing_migration_changes_nothing() {
        let mut connection = Connection::open_in_memory().expect("open");
        migrate(&mut connection, &[FIRST]).expect("first migration");

        let result = migrate(&mut connection, &[FIRST, SECOND, BROKEN]);
        assert!(matches!(result, Err(DbError::Sqlite(_))));
        // SECOND ran in the same transaction as BROKEN and is rolled back with it.
        assert_eq!(read_user_version(&connection).expect("version"), 1);
        assert!(!table_exists(&connection, "two"));
        assert!(!table_exists(&connection, "three"));
    }

    #[test]
    fn a_newer_schema_is_refused_without_touching_it() {
        let mut connection = Connection::open_in_memory().expect("open");
        migrate(&mut connection, &[FIRST, SECOND]).expect("migrate");

        let result = prepare(&mut connection, &[FIRST]);
        match result {
            Err(DbError::Domain(Error::Storage(message))) => {
                assert!(message.contains("schema version 2"), "{message}");
            }
            other => panic!("expected a storage error, got {other:?}"),
        }
        assert_eq!(read_user_version(&connection).expect("version"), 2);
    }

    #[test]
    fn error_messages_carry_the_error_class_but_no_sql() {
        let connection = Connection::open_in_memory().expect("open");
        connection
            .execute_batch("CREATE TABLE t (v TEXT PRIMARY KEY) STRICT;")
            .expect("create");
        connection
            .execute("INSERT INTO t VALUES (?1)", ["s3cret-value"])
            .expect("insert");
        let duplicate = connection
            .execute("INSERT INTO t VALUES (?1)", ["s3cret-value"])
            .expect_err("duplicate key");
        let message = storage_error("save thing", &duplicate).to_string();
        assert!(message.contains("save thing failed"), "{message}");
        assert!(message.contains("ConstraintViolation"), "{message}");
        assert!(!message.contains("s3cret-value"), "{message}");
        assert!(!message.contains("INSERT"), "{message}");

        let syntax = connection
            .prepare("SELEC 's3cret-value'")
            .expect_err("syntax error");
        let message = storage_error("read thing", &syntax).to_string();
        assert!(!message.contains("s3cret-value"), "{message}");
        assert!(!message.contains("SELEC"), "{message}");
    }
}
