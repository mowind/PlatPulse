//! Agent-local SQLite startup and migration harness.
//!
//! The Agent owns one SQLite write connection. Collection is only allowed to
//! start after [`AgentStore::open`] has completed migrations, pragma checks,
//! and the integrity check. The migration source is deliberately local to
//! this crate; it is not shared with the Server.

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    borrow::Cow,
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::TryStreamExt;
use platpulse_core::{ReportReceipt, Rfc3339};
use serde::Deserialize;
use sqlx::migrate::{MigrateError, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
use sqlx::{Connection, Executor, Sqlite, SqliteConnection, Transaction};
use thiserror::Error;
#[cfg(test)]
use tokio::sync::Notify;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The Agent's embedded migration source.
///
/// This is intentionally a different static from the Server migrator, even
/// though both databases use SQLx's default `_sqlx_migrations` table.
pub static AGENT_MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The latest migration version compiled into the Agent binary.
pub const AGENT_SCHEMA_VERSION: i64 = 22;

/// Applied Receipt Records are retained for a recent duplicate/conflict window.
pub(crate) const APPLIED_RECEIPT_RETENTION: time::Duration = time::Duration::hours(24);
/// Every cleanup invocation is fixed-size, including receipt application and startup.
pub(crate) const APPLIED_RECEIPT_EXPIRY_BATCH_SIZE: i64 = 64;

/// Explicit timeout used for SQLite lock contention unless a caller chooses a
/// tighter or more generous value for a test/deployment.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite BUSY/LOCKED result codes are transient contention, including
/// extended result codes whose low byte is the primary code.
pub(crate) fn is_lock_contention(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(error) = error else {
        return false;
    };
    error
        .code()
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| matches!(code & 0xff, 5 | 6))
}

const REQUIRED_TABLES: &[&str] = &[
    "agent_state",
    "pending_block_summaries",
    "history_gaps",
    "block_summaries",
    "reports",
    "report_receipts",
    "rejection_ledger",
    "delivery_diagnostics",
    "spool_state",
    "node_recovery_state",
    "backfill_backlog",
    "inventory_declaration",
];
/// Connection settings for the Agent Store.
#[derive(Debug, Clone)]
pub struct AgentDatabaseConfig {
    path: PathBuf,
    busy_timeout: Duration,
}

impl AgentDatabaseConfig {
    /// Create a configuration for a SQLite file. The parent directory must
    /// already exist; startup never creates an unexpected directory tree.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }

    /// Override the lock wait used by SQLite.
    pub fn with_busy_timeout(mut self, busy_timeout: Duration) -> Self {
        self.busy_timeout = busy_timeout;
        self
    }

    /// SQLite file used by this configuration.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lock wait used by this configuration.
    pub fn busy_timeout(&self) -> Duration {
        self.busy_timeout
    }
}

/// The SQLite settings that are required on every Agent connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlitePragmas {
    /// `PRAGMA foreign_keys` (`1` means enabled).
    pub foreign_keys: bool,
    /// Effective journal mode, normally `wal` for a file database.
    pub journal_mode: JournalMode,
    /// `PRAGMA busy_timeout` in milliseconds.
    pub busy_timeout_ms: u64,
    /// Numeric SQLite synchronous mode (`2` is FULL).
    pub synchronous: i64,
}

impl SqlitePragmas {
    /// Whether all durability/concurrency settings required by PlatPulse are
    /// active for this connection.
    pub fn satisfy_requirements(self) -> bool {
        self.foreign_keys
            && self.journal_mode == JournalMode::Wal
            && self.busy_timeout_ms > 0
            && self.synchronous == 2
    }
}

/// The journal mode reported by SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    Wal,
    Other,
}

/// Errors that stop Agent startup before collection can begin.
#[derive(Debug, Error)]
pub enum AgentDatabaseError {
    #[error("Agent SQLite connection failed: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("Agent SQLite migration failed: {0}")]
    Migration(#[source] MigrateError),
    #[error("Agent SQLite pragma query failed: {0}")]
    PragmaQuery(#[source] sqlx::Error),
    #[error("Agent SQLite required pragmas are not active: {0}")]
    PragmaMismatch(String),
    #[error("Agent SQLite integrity query failed: {0}")]
    IntegrityQuery(#[source] sqlx::Error),
    #[error("Agent SQLite integrity check failed: {0}")]
    IntegrityFailed(String),
    #[error("Agent legacy receipt preflight query failed: {0}")]
    LegacyReceiptQuery(#[source] sqlx::Error),
    #[error("Agent legacy receipt validation failed for {report_id}: {reason}")]
    LegacyReceiptValidation { report_id: String, reason: String },
    #[error("failed to secure Agent Store file {path}: {source}")]
    SecureStore {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// A write permit shared explicitly by the purpose-specific Agent Store
/// connections that participate in one runtime. Writes acquire it before
/// beginning their transaction or autocommit statement.
#[derive(Clone)]
pub(crate) struct AgentStoreWritePermit {
    semaphore: Arc<Semaphore>,
    verified_paths: Arc<Mutex<HashSet<PathBuf>>>,
    #[cfg(test)]
    acquisition_attempts: Arc<AtomicUsize>,
    #[cfg(test)]
    acquisition_notify: Arc<Notify>,
    #[cfg(test)]
    integrity_checks: Arc<AtomicUsize>,
}

impl AgentStoreWritePermit {
    pub(crate) fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(1)),
            verified_paths: Arc::new(Mutex::new(HashSet::new())),
            #[cfg(test)]
            acquisition_attempts: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            acquisition_notify: Arc::new(Notify::new()),
            #[cfg(test)]
            integrity_checks: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn is_verified(&self, key: &Path) -> bool {
        self.verified_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(key)
    }

    fn mark_verified(&self, key: PathBuf) {
        self.verified_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key);
    }

    pub(crate) fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.semaphore.clone().try_acquire_owned().ok()
    }

    pub(crate) async fn acquire(&self) -> OwnedSemaphorePermit {
        #[cfg(test)]
        {
            self.acquisition_attempts.fetch_add(1, Ordering::SeqCst);
            self.acquisition_notify.notify_one();
        }
        self.semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("Agent Store write permit is never closed")
    }

    #[cfg(test)]
    pub(crate) fn test_acquisition_attempts(&self) -> usize {
        self.acquisition_attempts.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn test_acquisition_notify(&self) -> Arc<Notify> {
        self.acquisition_notify.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_integrity_checks(&self) -> usize {
        self.integrity_checks.load(Ordering::SeqCst)
    }
}

fn store_identity_key(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            return canonical_parent.join(file_name);
        }
    }
    path.to_path_buf()
}

impl Default for AgentStoreWritePermit {
    fn default() -> Self {
        Self::new()
    }
}

/// Count the spool Report bodies a code path read out of the Agent Store.
///
/// Durable Spool integrity work is only allowed on a bounded number of bodies
/// per collection tick and per delivery (issue #269), and timing a query is not
/// a stable way to prove it. Tests therefore assert on this count instead, which
/// needs no timing and no clock. The probe is cloneable so a code path that
/// already borrows the store's connection (a running transaction) can still
/// record what it read.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SpoolBodyReadProbe {
    reads: Arc<AtomicUsize>,
}

#[cfg(test)]
impl SpoolBodyReadProbe {
    pub(crate) fn record(&self, rows: usize) {
        self.reads.fetch_add(rows, Ordering::SeqCst);
    }

    pub(crate) fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub(crate) fn reset(&self) {
        self.reads.store(0, Ordering::SeqCst);
    }
}

/// Errors raised while establishing the operating-system runtime ownership
/// lock. The lock is advisory and held by an open file descriptor, so process
/// termination releases ownership without a PID file or stale cleanup.
#[derive(Debug, Error)]
pub enum AgentRuntimeLockError {
    #[error("failed to open Agent runtime lock {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Agent runtime lock {path} must be a private regular file owned by the Agent user")]
    Unsafe { path: PathBuf },
    #[error("Agent Store is already owned by another runtime: {path}")]
    AlreadyOwned { path: PathBuf },
    #[error("failed to acquire Agent runtime lock {path}: {source}")]
    Acquire {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Agent runtime ownership locks are unsupported on this platform")]
    Unsupported,
}

/// An operating-system lock held for the complete Agent runtime lifecycle.
#[derive(Debug)]
pub struct AgentRuntimeLock {
    #[cfg(unix)]
    #[allow(dead_code)]
    file: nix::fcntl::Flock<std::fs::File>,
    #[cfg(not(unix))]
    #[allow(dead_code)]
    file: std::fs::File,
    path: PathBuf,
}

impl AgentRuntimeLock {
    pub fn path_for(state_db: &Path) -> PathBuf {
        let mut path = state_db.as_os_str().to_os_string();
        path.push(".lock");
        PathBuf::from(path)
    }

    pub fn acquire(state_db: impl AsRef<Path>) -> Result<Self, AgentRuntimeLockError> {
        #[cfg(unix)]
        let path = runtime_lock_path(state_db.as_ref())?;
        #[cfg(not(unix))]
        let path = Self::path_for(state_db.as_ref());
        acquire_runtime_lock(path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
fn runtime_lock_path(state_db: &Path) -> Result<PathBuf, AgentRuntimeLockError> {
    use std::os::unix::fs::MetadataExt;

    let configured_metadata = match std::fs::symlink_metadata(state_db) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = state_db.parent().unwrap_or_else(|| Path::new("."));
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            let file_name = state_db
                .file_name()
                .ok_or_else(|| AgentRuntimeLockError::Open {
                    path: AgentRuntimeLock::path_for(state_db),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "state database path has no file name",
                    ),
                })?;
            let canonical_parent =
                std::fs::canonicalize(parent).map_err(|source| AgentRuntimeLockError::Open {
                    path: AgentRuntimeLock::path_for(state_db),
                    source,
                })?;
            let database = canonical_parent.join(file_name);
            let mut lock = database.as_os_str().to_os_string();
            lock.push(".lock");
            return Ok(PathBuf::from(lock));
        }
        Err(source) => {
            return Err(AgentRuntimeLockError::Open {
                path: AgentRuntimeLock::path_for(state_db),
                source,
            });
        }
    };
    if !configured_metadata.file_type().is_file() || configured_metadata.nlink() > 1 {
        return Err(AgentRuntimeLockError::Unsafe {
            path: AgentRuntimeLock::path_for(state_db),
        });
    }
    let canonical =
        std::fs::canonicalize(state_db).map_err(|source| AgentRuntimeLockError::Open {
            path: AgentRuntimeLock::path_for(state_db),
            source,
        })?;
    let canonical_metadata =
        std::fs::metadata(&canonical).map_err(|source| AgentRuntimeLockError::Open {
            path: AgentRuntimeLock::path_for(state_db),
            source,
        })?;
    if !canonical_metadata.file_type().is_file() || canonical_metadata.nlink() > 1 {
        return Err(AgentRuntimeLockError::Unsafe {
            path: AgentRuntimeLock::path_for(state_db),
        });
    }
    let mut lock = canonical.as_os_str().to_os_string();
    lock.push(".lock");
    Ok(PathBuf::from(lock))
}

#[cfg(unix)]
fn acquire_runtime_lock(path: PathBuf) -> Result<AgentRuntimeLock, AgentRuntimeLockError> {
    use nix::errno::Errno;
    use nix::fcntl::{Flock, FlockArg, OFlag};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    restrict_umask();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags((OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .mode(0o600)
        .open(&path)
        .map_err(|source| AgentRuntimeLockError::Open {
            path: path.clone(),
            source,
        })?;
    let metadata = file
        .metadata()
        .map_err(|source| AgentRuntimeLockError::Open {
            path: path.clone(),
            source,
        })?;
    if !metadata.file_type().is_file()
        || metadata.nlink() > 1
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(AgentRuntimeLockError::Unsafe { path });
    }
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(file) => Ok(AgentRuntimeLock { file, path }),
        Err((_, Errno::EAGAIN)) => Err(AgentRuntimeLockError::AlreadyOwned { path }),
        Err((_, error)) => Err(AgentRuntimeLockError::Acquire {
            path,
            source: std::io::Error::from_raw_os_error(error as i32),
        }),
    }
}

#[cfg(not(unix))]
fn acquire_runtime_lock(_path: PathBuf) -> Result<AgentRuntimeLock, AgentRuntimeLockError> {
    Err(AgentRuntimeLockError::Unsupported)
}

fn migrations_through(version: i64) -> Migrator {
    Migrator {
        migrations: Cow::Owned(
            AGENT_MIGRATOR
                .iter()
                .filter(|migration| migration.version <= version)
                .cloned()
                .collect(),
        ),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    }
}

#[derive(sqlx::FromRow)]
struct LegacyReceiptRow {
    report_id: String,
    report_body_sha256: String,
    disposition: String,
    receipt_body: Vec<u8>,
    applied_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyReceiptEnvelope {
    receipt: ReportReceipt,
}

async fn has_legacy_receipt_archive(
    connection: &mut SqliteConnection,
) -> Result<bool, AgentDatabaseError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM pragma_table_info('report_receipts') WHERE name = 'receipt_body'",
    )
    .fetch_one(connection)
    .await
    .map(|count| count != 0)
    .map_err(AgentDatabaseError::LegacyReceiptQuery)
}

async fn validate_legacy_receipts(
    connection: &mut SqliteConnection,
) -> Result<(), AgentDatabaseError> {
    let mut rows = sqlx::query_as::<_, LegacyReceiptRow>(
        "SELECT report_id, report_body_sha256, disposition, receipt_body, applied_at
         FROM report_receipts ORDER BY rowid",
    )
    .fetch(&mut *connection);

    while let Some(row) = rows
        .try_next()
        .await
        .map_err(AgentDatabaseError::LegacyReceiptQuery)?
    {
        let invalid = |reason: String| AgentDatabaseError::LegacyReceiptValidation {
            report_id: row.report_id.clone(),
            reason,
        };
        row.report_id
            .parse::<platpulse_core::identity::ReportId>()
            .map_err(|error| invalid(format!("invalid stored report identity: {error}")))?;
        row.report_body_sha256
            .parse::<platpulse_core::hex::Sha256Hex>()
            .map_err(|error| invalid(format!("invalid stored report hash: {error}")))?;
        let applied_at = row
            .applied_at
            .parse::<Rfc3339>()
            .map_err(|error| invalid(format!("invalid stored application time: {error}")))?;
        if applied_at.to_string() != row.applied_at {
            return Err(invalid(
                "stored application time is not canonical RFC3339 UTC".to_owned(),
            ));
        }
        if !matches!(
            row.disposition.as_str(),
            "accepted" | "partially_accepted" | "rejected"
        ) {
            return Err(invalid("invalid stored disposition".to_owned()));
        }
        let receipt = serde_json::from_slice::<LegacyReceiptEnvelope>(&row.receipt_body)
            .map_err(|error| invalid(format!("invalid receipt JSON: {error}")))?
            .receipt;
        receipt
            .validate()
            .map_err(|error| invalid(format!("invalid receipt protocol data: {error}")))?;
        if receipt.report_id.to_string() != row.report_id
            || receipt.report_body_sha256.to_string() != row.report_body_sha256
            || crate::spool::receipt_disposition_name(receipt.disposition) != row.disposition
        {
            return Err(invalid(
                "receipt metadata does not match its stored row".to_owned(),
            ));
        }
    }
    Ok(())
}

async fn convert_legacy_receipt_archive(
    connection: &mut SqliteConnection,
) -> Result<(), AgentDatabaseError> {
    validate_legacy_receipts(connection).await?;
    migrations_through(12)
        .run_direct(&mut *connection)
        .await
        .map_err(AgentDatabaseError::Migration)?;

    let now = now_rfc3339();
    let cutoff =
        applied_receipt_expiry_cutoff(&now).map_err(AgentDatabaseError::LegacyReceiptQuery)?;
    let migration = AGENT_MIGRATOR
        .iter()
        .find(|migration| migration.version == 13)
        .expect("embedded Agent migration 13 must exist");
    // Startup holds the write permit across the whole migration.
    #[allow(clippy::disallowed_methods)]
    let mut transaction = connection
        .begin()
        .await
        .map_err(AgentDatabaseError::LegacyReceiptQuery)?;
    let conversion: Result<(), sqlx::Error> = async {
        sqlx::query(
            "CREATE TABLE report_receipts_bounded (
                report_id TEXT PRIMARY KEY NOT NULL,
                report_body_sha256 TEXT NOT NULL,
                disposition TEXT NOT NULL CHECK (
                    disposition IN ('accepted', 'partially_accepted', 'rejected')
                ),
                applied_at TEXT NOT NULL
            )",
        )
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO report_receipts_bounded (report_id, report_body_sha256, disposition, applied_at)
             SELECT report_id, report_body_sha256, disposition, applied_at
             FROM report_receipts WHERE applied_at >= ? AND applied_at <= ?",
        )
        .bind(cutoff)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("DROP TABLE report_receipts")
            .execute(&mut *transaction)
            .await?;
        sqlx::query("ALTER TABLE report_receipts_bounded RENAME TO report_receipts")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "CREATE INDEX report_receipts_applied_at_idx ON report_receipts (applied_at, report_id)",
        )
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (?, ?, TRUE, ?, -1)",
        )
        .bind(migration.version)
        .bind(&*migration.description)
        .bind(&*migration.checksum)
        .execute(&mut *transaction)
        .await?;
        Ok(())
    }
    .await;
    match conversion {
        Ok(()) => transaction
            .commit()
            .await
            .map_err(AgentDatabaseError::LegacyReceiptQuery),
        Err(error) => {
            transaction
                .rollback()
                .await
                .map_err(AgentDatabaseError::LegacyReceiptQuery)?;
            Err(AgentDatabaseError::LegacyReceiptQuery(error))
        }
    }
}

async fn migrate_agent_store(connection: &mut SqliteConnection) -> Result<(), AgentDatabaseError> {
    if has_legacy_receipt_archive(connection).await? {
        convert_legacy_receipt_archive(connection).await?;
    }
    AGENT_MIGRATOR
        .run_direct(connection)
        .await
        .map_err(AgentDatabaseError::Migration)
}

/// An initialized Agent Store with exactly one writer connection.
///
/// No collection code is run by this type. Callers receive the store only
/// after startup validation succeeds, then pass its single connection to the
/// collection/store operations that need it.
pub struct AgentStore {
    connection: SqliteConnection,
    write_permit: AgentStoreWritePermit,
    #[cfg(test)]
    spool_body_reads: SpoolBodyReadProbe,
}

impl AgentStore {
    /// Open the Agent database, migrate it, validate required pragmas, and
    /// run integrity checks before returning a store to the collector.
    #[cfg(test)]
    pub(crate) async fn open(config: AgentDatabaseConfig) -> Result<Self, AgentDatabaseError> {
        Self::open_with_write_permit(config, AgentStoreWritePermit::new()).await
    }

    /// Open a purpose-specific connection sharing the caller's explicitly
    /// injected write permit with the other Agent Store connections.
    pub(crate) async fn open_with_write_permit(
        config: AgentDatabaseConfig,
        write_permit: AgentStoreWritePermit,
    ) -> Result<Self, AgentDatabaseError> {
        // Design §12: the credential file AND the state DB must only allow
        // the Agent OS user to read. Umask 077 keeps SQLite WAL/SHM
        // siblings private; the explicit 0600 chmod below pins the file
        // itself even when a permissive umask was inherited.
        restrict_umask();
        let store_key = store_identity_key(config.path());
        let needs_bootstrap = !write_permit.is_verified(&store_key);
        let bootstrap_permit = if needs_bootstrap {
            Some(write_permit.acquire().await)
        } else {
            None
        };
        let options = sqlite_options(&config);
        let mut connection = SqliteConnection::connect_with(&options)
            .await
            .map_err(AgentDatabaseError::Connect)?;

        let run_bootstrap = bootstrap_permit.is_some() && !write_permit.is_verified(&store_key);
        if run_bootstrap {
            migrate_agent_store(&mut connection).await?;
        }

        let pragmas = read_pragmas(&mut connection)
            .await
            .map_err(AgentDatabaseError::PragmaQuery)?;
        if !pragmas.satisfy_requirements() {
            return Err(AgentDatabaseError::PragmaMismatch(format!(
                "foreign_keys={}, journal_mode={:?}, busy_timeout_ms={}, synchronous={}",
                pragmas.foreign_keys,
                pragmas.journal_mode,
                pragmas.busy_timeout_ms,
                pragmas.synchronous
            )));
        }

        if run_bootstrap {
            #[cfg(test)]
            write_permit.integrity_checks.fetch_add(1, Ordering::SeqCst);
            verify_integrity(&mut connection).await?;
            secure_store_file(config.path())?;
            write_permit.mark_verified(store_key);
        }
        drop(bootstrap_permit);

        let store = Self {
            connection,
            write_permit,
            #[cfg(test)]
            spool_body_reads: SpoolBodyReadProbe::default(),
        };
        Ok(store)
    }

    /// Begin one Agent Store write: take the shared write permit, then open a
    /// `BEGIN IMMEDIATE` transaction under it (ADR 0001). Every read a write
    /// decision depends on runs inside the returned [`WriteTx`], so the permit
    /// covers it until commit or rollback.
    pub(crate) async fn write(&mut self) -> Result<WriteTx<'_>, sqlx::Error> {
        let permit = self.write_permit.acquire().await;
        self.begin_write(permit).await
    }

    /// Begin a write under a permit a rolled-back write kept, so the follow-up
    /// write (latching the Store fatal after a failed one) runs before any
    /// other writer.
    pub(crate) async fn write_under(
        &mut self,
        permit: RetainedWritePermit,
    ) -> Result<WriteTx<'_>, sqlx::Error> {
        self.begin_write(permit.0).await
    }

    /// Run `VACUUM INTO` the destination under the write permit. SQLite
    /// refuses VACUUM inside a transaction, so this is the one statement that
    /// holds the permit without a [`WriteTx`].
    pub(crate) async fn vacuum_into(&mut self, destination: &str) -> Result<(), sqlx::Error> {
        let literal = format!("'{}'", destination.replace('\'', "''"));
        let _permit = self.write_permit.acquire().await;
        sqlx::query(&format!("VACUUM INTO {literal}"))
            .execute(&mut self.connection)
            .await?;
        Ok(())
    }

    async fn begin_write(
        &mut self,
        permit: OwnedSemaphorePermit,
    ) -> Result<WriteTx<'_>, sqlx::Error> {
        // A deferred BEGIN takes the write lock only at its first write and
        // then fails at once with SQLITE_BUSY when another connection wrote
        // first; IMMEDIATE waits for the lock under the busy timeout instead.
        #[allow(clippy::disallowed_methods)]
        let transaction = self.connection.begin_with("BEGIN IMMEDIATE").await?;
        Ok(WriteTx {
            transaction,
            _permit: permit,
            #[cfg(test)]
            spool_body_reads: self.spool_body_reads.clone(),
        })
    }

    /// Access the sole Agent write connection for typed SQL operations.
    pub(crate) fn connection(&mut self) -> &mut SqliteConnection {
        &mut self.connection
    }

    /// A handle that records spool body reads without borrowing the store, so
    /// a path already holding a transaction can still report what it read.
    #[cfg(test)]
    pub(crate) fn spool_body_read_probe(&self) -> SpoolBodyReadProbe {
        self.spool_body_reads.clone()
    }

    /// Record that a code path read the bodies of `rows` spool Reports.
    #[cfg(test)]
    pub(crate) fn record_spool_body_read(&self, rows: usize) {
        self.spool_body_reads.record(rows);
    }

    /// Read the required connection pragmas after startup.
    pub async fn pragmas(&mut self) -> Result<SqlitePragmas, AgentDatabaseError> {
        read_pragmas(&mut self.connection)
            .await
            .map_err(AgentDatabaseError::PragmaQuery)
    }

    /// Return the highest migration version recorded in this Agent database.
    pub async fn schema_version(&mut self) -> Result<i64, AgentDatabaseError> {
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
            .fetch_one(&mut self.connection)
            .await
            .map_err(AgentDatabaseError::IntegrityQuery)
    }

    /// Close the single writer connection.
    pub async fn close(self) -> Result<(), sqlx::Error> {
        self.connection.close().await
    }
}

/// One Agent Store write: the shared write permit and a `BEGIN IMMEDIATE`
/// transaction on the store's connection, created by [`AgentStore::write`].
///
/// The permit is released only after the transaction ends: [`WriteTx::commit`]
/// and [`WriteTx::rollback`] finish the transaction first, and dropping an
/// unfinished write rolls it back before the permit field is dropped.
pub(crate) struct WriteTx<'a> {
    // Declared before the permit: fields drop in order, so the rollback of a
    // dropped write is issued before another writer can take the permit.
    transaction: Transaction<'a, Sqlite>,
    _permit: OwnedSemaphorePermit,
    #[cfg(test)]
    spool_body_reads: SpoolBodyReadProbe,
}

/// The write permit of a rolled-back [`WriteTx`], kept for the follow-up
/// write [`AgentStore::write_under`] begins.
pub(crate) struct RetainedWritePermit(OwnedSemaphorePermit);

impl WriteTx<'_> {
    /// Commit the write, then release the permit.
    pub(crate) async fn commit(self) -> Result<(), sqlx::Error> {
        self.transaction.commit().await
    }

    /// Roll the write back, then release the permit.
    pub(crate) async fn rollback(self) -> Result<(), sqlx::Error> {
        self.transaction.rollback().await
    }

    /// Roll the write back but keep the permit for a follow-up write.
    pub(crate) async fn rollback_retaining_permit(
        self,
    ) -> Result<RetainedWritePermit, sqlx::Error> {
        self.transaction.rollback().await?;
        Ok(RetainedWritePermit(self._permit))
    }

    /// Record that this write read the bodies of `rows` spool Reports.
    #[cfg(test)]
    pub(crate) fn record_spool_body_read(&self, rows: usize) {
        self.spool_body_reads.record(rows);
    }
}

impl std::ops::Deref for WriteTx<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        &self.transaction
    }
}

impl std::ops::DerefMut for WriteTx<'_> {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        &mut self.transaction
    }
}

/// Restrict the Agent Store file to the Agent OS user (0600) after open.
#[cfg(unix)]
pub(crate) fn secure_store_file(path: &Path) -> Result<(), AgentDatabaseError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|source| {
        AgentDatabaseError::SecureStore {
            path: path.to_owned(),
            source,
        }
    })
}

#[cfg(not(unix))]
pub(crate) fn secure_store_file(_path: &Path) -> Result<(), AgentDatabaseError> {
    Ok(())
}

/// Run with umask 077 so SQLite WAL/SHM siblings inherit
/// agent-user-only permissions (design §12).
#[cfg(unix)]
pub(crate) fn restrict_umask() {
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
}

#[cfg(not(unix))]
pub(crate) fn restrict_umask() {}

fn sqlite_options(config: &AgentDatabaseConfig) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(config.path())
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(config.busy_timeout())
}

/// Calculate the exclusive receipt-marker expiry boundary from application time.
pub(crate) fn applied_receipt_expiry_cutoff(applied_at: &str) -> Result<String, sqlx::Error> {
    let applied_at =
        time::OffsetDateTime::parse(applied_at, &time::format_description::well_known::Rfc3339)
            .map_err(|error| {
                sqlx::Error::Protocol(format!("invalid receipt application time: {error}"))
            })?;
    applied_at
        .checked_sub(APPLIED_RECEIPT_RETENTION)
        .ok_or_else(|| sqlx::Error::Protocol("receipt expiry cutoff is out of range".to_owned()))?
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|error| sqlx::Error::Protocol(format!("invalid receipt expiry cutoff: {error}")))
}

/// Run one bounded expiry batch outside a receipt-application transaction.
///
/// Startup invokes this repeatedly only after semantic validation; runtime receipt
/// application invokes it once inside its own transaction.
pub(crate) async fn cleanup_expired_receipt_markers(
    store: &mut AgentStore,
    applied_at: &str,
) -> Result<u64, sqlx::Error> {
    let cutoff = applied_receipt_expiry_cutoff(applied_at)?;
    let mut tx = store.write().await?;
    let deleted = delete_expired_receipt_markers(&mut *tx, &cutoff).await?;
    tx.commit().await?;
    Ok(deleted)
}

/// Delete at most one indexed batch of expired Applied Receipt Records.
pub(crate) async fn delete_expired_receipt_markers<'e, E>(
    executor: E,
    cutoff: &str,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = Sqlite>,
{
    Ok(sqlx::query(
        "DELETE FROM report_receipts WHERE report_id IN (SELECT report_id FROM report_receipts WHERE applied_at < ? ORDER BY applied_at, report_id LIMIT ?)",
    )
    .bind(cutoff)
    .bind(APPLIED_RECEIPT_EXPIRY_BATCH_SIZE)
    .execute(executor)
    .await?
    .rows_affected())
}

/// Return the Agent-local application time in canonical UTC form.
pub(crate) fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("zero nanoseconds is valid")
        .format(&time::format_description::well_known::Rfc3339)
        .expect("UTC timestamp is valid")
}

async fn read_pragmas(connection: &mut SqliteConnection) -> Result<SqlitePragmas, sqlx::Error> {
    let foreign_keys = sqlx::query_scalar::<_, i64>("PRAGMA foreign_keys")
        .fetch_one(&mut *connection)
        .await?
        != 0;
    let journal_mode = sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
        .fetch_one(&mut *connection)
        .await?;
    let busy_timeout_ms = sqlx::query_scalar::<_, i64>("PRAGMA busy_timeout")
        .fetch_one(&mut *connection)
        .await?
        .max(0) as u64;
    let synchronous = sqlx::query_scalar::<_, i64>("PRAGMA synchronous")
        .fetch_one(&mut *connection)
        .await?;

    Ok(SqlitePragmas {
        foreign_keys,
        journal_mode: if journal_mode.eq_ignore_ascii_case("wal") {
            JournalMode::Wal
        } else {
            JournalMode::Other
        },
        busy_timeout_ms,
        synchronous,
    })
}

async fn verify_integrity(connection: &mut SqliteConnection) -> Result<(), AgentDatabaseError> {
    let result = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_one(&mut *connection)
        .await
        .map_err(AgentDatabaseError::IntegrityQuery)?;
    if result != "ok" {
        return Err(AgentDatabaseError::IntegrityFailed(result));
    }
    if sqlx::query("PRAGMA foreign_key_check")
        .fetch_optional(&mut *connection)
        .await
        .map_err(AgentDatabaseError::IntegrityQuery)?
        .is_some()
    {
        return Err(AgentDatabaseError::IntegrityFailed(
            "foreign key violations are present".into(),
        ));
    }

    for table in REQUIRED_TABLES {
        let exists = sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_optional(&mut *connection)
            .await
            .map_err(AgentDatabaseError::IntegrityQuery)?
            .is_some();
        if !exists {
            return Err(AgentDatabaseError::IntegrityFailed(format!(
                "required table {table:?} is missing"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn config(path: &Path) -> AgentDatabaseConfig {
        AgentDatabaseConfig::new(path).with_busy_timeout(Duration::from_millis(1_234))
    }

    #[cfg(unix)]
    #[test]
    fn runtime_lock_is_exclusive_and_releases_with_the_file_handle() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempdir().unwrap();
        let database = directory.path().join("agent.db");
        let first = AgentRuntimeLock::acquire(&database).unwrap();
        assert_eq!(first.path(), AgentRuntimeLock::path_for(&database));
        assert_eq!(
            std::fs::metadata(first.path()).unwrap().mode() & 0o777,
            0o600
        );
        assert!(matches!(
            AgentRuntimeLock::acquire(&database),
            Err(AgentRuntimeLockError::AlreadyOwned { .. })
        ));
        drop(first);
        let second = AgentRuntimeLock::acquire(&database).unwrap();
        drop(second);
    }

    #[cfg(unix)]
    #[test]
    fn runtime_lock_rejects_unsafe_existing_artifacts() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().unwrap();
        let database = directory.path().join("agent.db");
        let lock_path = AgentRuntimeLock::path_for(&database);
        std::fs::write(&lock_path, b"").unwrap();
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let error = AgentRuntimeLock::acquire(&database).unwrap_err();
        assert!(
            matches!(error, AgentRuntimeLockError::Unsafe { .. }),
            "{error:?}"
        );

        std::fs::remove_file(&lock_path).unwrap();
        std::fs::create_dir(&lock_path).unwrap();
        assert!(matches!(
            AgentRuntimeLock::acquire(&database),
            Err(AgentRuntimeLockError::Unsafe { .. }) | Err(AgentRuntimeLockError::Open { .. })
        ));

        std::fs::remove_dir(&lock_path).unwrap();
        let hard_link_target = directory.path().join("lock-hard-link-target");
        std::fs::write(&hard_link_target, b"").unwrap();
        std::fs::hard_link(&hard_link_target, &lock_path).unwrap();
        assert!(matches!(
            AgentRuntimeLock::acquire(&database),
            Err(AgentRuntimeLockError::Unsafe { .. })
        ));

        std::fs::remove_file(&lock_path).unwrap();
        let target = directory.path().join("lock-target");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();
        assert!(matches!(
            AgentRuntimeLock::acquire(&database),
            Err(AgentRuntimeLockError::Open { .. }) | Err(AgentRuntimeLockError::Unsafe { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn runtime_lock_rejects_database_path_aliases() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("agent.db");
        std::fs::write(&database, b"").unwrap();

        let symlink = directory.path().join("symlink.db");
        std::os::unix::fs::symlink(&database, &symlink).unwrap();
        assert!(matches!(
            AgentRuntimeLock::acquire(&symlink),
            Err(AgentRuntimeLockError::Unsafe { .. })
        ));

        let hard_link = directory.path().join("hard-link.db");
        std::fs::hard_link(&database, &hard_link).unwrap();
        assert!(matches!(
            AgentRuntimeLock::acquire(&database),
            Err(AgentRuntimeLockError::Unsafe { .. })
        ));
        assert!(matches!(
            AgentRuntimeLock::acquire(&hard_link),
            Err(AgentRuntimeLockError::Unsafe { .. })
        ));
    }

    #[test]
    fn runtime_lock_accepts_fresh_bare_relative_database_path() {
        let database = format!("platpulse-agent-test-{}.db", uuid::Uuid::new_v4());
        let lock_path = format!("{database}.lock");
        let lock = AgentRuntimeLock::acquire(&database).unwrap();
        assert!(lock.path().ends_with(&lock_path));
        drop(lock);
        std::fs::remove_file(&lock_path).unwrap();
    }

    #[tokio::test]
    async fn explicitly_shared_write_permit_serializes_store_connections() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("agent.db");
        let permit = AgentStoreWritePermit::new();
        let mut first = AgentStore::open_with_write_permit(config(&database), permit.clone())
            .await
            .unwrap();
        let mut second = AgentStore::open_with_write_permit(config(&database), permit)
            .await
            .unwrap();
        let held = first.write().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), second.write())
                .await
                .is_err()
        );
        held.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), second.write())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_dropped_write_rolls_back_and_releases_the_permit() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("agent.db");
        let permit = AgentStoreWritePermit::new();
        let mut first = AgentStore::open_with_write_permit(config(&database), permit.clone())
            .await
            .unwrap();
        let mut second = AgentStore::open_with_write_permit(config(&database), permit)
            .await
            .unwrap();

        let mut abandoned = first.write().await.unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, updated_at) VALUES (1, 'now')")
            .execute(&mut *abandoned)
            .await
            .unwrap();
        drop(abandoned);

        let mut next = tokio::time::timeout(Duration::from_secs(1), second.write())
            .await
            .expect("dropping the write releases the permit")
            .unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_state")
            .fetch_one(&mut *next)
            .await
            .unwrap();
        assert_eq!(rows, 0, "dropping the write rolls it back");
        next.commit().await.unwrap();
    }

    #[tokio::test]
    async fn default_store_connections_do_not_share_hidden_write_permits() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("agent.db");
        let first = AgentStore::open(config(&database)).await.unwrap();
        let second = AgentStore::open(config(&database)).await.unwrap();
        let held = first.write_permit.acquire().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), second.write_permit.acquire())
                .await
                .is_ok()
        );
        drop(held);
    }

    #[tokio::test]
    async fn fresh_database_runs_all_agent_migrations_and_required_pragmas() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut store = AgentStore::open(config(&path)).await.unwrap();

        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
        assert_eq!(store.pragmas().await.unwrap().busy_timeout_ms, 1_234);
        assert!(store.pragmas().await.unwrap().satisfy_requirements());
    }

    #[tokio::test]
    async fn store_file_is_restricted_to_the_agent_user() {
        // Design §12: the state DB must only allow the Agent OS user to
        // read; opening the store pins the file to 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let directory = tempdir().unwrap();
            let path = directory.path().join("agent.db");
            let store = AgentStore::open(config(&path)).await.unwrap();
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o600,
                "Agent Store file must be 0600"
            );
            store.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn reopening_preserves_the_migrated_database() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut store = AgentStore::open(config(&path)).await.unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, updated_at) VALUES (1, 'now')")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        let mut reopened = AgentStore::open(config(&path)).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_state")
            .fetch_one(reopened.connection())
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            reopened.schema_version().await.unwrap(),
            AGENT_SCHEMA_VERSION
        );
    }

    #[tokio::test]
    async fn opening_a_previous_schema_applies_the_forward_migration() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let options = sqlite_options(&config(&path));
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        migrations_through(1)
            .run_direct(&mut connection)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
                .fetch_one(&mut connection)
                .await
                .unwrap(),
            1
        );
        connection.close().await.unwrap();

        let mut store = AgentStore::open(config(&path)).await.unwrap();
        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
    }

    /// A connection migrated only through `version`, so the next open applies the rest.
    async fn connection_at_schema(path: &Path, version: i64) -> SqliteConnection {
        let options = sqlite_options(&config(path));
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        migrations_through(version)
            .run_direct(&mut connection)
            .await
            .unwrap();
        connection
    }

    /// The recorded Durable Spool policy as (max_bytes, max_age_seconds, preflush_bytes).
    async fn spool_policy(connection: &mut SqliteConnection) -> (i64, i64, i64) {
        sqlx::query_as(
            "SELECT max_bytes, max_age_seconds, preflush_bytes
             FROM spool_state WHERE singleton = 1",
        )
        .fetch_one(connection)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn spool_capacity_migration_aligns_the_previous_default_to_the_shipped_one() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut connection = connection_at_schema(&path, 17).await;
        assert_eq!(
            spool_policy(&mut connection).await,
            (67108864, 86400, 50331648)
        );
        connection.close().await.unwrap();

        // 0018 moves only a row that still carries the previous default, so a Store
        // that never configured a capacity adopts the shipped 512 MiB policy.
        let mut store = AgentStore::open(config(&path)).await.unwrap();
        assert_eq!(
            spool_policy(store.connection()).await,
            (536870912, 86400, 402653184)
        );
        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
    }

    #[tokio::test]
    async fn boot_schema_migration_keeps_written_values_and_refuses_dead_ones() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut connection = connection_at_schema(&path, 19).await;
        sqlx::query(
            "INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, pending_transition, pending_previous_boot_id, shutdown_state, shutdown_updated_at, updated_at)
             VALUES (1, 'agent', 1, 'boot', 0, 1, 'drained_pending', 'drained_previous', 'previous', 'stopping', 'at', 'at')",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        connection.close().await.unwrap();

        let mut store = AgentStore::open(config(&path)).await.unwrap();
        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
        let state: (String, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT boot_state, pending_transition, pending_previous_boot_id, shutdown_state FROM agent_state WHERE singleton = 1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(
            state,
            (
                "drained_pending".to_owned(),
                Some("drained_previous".to_owned()),
                Some("previous".to_owned()),
                "running".to_owned(),
            )
        );
        for dead in [
            "UPDATE agent_state SET pending_transition = 'closing'",
            "UPDATE agent_state SET shutdown_state = 'stopping'",
        ] {
            assert!(
                sqlx::query(dead).execute(store.connection()).await.is_err(),
                "{dead} must be refused"
            );
        }
        let remaining: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE name IN ('agent_boots', 'agent_state_shutdown_idx') ORDER BY name",
        )
        .fetch_all(store.connection())
        .await
        .unwrap();
        assert_eq!(remaining, vec!["agent_state_shutdown_idx".to_owned()]);
    }

    #[tokio::test]
    async fn spool_capacity_migration_leaves_a_configured_capacity_untouched() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut connection = connection_at_schema(&path, 17).await;
        sqlx::query(
            "UPDATE spool_state SET max_bytes = 33554432, preflush_bytes = 25165824
             WHERE singleton = 1",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        connection.close().await.unwrap();

        // An operator capacity is not the shipped default, so 0018 must not rewrite it.
        let mut store = AgentStore::open(config(&path)).await.unwrap();
        assert_eq!(
            spool_policy(store.connection()).await,
            (33554432, 86400, 25165824)
        );
        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
    }

    #[tokio::test]
    async fn receipt_archive_migration_streams_valid_legacy_receipts() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let options = sqlite_options(&config(&path));
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        migrations_through(12)
            .run_direct(&mut connection)
            .await
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/receipt_v1_accepted.json"
        ))
        .unwrap();
        let applied_at = now_rfc3339();
        for index in 1..=300_u128 {
            let report_id = uuid::Uuid::from_u128(index).to_string();
            let mut receipt = receipt.clone();
            receipt["report_id"] = serde_json::Value::String(report_id.clone());
            let body = serde_json::to_vec(&serde_json::json!({ "receipt": receipt })).unwrap();
            sqlx::query("INSERT INTO report_receipts (report_id, report_body_sha256, disposition, receipt_body, applied_at) VALUES (?, ?, 'accepted', ?, ?)")
                .bind(report_id)
                .bind("0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
                .bind(body)
                .bind(&applied_at)
                .execute(&mut connection)
                .await
                .unwrap();
        }
        connection.close().await.unwrap();

        let mut store = AgentStore::open(config(&path)).await.unwrap();
        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            300
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM pragma_table_info('report_receipts') WHERE name='receipt_body'",
            )
            .fetch_one(store.connection())
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT [notnull] FROM pragma_table_info('report_receipts') WHERE name='report_id'",
            )
            .fetch_one(store.connection())
            .await
            .unwrap(),
            1
        );
        assert!(
            sqlx::query(
                "INSERT INTO report_receipts (report_id, report_body_sha256, disposition, applied_at) VALUES (?, ?, 'invalid', ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind("0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
            .bind(&applied_at)
            .execute(store.connection())
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn invalid_legacy_receipt_leaves_legacy_schema_untouched() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let options = sqlite_options(&config(&path));
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        migrations_through(2)
            .run_direct(&mut connection)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO report_receipts (report_id, report_body_sha256, disposition, receipt_body, applied_at) VALUES (?, ?, 'accepted', ?, ?)",
        )
        .bind("0195f2a1-0003-4003-8003-000000000003")
        .bind("0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
        .bind(br#"{"receipt":{}}"# as &[u8])
        .bind(now_rfc3339())
        .execute(&mut connection)
        .await
        .unwrap();
        connection.close().await.unwrap();

        assert!(matches!(
            AgentStore::open(config(&path)).await,
            Err(AgentDatabaseError::LegacyReceiptValidation { .. })
        ));

        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM pragma_table_info('report_receipts') WHERE name='receipt_body'",
            )
            .fetch_one(&mut connection)
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
                .fetch_one(&mut connection)
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn a_changed_applied_migration_fails_before_store_is_returned() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut store = AgentStore::open(config(&path)).await.unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum = zeroblob(48) WHERE version = 1")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        let error = match AgentStore::open(config(&path)).await {
            Ok(_) => panic!("tampered migration should fail"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentDatabaseError::Migration(_)));
    }

    #[tokio::test]
    async fn missing_required_table_fails_integrity_startup_check() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut store = AgentStore::open(config(&path)).await.unwrap();
        sqlx::query("DROP TABLE reports")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        let error = match AgentStore::open(config(&path)).await {
            Ok(_) => panic!("missing required table should fail"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentDatabaseError::IntegrityFailed(_)));
    }

    #[tokio::test]
    async fn delivery_order_migration_upgrades_schema_21_to_22_and_preserves_reports() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let mut connection = connection_at_schema(&path, 21).await;
        sqlx::query(
            "INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, in_flight, created_at) VALUES (?, 1, ?, 1, ?, ?, ?, 2, 0, ?)",
        )
        .bind("0195f2a1-0052-4052-8052-000000000052")
        .bind("0195f2a1-0053-4053-8053-000000000053")
        .bind("2026-08-12T09:30:00Z")
        .bind(b"{}".to_vec())
        .bind("0x0000000000000000000000000000000000000000000000000000000000000000")
        .bind("2026-08-12T09:30:00Z")
        .execute(&mut connection)
        .await
        .unwrap();
        connection.close().await.unwrap();

        let mut store = AgentStore::open(config(&path)).await.unwrap();
        assert_eq!(store.schema_version().await.unwrap(), AGENT_SCHEMA_VERSION);
        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='reports' AND name IN ('reports_delivery_idx', 'reports_boot_delivery_idx') ORDER BY name",
        )
        .fetch_all(store.connection())
        .await
        .unwrap();
        assert_eq!(
            indexes,
            vec![
                "reports_boot_delivery_idx".to_owned(),
                "reports_delivery_idx".to_owned(),
            ]
        );
        let preserved: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM reports WHERE report_id = '0195f2a1-0052-4052-8052-000000000052'",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(preserved, 1);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn shared_write_permit_runs_integrity_check_only_once() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent.db");
        let permit = AgentStoreWritePermit::new();

        for _ in 0..5 {
            let store = AgentStore::open_with_write_permit(config(&path), permit.clone())
                .await
                .unwrap();
            store.close().await.unwrap();
        }
        assert_eq!(permit.test_integrity_checks(), 1);

        let fresh_permit = AgentStoreWritePermit::new();
        let store = AgentStore::open_with_write_permit(config(&path), fresh_permit.clone())
            .await
            .unwrap();
        store.close().await.unwrap();
        assert_eq!(fresh_permit.test_integrity_checks(), 1);
    }
}
