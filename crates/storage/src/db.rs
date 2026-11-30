//! The SQLite connection: how it is opened, configured, migrated and shared.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;
use steam_mcp_core::{Error, Result, SteamId};

use crate::auth::{AuthPurge, PURGE_BATCH_ROWS};
use crate::cache::DEFAULT_CACHE_PURGE_GRACE_SECONDS;
use crate::memory::{MemoryPurge, MemoryRetention};

/// Schema migrations in order; entry `i` upgrades version `i` to `i + 1`.
///
/// Forward-only: a released entry is never edited, a schema change is a
/// new entry. Otherwise two installations at the "same" version could
/// differ.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_initial.sql"),
    include_str!("migrations/0002_shadowing_and_client_indexes.sql"),
];

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// How long a statement waits for another process holding the write lock
/// before it gives up. The stdio and the HTTP server may share one file,
/// and every transaction here is a handful of point writes, so real waits
/// are milliseconds; the limit only bounds a pathological stall.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long opening a database keeps trying while another process holds
/// it. Two servers started together on a fresh data directory (two MCP
/// hosts launching the stdio server at once) both want to switch the file
/// to WAL and migrate it. SQLite answers some of those collisions with
/// `SQLITE_BUSY` straight away, without consulting the busy timeout,
/// because waiting could deadlock; the only remedy is to start over.
const STARTUP_PATIENCE: Duration = Duration::from_secs(15);

/// First pause between two attempts to prepare a busy database; doubles up
/// to [`STARTUP_MAX_BACKOFF`].
const STARTUP_FIRST_BACKOFF: Duration = Duration::from_millis(5);
const STARTUP_MAX_BACKOFF: Duration = Duration::from_millis(200);

/// The stores use about fifty distinct statements. Keeping all of them
/// prepared avoids re-parsing SQL on the hot paths.
const STATEMENT_CACHE_CAPACITY: usize = 128;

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
    /// Serializes entry to the blocking pool so concurrent callers wait
    /// asynchronously instead of parking Tokio blocking threads on `connection`.
    gate: Arc<tokio::sync::Semaphore>,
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

/// What one [`Database::purge_all`] call may delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurgePolicy {
    /// How long lapsed memories and recommendation-log rows are kept.
    pub memory: MemoryRetention,
    /// How long an expired cache entry is kept. Expired entries are what
    /// the clients fall back to while Steam is unreachable.
    pub cache_grace_seconds: u64,
    /// Most rows deleted per table in one call.
    pub max_rows_per_table: usize,
}

impl Default for PurgePolicy {
    fn default() -> Self {
        PurgePolicy {
            memory: MemoryRetention::default(),
            cache_grace_seconds: DEFAULT_CACHE_PURGE_GRACE_SECONDS,
            max_rows_per_table: PURGE_BATCH_ROWS,
        }
    }
}

/// What [`Database::purge_all`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PurgeReport {
    pub auth: AuthPurge,
    /// Family blocks older than their retention.
    pub revoked_families: u64,
    pub memories: MemoryPurge,
    pub cache_entries: u64,
    /// A table reached the per-call limit, so more rows may be waiting:
    /// call again soon instead of at the usual interval.
    pub more: bool,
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
    /// A missing parent directory is created. The file holds personal
    /// preferences and token hashes, so on unix it is kept private to the
    /// owner:
    ///
    /// - A new file is created with mode `0600` and a new directory with
    ///   `0700`. SQLite gives the `-wal` and `-shm` companions the mode of
    ///   the main file.
    /// - An existing file, and existing `-wal`, `-shm` and `-journal`
    ///   companions, lose any access for group and others. If that is not
    ///   possible (the file belongs to someone else) the open fails.
    /// - The parent directory loses access for group and others too, unless
    ///   it is a shared directory with the sticky bit such as `/tmp`, or it
    ///   belongs to someone else; both are logged as a warning instead,
    ///   because a database there can be interfered with by other users.
    /// - A symbolic link at the database path (or at a companion's) is
    ///   refused with an error rather than followed, since it would send
    ///   the data to a place of someone else's choosing. Symbolic links in
    ///   the directories leading to it are followed as usual.
    ///
    /// Other platforms have no file modes; the file inherits the access
    /// rules of its directory there.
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
                gate: Arc::new(tokio::sync::Semaphore::new(1)),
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

    /// Deletes everything that has outlived its purpose, in every table
    /// that has an expiry, with the default [`PurgePolicy`]: pending
    /// authorizations, authorization codes, tokens, login nonces and
    /// family blocks; memories past their expiry and its grace period;
    /// recommendation-log rows older than the retention; expired cache
    /// entries past their grace period.
    ///
    /// Nothing in this crate calls it; the server is expected to, every
    /// few minutes. A call is cheap (each table is reached through an
    /// index on its expiry) and bounded (at most
    /// [`PurgePolicy::max_rows_per_table`] rows per table), so it never
    /// holds the write lock for long. When [`PurgeReport::more`] is set,
    /// call it again soon.
    pub async fn purge_all(&self, now: UnixSeconds) -> Result<PurgeReport> {
        self.purge_all_with(now, PurgePolicy::default()).await
    }

    /// [`purge_all`](Self::purge_all) with an explicit policy.
    pub async fn purge_all_with(
        &self,
        now: UnixSeconds,
        policy: PurgePolicy,
    ) -> Result<PurgeReport> {
        let limit = policy.max_rows_per_table;
        // One short transaction per store, so that requests waiting for
        // the write lock get their turn in between.
        let (auth, revoked_families) = self
            .write("purge auth data", move |tx| {
                crate::auth::sqlite::purge_expired_in(tx, now, limit)
            })
            .await?;
        let memories = self
            .write("purge memories", move |tx| {
                crate::memory::purge_in(tx, now, policy.memory, limit)
            })
            .await?;
        let cache_before = now.saturating_sub_unsigned(policy.cache_grace_seconds);
        let cache_entries = self
            .write("purge cache", move |tx| {
                crate::cache::purge_in(tx, cache_before, limit)
            })
            .await?;
        let limit = limit as u64;
        let more = limit > 0
            && [
                auth.transactions,
                auth.codes,
                auth.tokens,
                auth.nonces,
                revoked_families,
                memories.memories,
                memories.recommendations,
                cache_entries,
            ]
            .into_iter()
            .any(|count| count >= limit);
        Ok(PurgeReport {
            auth,
            revoked_families,
            memories,
            cache_entries,
            more,
        })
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
        let permit = Arc::clone(&self.shared.gate)
            .acquire_owned()
            .await
            .map_err(|_| Error::Storage("the database connection is closed".to_owned()))?;
        let shared = Arc::clone(&self.shared);
        run_blocking(move || {
            let _permit = permit;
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
        files::prepare_dir(parent).map_err(|e| io_error("create directory", parent, e))?;
    }
    let resolved = files::resolve(path).map_err(|e| io_error("locate", path, e))?;
    files::prepare_database_file(&resolved)
        .map_err(|e| io_error("prepare database file", path, e))?;

    // No SQLITE_OPEN_URI: the path is configuration and must be taken
    // literally, not parsed for `file:` URIs with query parameters.
    // NO_MUTEX because our own mutex already serializes all access.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | files::EXTRA_OPEN_FLAGS;
    let describe = |operation: &str| format!("{operation} {}", path.display());
    let mut connection = Connection::open_with_flags(&resolved, flags)
        .map_err(|e| storage_error(&describe("open database"), &e))?;
    prepare(&mut connection, MIGRATIONS)
        .map_err(|e| into_error(&describe("prepare database"), e))?;
    // The first write may have created the companions; make sure whatever
    // exists now is private as well.
    files::tighten_companions(&resolved).map_err(|e| io_error("prepare database file", path, e))?;
    Ok(connection)
}

/// Keeping the database file private, where the platform has the means.
#[cfg(unix)]
mod files {
    use std::ffi::OsString;
    use std::fs::{self, OpenOptions, Permissions};
    use std::io::{self, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use rusqlite::OpenFlags;

    const OWNER_ONLY_FILE: u32 = 0o600;
    const OWNER_ONLY_DIR: u32 = 0o700;
    const GROUP_AND_OTHERS: u32 = 0o077;
    const STICKY: u32 = 0o1000;

    /// The files SQLite keeps next to the database. They hold the same
    /// data as the main file.
    const COMPANION_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

    /// SQLite itself then refuses a symbolic link at the path it is given,
    /// which closes the gap between our own check and its `open`.
    pub(super) const EXTRA_OPEN_FLAGS: OpenFlags = OpenFlags::SQLITE_OPEN_NOFOLLOW;

    /// Creates the directory (and its parents) for the owner only, and
    /// takes access away from group and others if it already existed.
    pub(super) fn prepare_dir(dir: &Path) -> io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(OWNER_ONLY_DIR)
            .create(dir)?;
        let mode = fs::metadata(dir)?.permissions().mode();
        if mode & GROUP_AND_OTHERS == 0 {
            return Ok(());
        }
        if mode & STICKY != 0 {
            tracing::warn!(
                directory = %dir.display(),
                "the data directory is shared with other users (sticky bit); \
                 use a directory of its own for the database"
            );
            return Ok(());
        }
        match fs::set_permissions(dir, Permissions::from_mode(OWNER_ONLY_DIR)) {
            Ok(()) => tracing::info!(
                directory = %dir.display(),
                "removed access for group and others from the data directory"
            ),
            Err(error) => tracing::warn!(
                directory = %dir.display(),
                %error,
                "the data directory is accessible to other users and could not be made private"
            ),
        }
        Ok(())
    }

    /// The path with every symbolic link in its directory part resolved.
    ///
    /// `SQLITE_OPEN_NOFOLLOW` rejects a symbolic link anywhere in the path.
    /// Links among the directories are legitimate (`/var` on macOS, a data
    /// volume), so they are resolved here, and only the last component, the
    /// one somebody could plant in the data directory, must be a real file.
    pub(super) fn resolve(path: &Path) -> io::Result<PathBuf> {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "the path does not name a file")
        })?;
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        Ok(parent.canonicalize()?.join(name))
    }

    /// Creates the database file before SQLite does (SQLite would create
    /// it with the process umask, typically world-readable), or makes an
    /// existing one private. Existing companions are made private too.
    pub(super) fn prepare_database_file(path: &Path) -> io::Result<()> {
        make_private(path, true)?;
        tighten_companions(path)
    }

    pub(super) fn tighten_companions(path: &Path) -> io::Result<()> {
        for suffix in COMPANION_SUFFIXES {
            let mut name = OsString::from(path.as_os_str());
            name.push(suffix);
            make_private(Path::new(&name), false)?;
        }
        Ok(())
    }

    /// Ensures `path` is a regular file that only its owner can access,
    /// creating it when `create` is set. Fails when it is a symbolic link
    /// or anything else that is not a regular file, or when it cannot be
    /// made private.
    fn make_private(path: &Path, create: bool) -> io::Result<()> {
        // Two rounds: the second one only when another process created the
        // file between our look and our attempt to create it.
        for _ in 0..2 {
            let found = match fs::symlink_metadata(path) {
                Ok(found) => found,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    if !create {
                        return Ok(());
                    }
                    // `create_new` never follows a symbolic link, not even
                    // a dangling one.
                    let created = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(OWNER_ONLY_FILE)
                        .open(path);
                    match created {
                        Ok(_) => return Ok(()),
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            };
            if found.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "it is a symbolic link, which is not followed; \
                     point the configuration at the real file",
                ));
            }
            if !found.is_file() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "it is not a regular file",
                ));
            }
            // The mode is changed through the open file, and only after
            // checking that what was opened is the file that was examined:
            // changing it by path could be redirected by swapping in a link.
            let file = match OpenOptions::new().read(true).open(path) {
                Ok(file) => file,
                // A companion that SQLite removed in the meantime.
                Err(error) if error.kind() == ErrorKind::NotFound && !create => return Ok(()),
                Err(error) => return Err(error),
            };
            let opened = file.metadata()?;
            if opened.dev() != found.dev() || opened.ino() != found.ino() {
                return Err(io::Error::other(
                    "it was replaced while it was being opened",
                ));
            }
            if opened.permissions().mode() & GROUP_AND_OTHERS != 0 {
                file.set_permissions(Permissions::from_mode(OWNER_ONLY_FILE))
                    .map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!(
                                "it is accessible to other users and could not be made \
                                 private: {error}"
                            ),
                        )
                    })?;
                tracing::warn!(
                    file = %path.display(),
                    "the database file was accessible to other users; \
                     access for group and others has been removed"
                );
            }
            return Ok(());
        }
        Err(io::Error::other(
            "it kept changing while it was being opened",
        ))
    }
}

/// Other platforms have no portable equivalent of a file mode; the file
/// inherits the access rules of its directory.
#[cfg(not(unix))]
mod files {
    use std::io;
    use std::path::{Path, PathBuf};

    use rusqlite::OpenFlags;

    pub(super) const EXTRA_OPEN_FLAGS: OpenFlags = OpenFlags::empty();

    pub(super) fn prepare_dir(dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)
    }

    pub(super) fn resolve(path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    pub(super) fn prepare_database_file(_path: &Path) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn tighten_companions(_path: &Path) -> io::Result<()> {
        Ok(())
    }
}

/// Whether SQLite refused because another connection holds the database.
fn is_busy(error: &DbError) -> bool {
    matches!(
        error,
        DbError::Sqlite(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(failure.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Runs `step` again, with growing pauses, for as long as it fails because
/// the database is busy and `patience` is not used up. `step` must be safe
/// to repeat.
fn retry_while_busy<T>(patience: Duration, mut step: impl FnMut() -> DbResult<T>) -> DbResult<T> {
    let started = Instant::now();
    let mut backoff = STARTUP_FIRST_BACKOFF;
    loop {
        match step() {
            Err(error) if is_busy(&error) && started.elapsed() < patience => {
                // Starters that collided once would collide again if they
                // all paused equally long.
                let jitter =
                    backoff.mul_f64(f64::from(started.elapsed().subsec_nanos() % 1_000) / 1_000.0);
                std::thread::sleep(backoff + jitter);
                backoff = (backoff * 2).min(STARTUP_MAX_BACKOFF);
            }
            outcome => return outcome,
        }
    }
}

/// Configures a fresh connection and brings its schema up to date.
///
/// Safe to run from several processes at once on the same new file: the
/// busy timeout is set before the first statement, every step can be
/// repeated, and the whole sequence is retried while the file is busy.
fn prepare(connection: &mut Connection, migrations: &[&str]) -> DbResult<()> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    retry_while_busy(STARTUP_PATIENCE, || {
        configure_and_migrate(connection, migrations)
    })
}

fn configure_and_migrate(connection: &mut Connection, migrations: &[&str]) -> DbResult<()> {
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
    let wal_or_memory = matches!(journal_mode.as_str(), "wal" | "memory");
    if !wal_or_memory {
        tracing::warn!(
            journal_mode,
            "the filesystem does not support WAL; continuing with a rollback journal"
        );
    }
    let synchronous = if wal_or_memory { "NORMAL" } else { "FULL" };
    connection.pragma_update(None, "synchronous", synchronous)?;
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

    /// A database written by the first schema version opens with this
    /// build, keeps its rows, and gains the rules of the current schema.
    #[test]
    fn a_version_1_database_upgrades_and_keeps_its_rows() {
        const INSERT_MEMORY: &str = "INSERT INTO memories
             (id, steam_id, text, rule, dedup_key, source, created_at, updated_at, expires_at)
             VALUES (?1, 76561197960287930, ?2, '{}', ?3, 'conversation', 1, 1, ?4)";

        let mut connection = Connection::open_in_memory().expect("open");
        prepare(&mut connection, &MIGRATIONS[..1]).expect("version 1");
        assert_eq!(read_user_version(&connection).expect("version"), 1);
        connection
            .execute(
                INSERT_MEMORY,
                rusqlite::params!["mem_lasting", "at most 20", "budget", None::<i64>],
            )
            .expect("insert a lasting rule");
        connection
            .execute(
                INSERT_MEMORY,
                rusqlite::params!["mem_passing", "no horror today", "taste:horror", 500],
            )
            .expect("insert a temporary rule");
        // Version 1 allowed one row per subject, whatever its expiry.
        connection
            .execute(
                INSERT_MEMORY,
                rusqlite::params!["mem_other", "10 this week", "budget", 500],
            )
            .expect_err("version 1 refuses a second row on a subject");

        prepare(&mut connection, MIGRATIONS).expect("upgrade");
        assert_eq!(
            read_user_version(&connection).expect("version"),
            SCHEMA_VERSION
        );
        let texts: Vec<String> = connection
            .prepare("SELECT text FROM memories ORDER BY seq")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(texts, ["at most 20", "no horror today"]);

        // A temporary rule may now sit next to the lasting one, and next
        // to another temporary one.
        connection
            .execute(
                INSERT_MEMORY,
                rusqlite::params!["mem_week", "10 this week", "budget", 500],
            )
            .expect("a temporary rule next to the lasting one");
        connection
            .execute(
                INSERT_MEMORY,
                rusqlite::params!["mem_day", "5 today", "budget", 100],
            )
            .expect("a second temporary rule");
        // A second lasting rule on the subject is still refused.
        connection
            .execute(
                INSERT_MEMORY,
                rusqlite::params!["mem_second", "at most 40", "budget", None::<i64>],
            )
            .expect_err("two lasting rules on one subject");

        // Opening again changes nothing.
        prepare(&mut connection, MIGRATIONS).expect("no-op");
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .expect("count");
        assert_eq!(rows, 4);
    }

    /// The periodic purge must stay cheap however large the tables grow:
    /// every statement has to find its rows through an index instead of
    /// reading a whole table.
    #[test]
    fn every_purge_statement_finds_its_rows_through_an_index() {
        let mut connection = Connection::open_in_memory().expect("open");
        prepare(&mut connection, MIGRATIONS).expect("prepare");

        let statements = crate::auth::sqlite::PURGE_STATEMENTS
            .iter()
            .chain(crate::memory::PURGE_STATEMENTS)
            .chain(crate::cache::PURGE_STATEMENTS);
        let mut checked = 0;
        for sql in statements {
            let steps: Vec<String> = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare")
                .query_map(rusqlite::params![0, 10], |row| row.get(3))
                .expect("plan")
                .collect::<rusqlite::Result<_>>()
                .expect("steps");
            let searches = steps
                .iter()
                .filter(|step| step.starts_with("SEARCH") && step.contains("INDEX"))
                .count();
            assert!(searches >= 1, "{sql}\n{steps:#?}");
            for step in &steps {
                assert!(!step.starts_with("SCAN"), "{sql}\n{steps:#?}");
            }
            checked += 1;
        }
        // Eight tables hold rows that expire.
        assert_eq!(checked, 8);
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
