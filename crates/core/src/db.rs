use crate::config::get_platforms_config;
use crate::utils::{get_project_root, now_local_str};
use fs2::FileExt;
use rusqlite::{backup::Backup, params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;
use url::Url;

pub const CURRENT_SCHEMA_VERSION: i64 = 11;
pub const SQLITE_BUSY_TIMEOUT_SECS: u64 = 300;

// Lock ordering invariant: always acquire DB_MIGRATION_LOCK before any DB flock;
// callers inside exclusive_db_operation must never invoke run_migrations or init_db.
static DB_MIGRATION_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static INITIALIZED_DB_FILES: OnceLock<Mutex<HashMap<PathBuf, (u64, u64)>>> = OnceLock::new();

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

fn is_db_initialized_cached(path: &Path) -> bool {
    let Some(id) = file_identity(path) else {
        return false;
    };
    let map = INITIALIZED_DB_FILES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    map.get(path).copied() == Some(id)
}

fn mark_db_initialized(path: &Path) {
    if let Some(id) = file_identity(path) {
        let mut map = INITIALIZED_DB_FILES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        map.insert(path.to_path_buf(), id);
    }
}

pub fn invalidate_db_initialized_cache(path: &Path) {
    let mut map = INITIALIZED_DB_FILES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    map.remove(path);
}

thread_local! {
    static CURRENT_EXCLUSIVE_PATHS: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
}

struct ExclusivePathGuard {
    path: PathBuf,
    lock_file: File,
}

impl ExclusivePathGuard {
    fn enter(path: PathBuf, lock_file: File) -> Self {
        CURRENT_EXCLUSIVE_PATHS.with(|set| {
            set.borrow_mut().insert(path.clone());
        });
        Self { path, lock_file }
    }
}

impl Drop for ExclusivePathGuard {
    fn drop(&mut self) {
        CURRENT_EXCLUSIVE_PATHS.with(|set| {
            set.borrow_mut().remove(&self.path);
        });
        let _ = self.lock_file.unlock();
    }
}

#[derive(Debug, Error)]
pub enum DbError {
    #[error("storage coordination error: {0}")]
    Coordination(String),
    #[error("database busy, retry")]
    Busy,
    #[error(transparent)]
    IncompleteRollback(#[from] crate::sync::IncompleteRollback),
    #[error("schema version {found} is newer than supported {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Resolves the SQLite database path without creating parent directories or files.
pub fn resolve_db_path(custom_path: Option<&Path>) -> PathBuf {
    if let Some(p) = custom_path {
        return p.to_path_buf();
    }
    if let Ok(env_path) = env::var("JOB_APPLIER_DB_PATH") {
        return PathBuf::from(env_path);
    }
    get_project_root().join("data").join("job_applier.db")
}

pub fn get_db_path(custom_path: Option<&Path>) -> PathBuf {
    let path = resolve_db_path(custom_path);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    path
}

/// Opens an existing SQLite database file read-only without creating missing
/// directories, lock files, or database files.
pub fn get_existing_readonly_connection(
    custom_path: Option<&Path>,
    timeout: Duration,
) -> Result<Connection, DbError> {
    let path = resolve_db_path(custom_path);
    let meta = fs::metadata(&path)?;
    if !meta.is_file() {
        return Err(DbError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("database path is not a regular file: {}", path.display()),
        )));
    }
    let conn = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(timeout)?;
    Ok(conn)
}

fn operation_lock_path(db_path: &Path) -> PathBuf {
    let fname = db_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("job_applier.db");
    db_path.with_file_name(format!(".{fname}.operation.lock"))
}

fn is_exclusive_owned(path: &Path) -> bool {
    CURRENT_EXCLUSIVE_PATHS.with(|set| set.borrow().contains(path))
}

fn acquire_flock(file: &File, exclusive: bool, timeout: Duration) -> Result<(), DbError> {
    let deadline = Instant::now() + timeout;
    loop {
        let locked = if exclusive {
            FileExt::try_lock_exclusive(file).is_ok()
        } else {
            FileExt::try_lock_shared(file).is_ok()
        };
        if locked {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(DbError::Busy);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Fences all participating DB connections while a database pathname is replaced.
pub fn exclusive_db_operation<F, T>(
    custom_path: Option<&Path>,
    timeout: Duration,
    op: F,
) -> Result<T, DbError>
where
    F: FnOnce() -> Result<T, DbError>,
{
    exclusive_db_operation_inner(custom_path, timeout, true, op)
}

/// Runs recovery cleanup while excluding DB users, even while publication markers exist.
pub fn exclusive_db_operation_for_recovery_cleanup<F, T>(
    custom_path: Option<&Path>,
    timeout: Duration,
    op: F,
) -> Result<T, DbError>
where
    F: FnOnce() -> Result<T, DbError>,
{
    exclusive_db_operation_inner(custom_path, timeout, false, op)
}

fn exclusive_db_operation_inner<F, T>(
    custom_path: Option<&Path>,
    timeout: Duration,
    check_recovery: bool,
    op: F,
) -> Result<T, DbError>
where
    F: FnOnce() -> Result<T, DbError>,
{
    let path = get_db_path(custom_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(operation_lock_path(&path))?;

    acquire_flock(&lock_file, true, timeout)?;
    let _guard = ExclusivePathGuard::enter(path.clone(), lock_file);
    invalidate_db_initialized_cache(&path);
    if check_recovery {
        crate::sync::ensure_publication_recovery_complete_for_database(
            &get_project_root(),
            path.parent().unwrap_or_else(|| Path::new(".")),
        )
        .map_err(|error| DbError::Coordination(error.to_string()))?;
    }

    let result = op();
    invalidate_db_initialized_cache(&path);
    result
}

/// SQLite connection holding a shared operation flock for its lifetime.
pub struct CoordinatedConnection {
    conn: Option<Connection>,
    lock_file: Option<File>,
}

impl Deref for CoordinatedConnection {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("connection is live until drop")
    }
}

impl DerefMut for CoordinatedConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("connection is live until drop")
    }
}

impl Drop for CoordinatedConnection {
    fn drop(&mut self) {
        drop(self.conn.take());
        if let Some(file) = self.lock_file.take() {
            let _ = file.unlock();
        }
    }
}

pub fn get_connection(custom_path: Option<&Path>) -> Result<CoordinatedConnection, DbError> {
    get_connection_with_timeout(custom_path, Duration::from_secs(SQLITE_BUSY_TIMEOUT_SECS))
}

pub fn get_connection_with_timeout(
    custom_path: Option<&Path>,
    timeout: Duration,
) -> Result<CoordinatedConnection, DbError> {
    let path = get_db_path(custom_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let recovery_check = || {
        crate::sync::ensure_publication_recovery_complete_for_database(
            &get_project_root(),
            path.parent().unwrap_or_else(|| Path::new(".")),
        )
        .map_err(|error| DbError::Coordination(error.to_string()))
    };

    let lock_file = if is_exclusive_owned(&path) {
        None
    } else {
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(operation_lock_path(&path))?;
        acquire_flock(&f, false, timeout)?;
        Some(f)
    };
    recovery_check()?;

    let conn = Connection::open(&path)?;
    conn.busy_timeout(timeout)?;
    if is_db_initialized_cached(&path) {
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -16000;
             PRAGMA mmap_size = 268435456;
             PRAGMA temp_store = MEMORY;",
        )?;
    } else {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -16000;
             PRAGMA mmap_size = 268435456;
             PRAGMA temp_store = MEMORY;",
        )?;
    }

    Ok(CoordinatedConnection {
        conn: Some(conn),
        lock_file,
    })
}

/// Takes an atomic online snapshot of the live SQLite database (including WAL).
pub fn backup_db(target_path: &Path, custom_path: Option<&Path>) -> Result<PathBuf, DbError> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let src = get_connection(custom_path)?;
    let mut dst = Connection::open(target_path)?;
    {
        let backup = Backup::new(&src, &mut dst)?;
        backup.run_to_completion(100, Duration::from_millis(25), None)?;
    }
    Ok(target_path.to_path_buf())
}

pub fn get_schema_version(custom_path: Option<&Path>) -> Result<i64, DbError> {
    let conn = get_connection(custom_path)?;
    let has_migrations: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migrations';",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    if !has_migrations {
        let has_apps: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='applications';",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        return Ok(if has_apps { 1 } else { 0 });
    }

    let ver: Option<i64> =
        conn.query_row("SELECT MAX(version) FROM schema_migrations;", [], |r| {
            r.get(0)
        })?;
    Ok(ver.unwrap_or(0))
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, DbError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table});"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(cols)
}

fn migration_1_baseline(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS applications (
            id TEXT PRIMARY KEY,
            company TEXT NOT NULL,
            title TEXT NOT NULL,
            job_url TEXT NOT NULL,
            platform TEXT NOT NULL DEFAULT 'Generic',
            status TEXT NOT NULL DEFAULT 'pending',
            submission_type TEXT NOT NULL DEFAULT 'manual',
            folder_name TEXT NOT NULL,
            cv_filename TEXT DEFAULT '',
            has_cover_letter INTEGER DEFAULT 0,
            proof_screenshot TEXT DEFAULT '',
            notes TEXT DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_apps_status ON applications(status);
        CREATE INDEX IF NOT EXISTS idx_apps_url ON applications(job_url);
        CREATE TABLE IF NOT EXISTS processed_jobs (
            job_url TEXT PRIMARY KEY,
            app_id TEXT,
            processed_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

fn migration_2_automation(conn: &Connection) -> Result<(), DbError> {
    let app_cols = table_columns(conn, "applications")?;
    if !app_cols.contains("has_artifacts") {
        conn.execute(
            "ALTER TABLE applications ADD COLUMN has_artifacts INTEGER DEFAULT 1;",
            [],
        )?;
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_jobs (
            id TEXT PRIMARY KEY,
            app_id TEXT NOT NULL,
            adapter TEXT NOT NULL DEFAULT 'generic',
            adapter_version TEXT NOT NULL DEFAULT '1.0.0',
            state TEXT NOT NULL DEFAULT 'ready',
            priority INTEGER NOT NULL DEFAULT 0,
            lease_owner TEXT,
            lease_expires_at TEXT,
            fencing_generation INTEGER NOT NULL DEFAULT 0,
            checkpoint TEXT,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            error_code TEXT,
            error_message TEXT,
            is_cancelled INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY (app_id) REFERENCES applications(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_jobs_state_prio ON automation_jobs(state, priority DESC, created_at ASC);
        CREATE INDEX IF NOT EXISTS idx_jobs_app_id ON automation_jobs(app_id);
        CREATE INDEX IF NOT EXISTS idx_jobs_lease ON automation_jobs(lease_owner, lease_expires_at);

        CREATE TABLE IF NOT EXISTS application_attempts (
            id TEXT PRIMARY KEY,
            job_id TEXT NOT NULL,
            app_id TEXT NOT NULL,
            attempt_number INTEGER NOT NULL DEFAULT 1,
            profile_snapshot TEXT,
            resume_snapshot TEXT,
            artifact_revisions TEXT,
            submit_intent_at TEXT,
            outcome TEXT,
            confirmation_evidence TEXT,
            error_details TEXT,
            is_ambiguous INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            completed_at TEXT,
            FOREIGN KEY (job_id) REFERENCES automation_jobs(id) ON DELETE CASCADE,
            FOREIGN KEY (app_id) REFERENCES applications(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_attempts_job ON application_attempts(job_id);
        CREATE INDEX IF NOT EXISTS idx_attempts_app ON application_attempts(app_id);

        CREATE TABLE IF NOT EXISTS automation_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id TEXT,
            app_id TEXT,
            event_type TEXT NOT NULL,
            level TEXT NOT NULL DEFAULT 'INFO',
            step TEXT NOT NULL DEFAULT '',
            message TEXT NOT NULL,
            details_json TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_events_job_id ON automation_events(job_id);
        CREATE INDEX IF NOT EXISTS idx_events_created ON automation_events(created_at);

        CREATE TABLE IF NOT EXISTS approved_answers (
            id TEXT PRIMARY KEY,
            question_key TEXT NOT NULL,
            answer_value TEXT NOT NULL,
            provenance TEXT NOT NULL DEFAULT 'profile',
            sensitivity_class TEXT NOT NULL DEFAULT 'standard',
            scope TEXT NOT NULL DEFAULT 'global',
            approval_status TEXT NOT NULL DEFAULT 'approved',
            revision INTEGER NOT NULL DEFAULT 1,
            expires_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_answers_key_scope ON approved_answers(question_key, scope);

        CREATE TABLE IF NOT EXISTS runtime_control (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            is_paused INTEGER NOT NULL DEFAULT 0,
            is_stopped INTEGER NOT NULL DEFAULT 0,
            manual_takeover_owner TEXT,
            manual_takeover_expires_at TEXT,
            is_waiting_for_code INTEGER NOT NULL DEFAULT 0,
            pending_verification_code TEXT,
            browser_active INTEGER NOT NULL DEFAULT 0,
            browser_url TEXT,
            browser_page_text TEXT,
            browser_is_closed INTEGER NOT NULL DEFAULT 1,
            browser_updated_at TEXT,
            browser_job_id TEXT,
            browser_session_generation INTEGER,
            browser_shutdown_generation INTEGER,
            updated_at TEXT NOT NULL
        );
        INSERT OR IGNORE INTO runtime_control (id, is_paused, is_stopped, updated_at)
        VALUES (1, 0, 0, datetime('now'));

        CREATE TABLE IF NOT EXISTS notification_outbox (
            id TEXT PRIMARY KEY,
            dedup_key TEXT UNIQUE,
            status TEXT NOT NULL DEFAULT 'pending',
            category TEXT NOT NULL,
            urgency TEXT NOT NULL DEFAULT 'normal',
            title TEXT NOT NULL,
            message TEXT NOT NULL,
            url TEXT,
            payload_json TEXT,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            created_at TEXT NOT NULL,
            sent_at TEXT,
            next_retry_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_outbox_status ON notification_outbox(status, created_at);",
    )?;
    let outbox_cols = table_columns(conn, "notification_outbox")?;
    if !outbox_cols.contains("next_retry_at") {
        conn.execute(
            "ALTER TABLE notification_outbox ADD COLUMN next_retry_at TEXT;",
            [],
        )?;
    }
    ensure_runtime_control_columns(conn)?;
    Ok(())
}

fn migration_3_notifications(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS notifications (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            notification_id TEXT UNIQUE NOT NULL,
            job_id TEXT,
            app_id TEXT,
            event_id INTEGER,
            category TEXT NOT NULL,
            severity TEXT NOT NULL DEFAULT 'info',
            title TEXT NOT NULL,
            message TEXT NOT NULL,
            url TEXT,
            details_json TEXT,
            acknowledged INTEGER NOT NULL DEFAULT 0,
            acknowledged_at TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_notifications_id ON notifications(id);
        CREATE INDEX IF NOT EXISTS idx_notifications_ack ON notifications(acknowledged, created_at);
        CREATE INDEX IF NOT EXISTS idx_notifications_job ON notifications(job_id);",
    )?;
    Ok(())
}

fn migration_4_adapter_safety_controls(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS adapter_controls (
            adapter_name TEXT PRIMARY KEY,
            is_enabled INTEGER NOT NULL DEFAULT 0,
            confirmed_canary_count INTEGER NOT NULL DEFAULT 0,
            min_interval_seconds INTEGER NOT NULL DEFAULT 300,
            max_daily_submissions INTEGER NOT NULL DEFAULT 5,
            last_submission_at TEXT,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS adapter_canaries (
            id TEXT PRIMARY KEY,
            adapter_name TEXT NOT NULL,
            job_id TEXT NOT NULL,
            app_id TEXT NOT NULL,
            approved_by TEXT NOT NULL,
            confirmation_evidence TEXT NOT NULL,
            created_at TEXT NOT NULL,
            FOREIGN KEY (adapter_name) REFERENCES adapter_controls(adapter_name)
        );
        CREATE INDEX IF NOT EXISTS idx_canaries_adapter ON adapter_canaries(adapter_name, created_at);",
    )?;
    let now = now_local_str();
    for name in ["greenhouse", "lever", "ashby", "generic"] {
        conn.execute(
            "INSERT OR IGNORE INTO adapter_controls (
                adapter_name, is_enabled, confirmed_canary_count, min_interval_seconds,
                max_daily_submissions, last_submission_at, updated_at
             ) VALUES (?1, 0, 0, 300, 5, NULL, ?2);",
            params![name, now],
        )?;
    }
    Ok(())
}

fn migration_5_observability(conn: &Connection) -> Result<(), DbError> {
    let event_cols = table_columns(conn, "automation_events")?;
    for (col, def) in [
        ("attempt_id", "TEXT"),
        ("event_key", "TEXT"),
        ("attempt_number", "INTEGER"),
        ("worker_id", "TEXT"),
        ("lease_generation", "INTEGER"),
        ("browser_job_id", "TEXT"),
        ("from_state", "TEXT"),
        ("to_state", "TEXT"),
        ("outcome_code", "TEXT"),
        ("redaction_version", "INTEGER NOT NULL DEFAULT 1"),
    ] {
        if !event_cols.contains(col) {
            conn.execute(
                &format!("ALTER TABLE automation_events ADD COLUMN {col} {def};"),
                [],
            )?;
        }
    }
    conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_events_attempt_key
         ON automation_events(attempt_id, event_key)
         WHERE attempt_id IS NOT NULL AND event_key IS NOT NULL;",
        [],
    )?;

    let attempt_cols = table_columns(conn, "application_attempts")?;
    for (col, def) in [
        ("started_at", "TEXT"),
        ("worker_id", "TEXT"),
        ("lease_generation", "INTEGER"),
        ("browser_job_id", "TEXT"),
        ("last_event_id", "INTEGER"),
        ("redacted_error_code", "TEXT"),
    ] {
        if !attempt_cols.contains(col) {
            conn.execute(
                &format!("ALTER TABLE application_attempts ADD COLUMN {col} {def};"),
                [],
            )?;
        }
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_job_status (
            job_id TEXT PRIMARY KEY,
            app_id TEXT NOT NULL,
            attempt_id TEXT,
            attempt_number INTEGER,
            state TEXT NOT NULL DEFAULT 'ready',
            step TEXT NOT NULL DEFAULT '',
            outcome TEXT,
            last_event_id INTEGER,
            worker_id TEXT,
            lease_generation INTEGER,
            browser_job_id TEXT,
            submit_intent_at TEXT,
            started_at TEXT,
            completed_at TEXT,
            updated_at TEXT NOT NULL,
            FOREIGN KEY (job_id) REFERENCES automation_jobs(id) ON DELETE CASCADE,
            FOREIGN KEY (app_id) REFERENCES applications(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_job_status_app ON automation_job_status(app_id, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_job_status_state ON automation_job_status(state, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_job_status_event ON automation_job_status(last_event_id);",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO automation_job_status (
            job_id, app_id, state, step, outcome, worker_id, lease_generation, updated_at
         )
         SELECT j.id, j.app_id, j.state, COALESCE(j.checkpoint, ''),
                CASE WHEN j.state IN ('applied','failed_permanent','skipped','site_changed','ambiguous_submission')
                     THEN j.state ELSE NULL END,
                j.lease_owner, j.fencing_generation, j.updated_at
         FROM automation_jobs j;",
        [],
    )?;
    conn.execute(
        "UPDATE automation_job_status
         SET attempt_id = (
                 SELECT aa.id FROM application_attempts aa
                 WHERE aa.job_id = automation_job_status.job_id
                 ORDER BY aa.attempt_number DESC, aa.created_at DESC LIMIT 1
             ),
             attempt_number = (
                 SELECT aa.attempt_number FROM application_attempts aa
                 WHERE aa.job_id = automation_job_status.job_id
                 ORDER BY aa.attempt_number DESC, aa.created_at DESC LIMIT 1
             ),
             submit_intent_at = (
                 SELECT aa.submit_intent_at FROM application_attempts aa
                 WHERE aa.job_id = automation_job_status.job_id
                 ORDER BY aa.attempt_number DESC, aa.created_at DESC LIMIT 1
             ),
             started_at = (
                 SELECT COALESCE(aa.started_at, aa.created_at) FROM application_attempts aa
                 WHERE aa.job_id = automation_job_status.job_id
                 ORDER BY aa.attempt_number DESC, aa.created_at DESC LIMIT 1
             ),
             completed_at = (
                 SELECT aa.completed_at FROM application_attempts aa
                 WHERE aa.job_id = automation_job_status.job_id
                 ORDER BY aa.attempt_number DESC, aa.created_at DESC LIMIT 1
             )
         WHERE EXISTS (
             SELECT 1 FROM application_attempts aa
             WHERE aa.job_id = automation_job_status.job_id
         );",
        [],
    )?;
    Ok(())
}

fn migration_6_browser_session_fencing(conn: &Connection) -> Result<(), DbError> {
    let cols = table_columns(conn, "runtime_control")?;
    if !cols.contains("browser_session_generation") {
        conn.execute(
            "ALTER TABLE runtime_control ADD COLUMN browser_session_generation INTEGER;",
            [],
        )?;
    }
    Ok(())
}

fn migration_7_browser_shutdown_signal(conn: &Connection) -> Result<(), DbError> {
    let cols = table_columns(conn, "runtime_control")?;
    if !cols.contains("browser_shutdown_generation") {
        conn.execute(
            "ALTER TABLE runtime_control ADD COLUMN browser_shutdown_generation INTEGER;",
            [],
        )?;
    }
    Ok(())
}

fn migration_9_worker_quiescence_acknowledgements(conn: &Connection) -> Result<(), DbError> {
    let cols = table_columns(conn, "runtime_control")?;
    for (col, def) in [
        ("browser_worker_session_id", "TEXT"),
        ("pause_request_id", "TEXT"),
    ] {
        if !cols.contains(col) {
            conn.execute(
                &format!("ALTER TABLE runtime_control ADD COLUMN {col} {def};"),
                [],
            )?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS worker_quiescence_acks (
            job_id TEXT NOT NULL,
            generation INTEGER NOT NULL,
            worker_session_id TEXT NOT NULL,
            pause_request_id TEXT NOT NULL,
            acknowledged_at TEXT NOT NULL,
            PRIMARY KEY (job_id, generation, worker_session_id, pause_request_id)
        );",
    )?;
    let outbox_cols = table_columns(conn, "notification_outbox")?;
    if !outbox_cols.contains("next_retry_at") {
        conn.execute(
            "ALTER TABLE notification_outbox ADD COLUMN next_retry_at TEXT;",
            [],
        )?;
    }
    Ok(())
}

fn migration_8_unique_adapter_canaries(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "DELETE FROM adapter_canaries
         WHERE rowid NOT IN (
             SELECT MIN(rowid) FROM adapter_canaries GROUP BY adapter_name, job_id
         );
         CREATE UNIQUE INDEX IF NOT EXISTS idx_canaries_adapter_job
         ON adapter_canaries(adapter_name, job_id);",
    )?;
    let now = now_local_str();
    conn.execute(
        "UPDATE adapter_controls
         SET confirmed_canary_count = (
             SELECT COUNT(*) FROM adapter_canaries
             WHERE adapter_canaries.adapter_name = adapter_controls.adapter_name
         ),
         updated_at = ?1;",
        params![now],
    )?;
    Ok(())
}

pub fn ensure_runtime_control_columns(conn: &Connection) -> Result<(), DbError> {
    let has_rc: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='runtime_control';",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_rc {
        return Ok(());
    }
    let cols = table_columns(conn, "runtime_control")?;
    for (col, def) in [
        ("is_waiting_for_code", "INTEGER NOT NULL DEFAULT 0"),
        ("pending_verification_code", "TEXT"),
        ("browser_active", "INTEGER NOT NULL DEFAULT 0"),
        ("browser_url", "TEXT"),
        ("browser_page_text", "TEXT"),
        ("browser_is_closed", "INTEGER NOT NULL DEFAULT 1"),
        ("browser_updated_at", "TEXT"),
        ("browser_job_id", "TEXT"),
        ("browser_session_generation", "INTEGER"),
        ("browser_shutdown_generation", "INTEGER"),
    ] {
        if !cols.contains(col) {
            conn.execute(
                &format!("ALTER TABLE runtime_control ADD COLUMN {col} {def};"),
                [],
            )?;
        }
    }
    Ok(())
}

type MigrationFn = fn(&Connection) -> Result<(), DbError>;

const MIGRATIONS: &[(i64, &str, MigrationFn)] = &[
    (
        1,
        "baseline_applications_processed_jobs",
        migration_1_baseline,
    ),
    (
        2,
        "durable_automation_queue_and_safety",
        migration_2_automation,
    ),
    (
        3,
        "durable_notifications_and_acknowledgements",
        migration_3_notifications,
    ),
    (
        4,
        "adapter_safety_controls_and_canaries",
        migration_4_adapter_safety_controls,
    ),
    (5, "automation_observability", migration_5_observability),
    (
        6,
        "browser_session_fencing",
        migration_6_browser_session_fencing,
    ),
    (
        7,
        "browser_shutdown_signal",
        migration_7_browser_shutdown_signal,
    ),
    (
        8,
        "unique_adapter_canaries",
        migration_8_unique_adapter_canaries,
    ),
    (
        9,
        "worker_quiescence_acknowledgements",
        migration_9_worker_quiescence_acknowledgements,
    ),
    (
        10,
        "dashboard_read_indexes_and_counters",
        crate::dashboard_index::migration_10_dashboard_read_indexes_and_counters,
    ),
    (
        11,
        "fix_dashboard_flags_and_attempts",
        crate::dashboard_index::migration_11_fix_dashboard_flags_and_attempts,
    ),
];

pub fn run_migrations(custom_path: Option<&Path>) -> Result<usize, DbError> {
    if CURRENT_EXCLUSIVE_PATHS.with(|set| !set.borrow().is_empty()) {
        return Err(DbError::Coordination(
            "run_migrations cannot acquire DB_MIGRATION_LOCK inside exclusive_db_operation".into(),
        ));
    }
    let _guard = DB_MIGRATION_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap();

    let mut conn = get_connection(custom_path)?;
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migrations';",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    // Another process can do this bootstrap at the same time, so take the write
    // lock and accept its work.
    if !has_table {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at TEXT NOT NULL
            );",
            [],
        )?;
        let has_legacy: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='applications';",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_legacy {
            tx.execute(
                "INSERT OR IGNORE INTO schema_migrations (version, name, applied_at)
                 VALUES (1, 'baseline_applications_processed_jobs', ?1);",
                params![now_local_str()],
            )?;
        }
        tx.commit()?;
    }

    let applied: HashSet<i64> = {
        let mut stmt = conn.prepare("SELECT version FROM schema_migrations;")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<Result<HashSet<_>, _>>()?
    };

    let max_v = applied.iter().copied().max().unwrap_or(0);
    if max_v > CURRENT_SCHEMA_VERSION {
        return Err(DbError::SchemaTooNew {
            found: max_v,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }

    let mut applied_now = 0;
    for &(version, name, func) in MIGRATIONS {
        if !applied.contains(&version) {
            // `applied` was read without the write lock: check again with it.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let done: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1);",
                params![version],
                |r| r.get(0),
            )?;
            if done {
                continue;
            }
            func(&tx)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3);",
                params![version, name, now_local_str()],
            )?;
            tx.commit()?;
            applied_now += 1;
        }
    }

    ensure_runtime_control_columns(&conn)?;
    mark_db_initialized(&get_db_path(custom_path));
    Ok(applied_now)
}

pub fn validate_supported_schema(path: &Path) -> Result<(), DbError> {
    let version = get_schema_version(Some(path))?;
    if !(1..=CURRENT_SCHEMA_VERSION).contains(&version) {
        return Err(DbError::Coordination(format!(
            "database schema version {version} is not supported"
        )));
    }

    let staging = tempfile::tempdir()?;
    let validation_path = staging.path().join("schema-validation.db");
    {
        let source = Connection::open(path)?;
        let mut copy = Connection::open(&validation_path)?;
        let backup = Backup::new(&source, &mut copy)?;
        backup.run_to_completion(100, Duration::from_millis(25), None)?;
    }
    init_db(Some(&validation_path))?;
    validate_current_schema(&validation_path)
}

fn validate_current_schema(path: &Path) -> Result<(), DbError> {
    let version = get_schema_version(Some(path))?;
    if version != CURRENT_SCHEMA_VERSION {
        return Err(DbError::Coordination(format!(
            "database schema version {version} is not current after migration"
        )));
    }

    let actual = Connection::open(path)?;
    let metadata = {
        let mut statement =
            actual.prepare("SELECT version, name FROM schema_migrations ORDER BY version;")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let expected_metadata = MIGRATIONS
        .iter()
        .take_while(|(migration_version, _, _)| *migration_version <= version)
        .map(|(migration_version, name, _)| (*migration_version, (*name).to_string()))
        .collect::<Vec<_>>();
    if metadata != expected_metadata {
        return Err(DbError::Coordination(
            "database schema migration metadata does not match its version".into(),
        ));
    }

    let mut expected = Connection::open_in_memory()?;
    expected.execute_batch(
        "CREATE TABLE schema_migrations (
            version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL
        );",
    )?;
    for &(migration_version, name, migration) in MIGRATIONS {
        if migration_version > version {
            break;
        }
        let transaction = expected.transaction()?;
        migration(&transaction)?;
        transaction.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 'validation');",
            params![migration_version, name],
        )?;
        transaction.commit()?;
    }
    ensure_runtime_control_columns(&expected)?;

    let expected_tables = schema_table_info(&expected)?;
    let actual_tables = schema_table_info(&actual)?;
    if actual_tables != expected_tables {
        return Err(DbError::Coordination(
            "database table columns, declared types, or constraints do not match the supported schema".into(),
        ));
    }
    if schema_table_semantics(&actual)? != schema_table_semantics(&expected)? {
        return Err(DbError::Coordination(
            "database CHECK, collation, rowid, or table options do not match the supported schema"
                .into(),
        ));
    }

    if expected_tables.contains_key("runtime_control") {
        let singleton: bool = actual.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_control WHERE id = 1);",
            [],
            |row| row.get(0),
        )?;
        if !singleton {
            return Err(DbError::Coordination(
                "database is missing runtime_control singleton row id=1".into(),
            ));
        }
    }
    if expected_tables.contains_key("adapter_controls") {
        for adapter in ["greenhouse", "lever", "ashby", "generic"] {
            let exists: bool = actual.query_row(
                "SELECT EXISTS(SELECT 1 FROM adapter_controls WHERE adapter_name = ?1);",
                [adapter],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(DbError::Coordination(format!(
                    "database is missing adapter_controls singleton {adapter}"
                )));
            }
        }
    }

    let mut expected_indexes = schema_index_structures(&expected)?;
    let mut actual_indexes = schema_index_structures(&actual)?;
    expected_indexes.sort();
    actual_indexes.sort();
    if actual_indexes != expected_indexes {
        return Err(DbError::Coordination(
            "database indexes do not match the supported schema".into(),
        ));
    }
    if schema_unique_constraints(&actual)? != schema_unique_constraints(&expected)? {
        return Err(DbError::Coordination(
            "database inline UNIQUE constraints do not match the supported schema".into(),
        ));
    }
    if schema_foreign_keys(&actual)? != schema_foreign_keys(&expected)? {
        return Err(DbError::Coordination(
            "database foreign key declarations do not match the supported schema".into(),
        ));
    }
    let expected_triggers = schema_triggers(&expected)?;
    let actual_triggers = schema_triggers(&actual)?;
    if actual_triggers != expected_triggers {
        return Err(DbError::Coordination(
            "database triggers do not match the supported schema".into(),
        ));
    }
    let mut foreign_keys = actual.prepare("PRAGMA foreign_key_check;")?;
    if foreign_keys.query([])?.next()?.is_some() {
        return Err(DbError::Coordination(
            "database failed foreign key validation".into(),
        ));
    }
    Ok(())
}

type ColumnConstraints = (String, bool, Option<String>, i64, i64);
type SchemaTableInfo =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, ColumnConstraints>>;
type IndexStructure = (
    String,
    String,
    i64,
    String,
    i64,
    Vec<(i64, i64, Option<String>)>,
    Option<String>,
);
type UniqueConstraint = (String, Vec<Option<String>>);
type ForeignKeyStructure = (
    String,
    i64,
    i64,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
);

fn schema_table_info(connection: &Connection) -> Result<SchemaTableInfo, rusqlite::Error> {
    let tables = {
        let mut statement = connection.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%';",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut result = std::collections::BTreeMap::new();
    for table in tables {
        let sql = format!("PRAGMA table_xinfo(\"{}\");", table.replace('"', "\"\""));
        let mut statement = connection.prepare(&sql)?;
        let columns = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    (
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? != 0,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ),
                ))
            })?
            .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?;
        result.insert(table, columns);
    }
    Ok(result)
}

type TableSemantics = (bool, bool, Vec<String>, Vec<String>, Vec<String>);

fn schema_table_semantics(
    connection: &Connection,
) -> Result<std::collections::BTreeMap<String, TableSemantics>, rusqlite::Error> {
    let definitions = {
        let mut statement = connection.prepare(
            "SELECT name, sql FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%';",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let columns = schema_table_info(connection)?;
    let mut result = std::collections::BTreeMap::new();
    for (table, sql) in definitions {
        let sql = sql.unwrap_or_default();
        let normalized = normalize_sql(&sql);
        let without_rowid = normalized.contains("without rowid");
        let mut rowid_aliases = Vec::new();
        for (column, (declared_type, _, _, primary_key, _)) in &columns[&table] {
            if *primary_key == 1 && declared_type.eq_ignore_ascii_case("INTEGER") && !without_rowid
            {
                let declaration = format!("{} integer primary key", column.to_ascii_lowercase());
                if let Some(position) = normalized.find(&declaration) {
                    if !normalized[position + declaration.len()..]
                        .trim_start()
                        .starts_with("desc")
                    {
                        rowid_aliases.push(column.clone());
                    }
                }
            }
        }
        rowid_aliases.sort();
        let mut checks = sql_check_constraints(&sql);
        checks.sort();
        let mut collations = sql_collations(&sql);
        collations.sort();
        result.insert(
            table,
            (
                without_rowid,
                normalized.contains("autoincrement"),
                rowid_aliases,
                checks,
                collations,
            ),
        );
    }
    Ok(result)
}

fn normalize_sql(sql: &str) -> String {
    strip_sql_comments(sql)
        .chars()
        .filter(|character| !matches!(character, '"' | '\'' | '`' | '[' | ']'))
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_sql_comments(sql: &str) -> String {
    let mut chars = sql.chars().peekable();
    let mut output = String::new();
    let mut quote_end = None;
    while let Some(character) = chars.next() {
        if let Some(end) = quote_end {
            output.push(character);
            if character == end {
                if chars.peek() == Some(&end) {
                    output.push(chars.next().expect("peeked quote"));
                } else {
                    quote_end = None;
                }
            }
        } else if character == '-' && chars.peek() == Some(&'-') {
            chars.next();
            for next in chars.by_ref() {
                if next == '\n' {
                    output.push('\n');
                    break;
                }
            }
        } else if character == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut previous = '\0';
            for next in chars.by_ref() {
                if previous == '*' && next == '/' {
                    break;
                }
                previous = next;
            }
            output.push(' ');
        } else {
            quote_end = match character {
                '\'' | '"' | '`' => Some(character),
                '[' => Some(']'),
                _ => None,
            };
            output.push(character);
        }
    }
    output
}

fn sql_check_constraints(sql: &str) -> Vec<String> {
    let sql = strip_sql_comments(sql);
    let lower = sql.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut checks = Vec::new();
    let mut search_from = 0;
    while let Some(relative) = lower[search_from..].find("check") {
        let start = search_from + relative;
        let end = start + "check".len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        search_from = end;
        if !before_ok || !after_ok {
            continue;
        }
        let Some(open_relative) = lower[end..].find('(') else {
            continue;
        };
        let open = end + open_relative;
        let mut depth = 0;
        for close in open..bytes.len() {
            match bytes[close] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        checks.push(normalize_sql(&sql[open..=close]));
                        search_from = close + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    checks
}

fn sql_collations(sql: &str) -> Vec<String> {
    let normalized = normalize_sql(sql);
    let words = normalized
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    words
        .windows(2)
        .filter(|pair| pair[0] == "collate")
        .map(|pair| pair[1].to_owned())
        .collect()
}

fn schema_index_structures(
    connection: &Connection,
) -> Result<Vec<IndexStructure>, rusqlite::Error> {
    let indexes = {
        let mut statement = connection.prepare(
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%';",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    indexes
        .into_iter()
        .map(|(name, table, index_sql)| {
            let sql = format!("PRAGMA index_list(\"{}\");", table.replace('"', "\"\""));
            let mut statement = connection.prepare(&sql)?;
            let metadata = statement
                .query_map([], |row| {
                    if row.get::<_, String>(1)? == name {
                        Ok(Some((
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                        )))
                    } else {
                        Ok(None)
                    }
                })?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .next()
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let sql = format!("PRAGMA index_info(\"{}\");", name.replace('"', "\"\""));
            let mut statement = connection.prepare(&sql)?;
            let columns = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<(i64, i64, Option<String>)>, _>>()?;
            let predicate = index_sql.as_deref().and_then(index_predicate);
            Ok((
                name, table, metadata.0, metadata.1, metadata.2, columns, predicate,
            ))
        })
        .collect()
}

fn index_predicate(sql: &str) -> Option<String> {
    let sql = strip_sql_comments(sql);
    let lower = sql.to_ascii_lowercase();
    let position = lower.rfind("where")?;
    Some(
        sql[position + "where".len()..]
            .trim()
            .trim_end_matches(';')
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase(),
    )
}

fn schema_unique_constraints(
    connection: &Connection,
) -> Result<HashSet<UniqueConstraint>, rusqlite::Error> {
    let tables = schema_table_info(connection)?;
    let mut result = HashSet::new();
    for table in tables.keys() {
        let sql = format!("PRAGMA index_list(\"{}\");", table.replace('"', "\"\""));
        let mut statement = connection.prepare(&sql)?;
        let indexes = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, String>(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (index, _) in indexes.into_iter().filter(|(_, origin)| origin == "u") {
            let sql = format!("PRAGMA index_info(\"{}\");", index.replace('"', "\"\""));
            let mut statement = connection.prepare(&sql)?;
            let columns = statement
                .query_map([], |row| row.get::<_, Option<String>>(2))?
                .collect::<Result<Vec<_>, _>>()?;
            result.insert((table.clone(), columns));
        }
    }
    Ok(result)
}

fn schema_foreign_keys(
    connection: &Connection,
) -> Result<HashSet<ForeignKeyStructure>, rusqlite::Error> {
    let tables = schema_table_info(connection)?;
    let mut result = HashSet::new();
    for table in tables.keys() {
        let sql = format!(
            "PRAGMA foreign_key_list(\"{}\");",
            table.replace('"', "\"\"")
        );
        let mut statement = connection.prepare(&sql)?;
        let keys = statement
            .query_map([], |row| {
                Ok((
                    table.clone(),
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })?
            .collect::<Result<Vec<ForeignKeyStructure>, _>>()?;
        result.extend(keys);
    }
    Ok(result)
}

fn schema_triggers(
    connection: &Connection,
) -> Result<HashSet<(String, String, String, String)>, rusqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_master
         WHERE type='trigger' AND name NOT LIKE 'sqlite_%';",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        ))
    })?;
    rows.collect()
}

pub fn init_db(custom_path: Option<&Path>) -> Result<(), DbError> {
    let path = get_db_path(custom_path);
    if is_db_initialized_cached(&path) {
        return Ok(());
    }
    run_migrations(custom_path)?;
    Ok(())
}

fn tracking_query_params() -> &'static HashSet<String> {
    static PARAMS: OnceLock<HashSet<String>> = OnceLock::new();
    PARAMS.get_or_init(|| {
        get_platforms_config()
            .get("tracking_query_params")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_lowercase()))
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Identifies the rules of `canonicalize_url`, so stored results expire when the
/// configured tracking parameters change. Raise the salt when the code changes.
pub fn canonical_url_rules() -> i64 {
    static RULES: OnceLock<i64> = OnceLock::new();
    *RULES.get_or_init(|| {
        let mut params: Vec<&str> = tracking_query_params().iter().map(String::as_str).collect();
        params.sort_unstable();
        let digest = Sha256::digest(format!("v2\n{}", params.join("\n")));
        i64::from_be_bytes(digest[..8].try_into().expect("8 bytes")) & i64::MAX | 1
    })
}

/// Canonicalizes a job URL by stripping tracking query parameters and normalizing host/path.
pub fn canonicalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.to_lowercase();
    };

    let tracking_params = tracking_query_params();
    let kept_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let kl = k.to_lowercase();
            !tracking_params.contains(&kl)
                && !kl.starts_with("utm_")
                && kl != "ref"
                && kl != "gh_src"
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if kept_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept_pairs {
            ser.append_pair(&k, &v);
        }
        parsed.set_query(Some(&ser.finish()));
    }
    parsed.set_fragment(None);
    // The same page with and without a final slash, also in front of a query.
    let path = parsed.path().trim_end_matches('/').to_owned();
    parsed.set_path(&path);
    let mut s = parsed.to_string();
    while s.ends_with('/') && s.len() > 8 {
        s.pop();
    }
    s
}

pub fn detect_platform_from_url(url: &str) -> String {
    let lower = url.to_lowercase();
    if lower.contains("greenhouse.io") {
        "Greenhouse"
    } else if lower.contains("lever.co") {
        "Lever"
    } else if lower.contains("ashbyhq.com") {
        "Ashby"
    } else if lower.contains("linkedin.com") {
        "LinkedIn"
    } else if lower.contains("indeed.com") {
        "Indeed"
    } else if lower.contains("workday") || lower.contains("myworkdayjobs.com") {
        "Workday"
    } else if lower.contains("ejobs.ro") {
        "eJobs"
    } else if lower.contains("bestjobs.eu") {
        "BestJobs"
    } else if lower.contains("hipo.ro") {
        "Hipo"
    } else if lower.contains("undelucram.ro") {
        "Undelucram"
    } else if lower.contains("jooble.org") {
        "Jooble"
    } else {
        "Generic"
    }
    .to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplicationRecord {
    pub id: String,
    pub company: String,
    pub title: String,
    pub job_url: String,
    pub platform: String,
    pub status: String,
    pub submission_type: String,
    pub folder_name: String,
    pub cv_filename: String,
    pub has_cover_letter: bool,
    pub proof_screenshot: String,
    pub notes: String,
    pub has_artifacts: bool,
    pub created_at: String,
    pub updated_at: String,
}

fn row_to_application(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApplicationRecord> {
    Ok(ApplicationRecord {
        id: row.get("id")?,
        company: row.get("company")?,
        title: row.get("title")?,
        job_url: row.get("job_url")?,
        platform: row.get("platform")?,
        status: row.get("status")?,
        submission_type: row.get("submission_type")?,
        folder_name: row.get("folder_name")?,
        cv_filename: row
            .get::<_, Option<String>>("cv_filename")?
            .unwrap_or_default(),
        has_cover_letter: row.get::<_, Option<i64>>("has_cover_letter")?.unwrap_or(0) != 0,
        proof_screenshot: row
            .get::<_, Option<String>>("proof_screenshot")?
            .unwrap_or_default(),
        notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
        has_artifacts: row.get::<_, Option<i64>>("has_artifacts")?.unwrap_or(1) != 0,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn upsert_application_on_conn(
    conn: &Connection,
    record: &ApplicationRecord,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO applications (
            id, company, title, job_url, platform, status, submission_type,
            folder_name, cv_filename, has_cover_letter, proof_screenshot,
            notes, has_artifacts, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
        ON CONFLICT(id) DO UPDATE SET
            company = excluded.company,
            title = excluded.title,
            job_url = excluded.job_url,
            platform = excluded.platform,
            status = excluded.status,
            submission_type = excluded.submission_type,
            folder_name = excluded.folder_name,
            cv_filename = excluded.cv_filename,
            has_cover_letter = excluded.has_cover_letter,
            proof_screenshot = excluded.proof_screenshot,
            notes = excluded.notes,
            has_artifacts = excluded.has_artifacts,
            updated_at = excluded.updated_at;",
        params![
            record.id,
            record.company,
            record.title,
            record.job_url,
            record.platform,
            record.status,
            record.submission_type,
            record.folder_name,
            record.cv_filename,
            i64::from(record.has_cover_letter),
            record.proof_screenshot,
            record.notes,
            i64::from(record.has_artifacts),
            record.created_at,
            record.updated_at,
        ],
    )?;
    Ok(())
}

pub fn upsert_application(
    record: &ApplicationRecord,
    custom_path: Option<&Path>,
) -> Result<(), DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    upsert_application_on_conn(&conn, record)
}

pub fn get_application_on_conn(
    conn: &Connection,
    app_id: &str,
) -> Result<Option<ApplicationRecord>, DbError> {
    let rec = conn
        .query_row(
            "SELECT * FROM applications WHERE id = ?1;",
            params![app_id],
            row_to_application,
        )
        .optional()?;
    Ok(rec)
}

pub fn get_application_by_folder_name_on_conn(
    conn: &Connection,
    folder_name: &str,
) -> Result<Option<ApplicationRecord>, DbError> {
    let mut stmt = conn.prepare("SELECT * FROM applications WHERE folder_name = ?1 LIMIT 2;")?;
    let mut rows = stmt
        .query_map(params![folder_name], row_to_application)?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.len() == 1 {
        Ok(rows.pop())
    } else {
        Ok(None)
    }
}

pub fn get_application(
    app_id: &str,
    custom_path: Option<&Path>,
) -> Result<Option<ApplicationRecord>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    get_application_on_conn(&conn, app_id)
}

pub fn list_applications(
    status_filter: Option<&str>,
    custom_path: Option<&Path>,
) -> Result<Vec<ApplicationRecord>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    if let Some(status) = status_filter {
        let mut stmt = conn.prepare(
            "SELECT * FROM applications WHERE status = ?1 ORDER BY updated_at DESC, created_at DESC;",
        )?;
        let rows = stmt
            .query_map(params![status], row_to_application)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    } else {
        let mut stmt =
            conn.prepare("SELECT * FROM applications ORDER BY updated_at DESC, created_at DESC;")?;
        let rows = stmt
            .query_map([], row_to_application)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

pub fn update_application_status(
    app_id: &str,
    status: &str,
    submission_type: Option<&str>,
    notes: Option<&str>,
    proof_screenshot: Option<&str>,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let now = now_local_str();
    let changed = conn.execute(
        "UPDATE applications
         SET status = ?1,
             submission_type = COALESCE(?2, submission_type),
             notes = COALESCE(?3, notes),
             proof_screenshot = COALESCE(?4, proof_screenshot),
             updated_at = ?5
         WHERE id = ?6;",
        params![
            status,
            submission_type,
            notes,
            proof_screenshot,
            now,
            app_id
        ],
    )?;
    Ok(changed > 0)
}

pub fn update_application_notes(
    app_id: &str,
    notes: &str,
    custom_path: Option<&Path>,
) -> Result<Option<i64>, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let now = now_local_str();
    let changed = tx.execute(
        "UPDATE applications SET notes = ?1, updated_at = ?2 WHERE id = ?3;",
        params![notes, now, app_id],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let revision = crate::dashboard_index::read_app_revision_on_conn(&tx, app_id)?;
    tx.commit()?;
    Ok(revision)
}

pub fn delete_application(app_id: &str, custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let changed = conn.execute("DELETE FROM applications WHERE id = ?1;", params![app_id])?;
    Ok(changed > 0)
}

pub fn is_job_processed(job_url: &str, custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let canonical = canonicalize_url(job_url);
    // Older rows kept the slash in front of the query.
    let older_form = canonical.replacen('?', "/?", 1);
    let found: bool = conn
        .query_row(
            "SELECT 1 FROM processed_jobs WHERE job_url IN (?1, ?2, ?3) LIMIT 1;",
            params![job_url, canonical, older_form],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    Ok(found)
}

pub fn mark_job_processed(
    job_url: &str,
    app_id: Option<&str>,
    custom_path: Option<&Path>,
) -> Result<(), DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let canonical = canonicalize_url(job_url);
    let now = now_local_str();
    conn.execute(
        "INSERT OR REPLACE INTO processed_jobs (job_url, app_id, processed_at) VALUES (?1, ?2, ?3);",
        params![canonical, app_id, now],
    )?;
    Ok(())
}

/// Removes duplicate pending applications matching canonical URL or normalized (company, title).
pub fn prune_duplicate_applications(custom_path: Option<&Path>) -> Result<Vec<String>, DbError> {
    init_db(custom_path)?;
    let apps = list_applications(None, custom_path)?;
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut seen_roles: HashSet<(String, String)> = HashSet::new();
    let mut to_delete = Vec::new();

    // Prioritize keeping applied/non-pending records first.
    let mut ordered = apps;
    ordered.sort_by_key(|a| if a.status == "applied" { 0 } else { 1 });

    for app in ordered {
        let canon = canonicalize_url(&app.job_url);
        let role_key = (
            app.company.trim().to_lowercase(),
            app.title.trim().to_lowercase(),
        );
        let is_dup = (!canon.is_empty() && seen_urls.contains(&canon))
            || (!role_key.0.is_empty() && !role_key.1.is_empty() && seen_roles.contains(&role_key));
        if is_dup && app.status != "applied" {
            to_delete.push(app.id);
        } else {
            if !canon.is_empty() {
                seen_urls.insert(canon);
            }
            if !role_key.0.is_empty() && !role_key.1.is_empty() {
                seen_roles.insert(role_key);
            }
        }
    }

    for id in &to_delete {
        let _ = delete_application(id, custom_path);
    }
    Ok(to_delete)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrackerStats {
    pub total_records: usize,
    pub applied: usize,
    pub auto_filled: usize,
    pub skipped: usize,
    pub failed: usize,
    pub platforms: HashMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardStats {
    pub total: usize,
    pub pending: usize,
    pub applied: usize,
    pub auto_filled: usize,
    pub failed: usize,
    pub validation_failed: usize,
    pub skipped: usize,
    pub platforms: HashMap<String, usize>,
    pub tracker: TrackerStats,
}

pub fn load_candidate_profile(custom_path: Option<&Path>) -> Value {
    let path = custom_path.map(PathBuf::from).unwrap_or_else(|| {
        get_project_root()
            .join("data")
            .join("candidate_profile.json")
    });
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            return val;
        }
    }
    let example = get_project_root()
        .join("data")
        .join("candidate_profile.example.json");
    fs::read_to_string(example)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

pub fn save_candidate_profile(profile: &Value, custom_path: Option<&Path>) -> Result<(), DbError> {
    let path = custom_path.map(PathBuf::from).unwrap_or_else(|| {
        get_project_root()
            .join("data")
            .join("candidate_profile.json")
    });
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let pretty = serde_json::to_string_pretty(profile).unwrap_or_else(|_| "{}".to_string());
    fs::write(path, pretty)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn recovery_scan_uses_custom_database_parent_and_rechecks_after_lock_wait() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("custom/live.db");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let staging = db_path
            .parent()
            .unwrap()
            .join("job-applier-restore-interrupted");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("recovery-manifest.json"), b"{}").unwrap();
        let error = get_connection(Some(&db_path))
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(error.contains("recovery needed"), "{error}");
        assert!(!db_path.exists());

        fs::remove_dir_all(&staging).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lock_path = db_path.clone();
        let operation = std::thread::spawn(move || {
            exclusive_db_operation(Some(&lock_path), Duration::from_secs(3), || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
        });
        entered_rx.recv().unwrap();
        let connection_path = db_path.clone();
        let connection = std::thread::spawn(move || {
            get_connection_with_timeout(Some(&connection_path), Duration::from_secs(3))
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        std::thread::sleep(Duration::from_millis(100));
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("recovery-manifest.json"), b"{}").unwrap();
        release_tx.send(()).unwrap();
        operation.join().unwrap().unwrap();
        let error = connection.join().unwrap().unwrap_err();
        assert!(error.contains("recovery needed"), "{error}");
        assert!(!db_path.exists());
    }

    #[test]
    fn recovery_cleanup_can_remove_markers_under_the_exclusive_lock() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("custom/live.db");
        let staging = db_path
            .parent()
            .unwrap()
            .join("job-applier-import-interrupted");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("publication-in-progress"), b"publishing").unwrap();

        exclusive_db_operation_for_recovery_cleanup(Some(&db_path), Duration::from_secs(3), || {
            fs::remove_file(staging.join("publication-in-progress"))?;
            fs::remove_dir(&staging)?;
            Ok(())
        })
        .unwrap();

        get_connection(Some(&db_path)).unwrap();
    }

    #[test]
    fn historical_python_v2_through_v6_schemas_validate_then_migrate() {
        let fixtures = [
            ("v2", 2, include_str!("../tests/fixtures/python_v2.sql")),
            (
                "v2_early",
                2,
                include_str!("../tests/fixtures/python_v2_early.sql"),
            ),
            ("v3", 3, include_str!("../tests/fixtures/python_v3.sql")),
            (
                "v3_early",
                3,
                include_str!("../tests/fixtures/python_v3_early.sql"),
            ),
            ("v4", 4, include_str!("../tests/fixtures/python_v4.sql")),
            ("v5", 5, include_str!("../tests/fixtures/python_v5.sql")),
            ("v6", 6, include_str!("../tests/fixtures/python_v6.sql")),
        ];
        for (label, version, fixture) in fixtures {
            let dir = tempdir().unwrap();
            let db_path = dir.path().join(format!("python-{label}.db"));
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(fixture).unwrap();
            drop(conn);

            validate_supported_schema(&db_path)
                .unwrap_or_else(|error| panic!("Python {label} fixture should validate: {error}"));
            assert_eq!(get_schema_version(Some(&db_path)).unwrap(), version);
            init_db(Some(&db_path)).unwrap();
            assert_eq!(
                get_schema_version(Some(&db_path)).unwrap(),
                CURRENT_SCHEMA_VERSION
            );
            validate_supported_schema(&db_path).unwrap();
        }
    }

    #[test]
    fn run_migrations_inside_exclusive_operation_refuses_lock_inversion() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("lock_order.db");
        let other_path = dir.path().join("other.db");
        let err = exclusive_db_operation(Some(&db_path), Duration::from_secs(2), || {
            run_migrations(Some(&db_path)).map(|_| ())
        })
        .unwrap_err();
        assert!(err.to_string().contains("exclusive_db_operation"));

        let cross_err = exclusive_db_operation(Some(&db_path), Duration::from_secs(2), || {
            run_migrations(Some(&other_path)).map(|_| ())
        })
        .unwrap_err();
        assert!(cross_err.to_string().contains("exclusive_db_operation"));
    }

    #[test]
    fn exclusive_db_operation_cleans_up_exclusive_path_on_panic() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("panic_guard.db");
        let path_for_panic = db_path.clone();
        let panicked = std::panic::catch_unwind(move || {
            let _ = exclusive_db_operation(Some(&path_for_panic), Duration::from_secs(2), || {
                panic!("simulated panic inside exclusive_db_operation");
                #[allow(unreachable_code)]
                Ok(())
            });
        });
        assert!(panicked.is_err());
        assert!(!is_exclusive_owned(&db_path));
        // Subsequent exclusive operation and migration succeed without deadlock or stale ownership.
        init_db(Some(&db_path)).unwrap();
        exclusive_db_operation(Some(&db_path), Duration::from_secs(2), || Ok(())).unwrap();
    }

    #[test]
    fn test_migrations_v1_to_v9_are_idempotent_and_downgrade_is_refused() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");

        let applied = run_migrations(Some(&db_path)).unwrap();
        assert_eq!(applied, CURRENT_SCHEMA_VERSION as usize);
        assert_eq!(
            get_schema_version(Some(&db_path)).unwrap(),
            CURRENT_SCHEMA_VERSION
        );
        validate_supported_schema(&db_path).unwrap();

        // Idempotent re-run applies 0
        assert_eq!(run_migrations(Some(&db_path)).unwrap(), 0);

        // Future schema version must fail closed
        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (99, 'future', '2026-01-01');",
            [],
        )
        .unwrap();
        drop(conn);

        let err = run_migrations(Some(&db_path)).unwrap_err();
        assert!(matches!(
            err,
            DbError::SchemaTooNew {
                found: 99,
                supported: CURRENT_SCHEMA_VERSION
            }
        ));
    }

    #[test]
    fn schema_validation_sees_hidden_generated_columns() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("hidden-column.db");
        init_db(Some(&db_path)).unwrap();
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "ALTER TABLE notifications
                 ADD COLUMN hidden_copy TEXT GENERATED ALWAYS AS (title) VIRTUAL;",
            )
            .unwrap();
        drop(connection);

        let error = validate_supported_schema(&db_path).unwrap_err();
        assert!(error.to_string().contains("table columns"), "{error}");
    }

    #[test]
    fn schema_validation_rejects_comment_spoofed_notifications_table() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("comment-spoof.db");
        init_db(Some(&db_path)).unwrap();
        let connection = Connection::open(&db_path).unwrap();
        let table_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notifications';",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let index_sql = {
            let mut statement = connection
                .prepare("SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'notifications' AND sql IS NOT NULL;")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        connection
            .execute_batch("DROP TABLE notifications;")
            .unwrap();
        connection
            .execute_batch(&table_sql.replace("AUTOINCREMENT", "/* AUTOINCREMENT */"))
            .unwrap();
        for index in index_sql {
            connection.execute_batch(&index).unwrap();
        }
        drop(connection);

        let error = validate_supported_schema(&db_path).unwrap_err();
        assert!(error.to_string().contains("table options"), "{error}");
    }

    #[test]
    fn schema_validation_accepts_python_formatted_index_sql_and_rejects_wrong_structure() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("python-index.db");
        init_db(Some(&db_path)).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_events_attempt_key;
             CREATE UNIQUE INDEX idx_events_attempt_key
             ON automation_events(attempt_id, event_key)
             WHERE attempt_id IS NOT NULL AND event_key IS NOT NULL;",
        )
        .unwrap();
        drop(conn);
        validate_supported_schema(&db_path).unwrap();

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_events_attempt_key;
             CREATE UNIQUE INDEX idx_events_attempt_key
             ON automation_events(event_key, attempt_id)
             WHERE attempt_id IS NOT NULL AND event_key IS NOT NULL;",
        )
        .unwrap();
        drop(conn);
        assert!(validate_supported_schema(&db_path).is_err());

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_events_attempt_key;
             CREATE UNIQUE INDEX idx_events_attempt_key
             ON automation_events(attempt_id, event_key)
             WHERE attempt_id IS NOT NULL;",
        )
        .unwrap();
        drop(conn);
        assert!(validate_supported_schema(&db_path).is_err());
    }

    #[test]
    fn schema_validation_rejects_non_integer_automation_event_primary_key() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("text-event-id.db");
        init_db(Some(&db_path)).unwrap();
        let connection = Connection::open(&db_path).unwrap();
        let table_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='automation_events';",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let indexes = {
            let mut statement = connection
                .prepare("SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name='automation_events' AND sql IS NOT NULL;")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let bad_sql = table_sql
            .replace(
                "CREATE TABLE automation_events",
                "CREATE TABLE automation_events_bad",
            )
            .replace(
                "id INTEGER PRIMARY KEY AUTOINCREMENT",
                "id TEXT PRIMARY KEY",
            );
        connection.execute_batch(&bad_sql).unwrap();
        let columns = {
            let mut statement = connection
                .prepare("PRAGMA table_info(automation_events);")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let quoted = columns
            .iter()
            .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        connection
            .execute_batch(&format!(
                "PRAGMA legacy_alter_table = ON;
                 INSERT INTO automation_events_bad ({quoted}) SELECT {quoted} FROM automation_events;
                 DROP TABLE automation_events;
                 ALTER TABLE automation_events_bad RENAME TO automation_events;
                 PRAGMA legacy_alter_table = OFF;"
            ))
            .unwrap();
        for index in indexes {
            connection.execute_batch(&index).unwrap();
        }
        drop(connection);

        let error = validate_supported_schema(&db_path).unwrap_err();
        assert!(error.to_string().contains("declared types"), "{error}");
    }

    #[test]
    fn schema_validation_requires_declared_foreign_keys() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("missing-foreign-key.db");
        init_db(Some(&db_path)).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE adapter_canaries;
             CREATE TABLE adapter_canaries (
                 id TEXT PRIMARY KEY,
                 adapter_name TEXT NOT NULL,
                 job_id TEXT NOT NULL,
                 app_id TEXT NOT NULL,
                 approved_by TEXT NOT NULL,
                 confirmation_evidence TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX idx_canaries_adapter ON adapter_canaries(adapter_name, created_at);
             CREATE UNIQUE INDEX idx_canaries_adapter_job
                 ON adapter_canaries(adapter_name, job_id);",
        )
        .unwrap();
        drop(conn);

        let error = validate_supported_schema(&db_path).unwrap_err();
        assert!(
            error.to_string().contains("foreign key declarations"),
            "{error}"
        );
    }

    #[test]
    fn schema_validation_requires_inline_unique_constraints() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("missing-inline-unique.db");
        init_db(Some(&db_path)).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE notification_outbox;
             CREATE TABLE notification_outbox (
                 id TEXT PRIMARY KEY,
                 dedup_key TEXT,
                 status TEXT NOT NULL DEFAULT 'pending',
                 category TEXT NOT NULL,
                 urgency TEXT NOT NULL DEFAULT 'normal',
                 title TEXT NOT NULL,
                 message TEXT NOT NULL,
                 url TEXT,
                 payload_json TEXT,
                 attempt_count INTEGER NOT NULL DEFAULT 0,
                 last_error TEXT,
                 created_at TEXT NOT NULL,
                 sent_at TEXT,
                 next_retry_at TEXT
             );
             CREATE INDEX idx_outbox_status ON notification_outbox(status, created_at);",
        )
        .unwrap();
        drop(conn);

        let error = validate_supported_schema(&db_path).unwrap_err();
        assert!(error.to_string().contains("inline UNIQUE constraints"));
    }

    #[test]
    fn schema_validation_requires_runtime_control_singleton() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("missing-runtime-control.db");
        init_db(Some(&db_path)).unwrap();
        Connection::open(&db_path)
            .unwrap()
            .execute("DELETE FROM runtime_control WHERE id = 1", [])
            .unwrap();
        assert!(validate_supported_schema(&db_path).is_err());
    }

    #[test]
    fn coordinated_connection_drop_releases_flock_after_connection_close() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("drop-order.db");
        let connection = get_connection(Some(&db_path)).unwrap();
        connection
            .execute("CREATE TABLE drop_order_test (id INTEGER);", [])
            .unwrap();
        let probe = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(operation_lock_path(&db_path))
            .unwrap();
        assert!(FileExt::try_lock_exclusive(&probe).is_err());

        drop(connection);
        FileExt::try_lock_exclusive(&probe).unwrap();
        probe.unlock().unwrap();
        let reopened = Connection::open(&db_path).unwrap();
        let table_exists: bool = reopened
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'drop_order_test';",
                [],
                |_| Ok(true),
            )
            .optional()
            .unwrap()
            .unwrap_or(false);
        assert!(table_exists);
    }

    /// A second process is another connection that holds the write lock while
    /// `run_migrations` has already read the old state.
    fn migrate_behind_another_writer(db_path: &Path, other_writer: impl FnOnce(&Connection)) {
        let other = Connection::open(db_path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE;").unwrap();
        other_writer(&other);
        let path = db_path.to_path_buf();
        let worker = std::thread::spawn(move || run_migrations(Some(&path)));
        std::thread::sleep(Duration::from_millis(500));
        other.execute_batch("COMMIT;").unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(
            get_schema_version(Some(db_path)).unwrap(),
            CURRENT_SCHEMA_VERSION
        );
    }

    fn schema_at(db_path: &Path, version: i64) -> Connection {
        let mut conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE schema_migrations (
                 version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL
             );",
        )
        .unwrap();
        for (v, name, migration) in MIGRATIONS.iter().filter(|m| m.0 <= version) {
            let tx = conn.transaction().unwrap();
            migration(&tx).unwrap();
            tx.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 'old');",
                params![v, name],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        conn
    }

    #[test]
    fn migration_skips_a_version_that_another_process_applied() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("race.db");
        drop(schema_at(&db_path, CURRENT_SCHEMA_VERSION - 1));
        migrate_behind_another_writer(&db_path, |other| {
            let (version, name, migration) = MIGRATIONS[MIGRATIONS.len() - 1];
            migration(other).unwrap();
            other
                .execute(
                    "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 'other');",
                    params![version, name],
                )
                .unwrap();
        });
    }

    #[test]
    fn migration_bootstrap_accepts_a_table_another_process_created() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("bootstrap.db");
        Connection::open(&db_path)
            .unwrap()
            .execute_batch("PRAGMA journal_mode = WAL;")
            .unwrap();
        migrate_behind_another_writer(&db_path, |other| {
            other
                .execute_batch(
                    "CREATE TABLE schema_migrations (
                         version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL
                     );",
                )
                .unwrap();
        });
    }

    #[test]
    fn migration_10_handles_an_old_database_with_nulls_and_duplicates() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("old.db");
        let conn = schema_at(&db_path, 9);
        // Two rows with the same URL and folder, every nullable column NULL,
        // and two NULL ids (SQLite allows that in a TEXT primary key).
        for id in [Some("a"), Some("b"), None, None] {
            conn.execute(
                "INSERT INTO applications (
                    id, company, title, job_url, platform, status, folder_name, cv_filename,
                    has_cover_letter, proof_screenshot, notes, has_artifacts, created_at, updated_at
                 ) VALUES (?1, 'Acme', 'Engineer', 'https://example.test/1', 'Generic', 'pending',
                           'same', NULL, NULL, NULL, NULL, NULL, 'c', 'u');",
                params![id],
            )
            .unwrap();
        }
        let rows = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM applications", [], |r| r.get(0))
                .unwrap()
        };

        let error = run_migrations(Some(&db_path)).unwrap_err().to_string();
        assert!(error.contains("2 application row(s)"), "{error}");
        assert_eq!(get_schema_version(Some(&db_path)).unwrap(), 9);
        assert_eq!(rows(&conn), 4);

        conn.execute(
            "UPDATE applications SET id = 'recovered-' || rowid WHERE id IS NULL",
            [],
        )
        .unwrap();
        assert_eq!(
            run_migrations(Some(&db_path)).unwrap(),
            (CURRENT_SCHEMA_VERSION - 9) as usize
        );
        let pending: i64 = conn
            .query_row(
                "SELECT count FROM dashboard_counters WHERE bucket = 'app_status' AND key = 'pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((rows(&conn), pending), (4, 4));
        assert_eq!(list_applications(None, Some(&db_path)).unwrap().len(), 4);
    }

    #[test]
    fn test_v4_to_v9_migration_backfills_python_job_status_projection() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("v4.db");
        let mut conn = get_connection(Some(&db_path)).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                 version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL
             );
             CREATE TABLE notification_outbox (
                 id TEXT PRIMARY KEY, dedup_key TEXT UNIQUE,
                 status TEXT NOT NULL DEFAULT 'pending', category TEXT NOT NULL,
                 urgency TEXT NOT NULL DEFAULT 'normal', title TEXT NOT NULL,
                 message TEXT NOT NULL, url TEXT, payload_json TEXT,
                 attempt_count INTEGER NOT NULL DEFAULT 0, last_error TEXT,
                 created_at TEXT NOT NULL, sent_at TEXT
             );",
        )
        .unwrap();
        for (version, name, migration) in MIGRATIONS.iter().take(4) {
            let tx = conn.transaction().unwrap();
            migration(&tx).unwrap();
            tx.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 'v4-test');",
                params![version, name],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        conn.execute(
            "INSERT INTO applications (
                id, company, title, job_url, platform, status, submission_type,
                folder_name, created_at, updated_at, has_artifacts
             ) VALUES ('app-1', 'Example', 'Engineer', 'https://example.test/1',
                       'Generic', 'pending', 'manual', 'app-1', 'created', 'updated', 0);",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_jobs (
                id, app_id, adapter, state, lease_owner, fencing_generation,
                checkpoint, created_at, updated_at
             ) VALUES ('job-1', 'app-1', 'generic', 'failed_permanent', 'worker-v4',
                      9, 'checkpoint-v4', 'job-created', 'job-updated');",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_jobs (id, app_id, adapter, state, created_at, updated_at)
             VALUES ('job-2', 'app-1', 'generic', 'ready', 'job-created-2', 'job-updated-2');",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO application_attempts (
                id, job_id, app_id, attempt_number, submit_intent_at, created_at, completed_at
             ) VALUES
                ('attempt-1', 'job-1', 'app-1', 1, 'intent-1', 'attempt-created-1', 'completed-1'),
                ('attempt-2', 'job-1', 'app-1', 2, 'intent-2', 'attempt-created-2', 'completed-2');",
            [],
        )
        .unwrap();
        drop(conn);

        assert_eq!(
            run_migrations(Some(&db_path)).unwrap(),
            (CURRENT_SCHEMA_VERSION - 4) as usize
        );
        let conn = get_connection(Some(&db_path)).unwrap();
        assert!(table_columns(&conn, "notification_outbox")
            .unwrap()
            .contains("next_retry_at"));
        #[derive(Debug, PartialEq)]
        struct JobStatusProjection {
            job_id: String,
            app_id: String,
            attempt_id: Option<String>,
            attempt_number: Option<i64>,
            state: String,
            step: String,
            outcome: Option<String>,
            last_event_id: Option<i64>,
            worker_id: Option<String>,
            lease_generation: Option<i64>,
            browser_job_id: Option<String>,
            submit_intent_at: Option<String>,
            started_at: Option<String>,
            completed_at: Option<String>,
            updated_at: String,
        }
        let actual = {
            let mut statement = conn
                .prepare(
                    "SELECT job_id, app_id, attempt_id, attempt_number, state, step, outcome,
                        last_event_id, worker_id, lease_generation, browser_job_id,
                        submit_intent_at, started_at, completed_at, updated_at
                 FROM automation_job_status ORDER BY job_id;",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok(JobStatusProjection {
                        job_id: row.get(0)?,
                        app_id: row.get(1)?,
                        attempt_id: row.get(2)?,
                        attempt_number: row.get(3)?,
                        state: row.get(4)?,
                        step: row.get(5)?,
                        outcome: row.get(6)?,
                        last_event_id: row.get(7)?,
                        worker_id: row.get(8)?,
                        lease_generation: row.get(9)?,
                        browser_job_id: row.get(10)?,
                        submit_intent_at: row.get(11)?,
                        started_at: row.get(12)?,
                        completed_at: row.get(13)?,
                        updated_at: row.get(14)?,
                    })
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            actual,
            vec![
                JobStatusProjection {
                    job_id: "job-1".into(),
                    app_id: "app-1".into(),
                    attempt_id: Some("attempt-2".into()),
                    attempt_number: Some(2),
                    state: "failed_permanent".into(),
                    step: "checkpoint-v4".into(),
                    outcome: Some("failed_permanent".into()),
                    last_event_id: None,
                    worker_id: Some("worker-v4".into()),
                    lease_generation: Some(9),
                    browser_job_id: None,
                    submit_intent_at: Some("intent-2".into()),
                    started_at: Some("attempt-created-2".into()),
                    completed_at: Some("completed-2".into()),
                    updated_at: "job-updated".into(),
                },
                JobStatusProjection {
                    job_id: "job-2".into(),
                    app_id: "app-1".into(),
                    attempt_id: None,
                    attempt_number: None,
                    state: "ready".into(),
                    step: "".into(),
                    outcome: None,
                    last_event_id: None,
                    worker_id: None,
                    lease_generation: Some(0),
                    browser_job_id: None,
                    submit_intent_at: None,
                    started_at: None,
                    completed_at: None,
                    updated_at: "job-updated-2".into(),
                },
            ]
        );
    }

    #[test]
    fn test_canonicalize_url_strips_tracking() {
        let url =
            "https://boards.greenhouse.io/acme/jobs/123/?utm_source=linkedin&gh_src=abc&keep=1";
        assert_eq!(
            canonicalize_url(url),
            "https://boards.greenhouse.io/acme/jobs/123?keep=1"
        );
    }

    #[test]
    fn processed_job_is_found_with_and_without_the_slash_before_the_query() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("processed.db");
        init_db(Some(&db)).unwrap();
        // A row that an older version stored with the slash.
        get_connection(Some(&db))
            .unwrap()
            .execute(
                "INSERT INTO processed_jobs (job_url, app_id, processed_at)
                 VALUES ('https://jobs.example/detail/7/?jid=7', 'a', 'now');",
                [],
            )
            .unwrap();
        for url in [
            "https://jobs.example/detail/7/?jid=7",
            "https://jobs.example/detail/7?jid=7",
        ] {
            assert!(is_job_processed(url, Some(&db)).unwrap(), "{url}");
        }
        assert!(!is_job_processed("https://jobs.example/detail/7?jid=8", Some(&db)).unwrap());
    }

    #[test]
    fn test_online_backup_and_upsert() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("live.db");
        let bak_path = dir.path().join("backup.db");

        let rec = ApplicationRecord {
            id: "app_1".into(),
            company: "Acme".into(),
            title: "Rust Engineer".into(),
            job_url: "https://boards.greenhouse.io/acme/jobs/42".into(),
            platform: "Greenhouse".into(),
            status: "pending".into(),
            submission_type: "manual".into(),
            folder_name: "Acme_Rust_Engineer_1".into(),
            cv_filename: "CV_Acme.pdf".into(),
            has_cover_letter: true,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now_local_str(),
            updated_at: now_local_str(),
        };
        upsert_application(&rec, Some(&db_path)).unwrap();
        backup_db(&bak_path, Some(&db_path)).unwrap();

        let fetched = get_application("app_1", Some(&bak_path)).unwrap().unwrap();
        assert_eq!(fetched.company, "Acme");
        assert_eq!(fetched.platform, "Greenhouse");
    }
}
