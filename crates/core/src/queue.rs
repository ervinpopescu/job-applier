#![allow(clippy::too_many_arguments)]

use crate::db::{get_connection, init_db, ApplicationRecord, DbError};
use crate::utils::{now_local_str, now_utc_str};
use chrono::{Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

pub static QUEUE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static TAKEOVER_TRANSPORT_LOCK: TakeoverTransportLock = TakeoverTransportLock::new();

pub fn queue_lock() -> &'static Mutex<()> {
    QUEUE_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn takeover_lock() -> &'static TakeoverTransportLock {
    &TAKEOVER_TRANSPORT_LOCK
}

/// A process-wide fence whose guard may span an async transport write.
pub struct TakeoverTransportLock(AtomicBool);

#[derive(Debug)]
pub struct TakeoverLockError;

impl TakeoverTransportLock {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    pub fn lock(&self) -> Result<TakeoverTransportGuard<'_>, TakeoverLockError> {
        loop {
            if let Some(guard) = self.try_lock()? {
                return Ok(guard);
            }
            std::thread::yield_now();
        }
    }

    pub fn try_lock(&self) -> Result<Option<TakeoverTransportGuard<'_>>, TakeoverLockError> {
        if self
            .0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Ok(Some(TakeoverTransportGuard(self)))
        } else {
            Ok(None)
        }
    }
}

pub struct TakeoverTransportGuard<'a>(&'a TakeoverTransportLock);

impl Drop for TakeoverTransportGuard<'_> {
    fn drop(&mut self) {
        self.0 .0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeControl {
    pub is_paused: bool,
    pub is_stopped: bool,
    pub manual_takeover_owner: Option<String>,
    pub manual_takeover_expires_at: Option<String>,
    pub is_waiting_for_code: bool,
    pub pending_verification_code: Option<String>,
    pub browser_active: bool,
    pub browser_url: String,
    pub browser_page_text: String,
    pub browser_is_closed: bool,
    pub browser_updated_at: Option<String>,
    pub browser_job_id: Option<String>,
    pub browser_session_generation: Option<i64>,
    pub browser_shutdown_generation: Option<i64>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationJob {
    pub id: String,
    pub app_id: String,
    pub adapter: String,
    pub adapter_version: String,
    pub state: String,
    pub priority: i64,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<String>,
    pub fencing_generation: i64,
    pub checkpoint: Option<String>,
    pub attempt_count: i64,
    pub max_retries: i64,
    pub next_retry_at: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub is_cancelled: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationRecord {
    pub id: i64,
    pub notification_id: String,
    pub job_id: Option<String>,
    pub app_id: Option<String>,
    pub event_id: Option<i64>,
    pub category: String,
    pub severity: String,
    pub title: String,
    pub message: String,
    pub url: Option<String>,
    pub details_json: Option<String>,
    pub acknowledged: bool,
    pub acknowledged_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterControl {
    pub adapter_name: String,
    pub is_enabled: bool,
    pub confirmed_canary_count: i64,
    pub min_interval_seconds: i64,
    pub max_daily_submissions: i64,
    pub last_submission_at: Option<String>,
    pub updated_at: String,
}

pub fn get_runtime_control_on_conn(conn: &rusqlite::Connection) -> Result<RuntimeControl, DbError> {
    let row = conn.query_row(
        "SELECT is_paused, is_stopped, manual_takeover_owner, manual_takeover_expires_at,
                is_waiting_for_code, pending_verification_code, browser_active,
                COALESCE(browser_url, ''), COALESCE(browser_page_text, ''),
                browser_is_closed, browser_updated_at, browser_job_id,
                browser_session_generation, browser_shutdown_generation, updated_at
         FROM runtime_control WHERE id = 1;",
        [],
        |r| {
            Ok(RuntimeControl {
                is_paused: r.get::<_, i64>(0)? != 0,
                is_stopped: r.get::<_, i64>(1)? != 0,
                manual_takeover_owner: r.get(2)?,
                manual_takeover_expires_at: r.get(3)?,
                is_waiting_for_code: r.get::<_, i64>(4)? != 0,
                pending_verification_code: r.get(5)?,
                browser_active: r.get::<_, i64>(6)? != 0,
                browser_url: r.get(7)?,
                browser_page_text: r.get(8)?,
                browser_is_closed: r.get::<_, i64>(9)? != 0,
                browser_updated_at: r.get(10)?,
                browser_job_id: r.get(11)?,
                browser_session_generation: r.get(12)?,
                browser_shutdown_generation: r.get(13)?,
                updated_at: r.get(14)?,
            })
        },
    )?;
    Ok(row)
}

pub fn get_runtime_control(custom_path: Option<&Path>) -> Result<RuntimeControl, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    get_runtime_control_on_conn(&conn)
}

/// Reads `runtime_control` from an existing database read-only without creating
/// or initializing a missing database file.
pub fn get_existing_runtime_control(custom_path: Option<&Path>) -> Result<RuntimeControl, DbError> {
    let conn = crate::db::get_existing_readonly_connection(
        custom_path,
        std::time::Duration::from_secs(2),
    )?;
    get_runtime_control_on_conn(&conn)
}

pub fn worker_runtime_paused(custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    Ok(conn.query_row(
        "SELECT is_paused != 0 OR is_stopped != 0 OR
                (manual_takeover_owner IS NOT NULL AND manual_takeover_expires_at > datetime('now'))
         FROM runtime_control WHERE id = 1;",
        [],
        |row| row.get(0),
    )?)
}

pub fn worker_quiescence_acknowledged(custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    Ok(conn.query_row(
        "SELECT NOT EXISTS (
            SELECT 1 FROM automation_jobs j
            WHERE j.state IN ('claimed', 'navigating', 'filling', 'validating')
              AND NOT EXISTS (
                  SELECT 1 FROM runtime_control rc WHERE rc.id = 1
                    AND rc.browser_job_id = j.id
                    AND rc.browser_session_generation = j.fencing_generation
                    AND (rc.browser_is_closed = 1 OR EXISTS (
                        SELECT 1 FROM worker_quiescence_acks a
                        WHERE a.job_id = rc.browser_job_id
                          AND a.generation = rc.browser_session_generation
                          AND a.worker_session_id = rc.browser_worker_session_id
                          AND a.pause_request_id = rc.pause_request_id
                          AND rc.pause_request_id IS NOT NULL AND rc.is_paused = 1
                    ))
              )
         ) AND CASE WHEN browser_is_closed = 1 THEN 1 ELSE EXISTS (
            SELECT 1 FROM worker_quiescence_acks a
            WHERE a.job_id = runtime_control.browser_job_id
              AND a.generation = runtime_control.browser_session_generation
              AND a.worker_session_id = runtime_control.browser_worker_session_id
              AND a.pause_request_id = runtime_control.pause_request_id
              AND runtime_control.pause_request_id IS NOT NULL
              AND runtime_control.is_paused = 1
         ) END
         FROM runtime_control WHERE id = 1;",
        [],
        |row| row.get(0),
    )?)
}

pub fn publish_worker_browser_snapshot(
    job_id: &str,
    worker_id: &str,
    generation: i64,
    url: &str,
    title: &str,
    quiesced: bool,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    let _guard = queue_lock()
        .lock()
        .map_err(|_| DbError::Coordination("queue lock poisoned".into()))?;
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let updated = tx.execute(
        "UPDATE runtime_control
         SET browser_active = 1, browser_is_closed = 0, browser_url = ?1,
             browser_page_text = ?2, browser_updated_at = datetime('now'),
             browser_job_id = ?3, browser_session_generation = ?4,
             browser_worker_session_id = ?5, updated_at = datetime('now')
         WHERE id = 1 AND (?6 = 0 OR is_paused = 1) AND (
             EXISTS (
                 SELECT 1 FROM automation_jobs j WHERE j.id = ?3 AND j.lease_owner = ?5
                   AND j.fencing_generation = ?4 AND j.is_cancelled = 0
                   AND datetime(j.lease_expires_at) > datetime('now')
             ) OR (?6 = 1 AND is_paused = 1 AND browser_job_id = ?3
                   AND browser_session_generation = ?4 AND browser_worker_session_id = ?5)
         );",
        params![url, title, job_id, generation, worker_id, quiesced as i64],
    )?;
    if updated == 1 && quiesced {
        tx.execute(
            "INSERT OR IGNORE INTO worker_quiescence_acks (
                job_id, generation, worker_session_id, pause_request_id, acknowledged_at
             ) SELECT ?1, ?2, ?3, pause_request_id, datetime('now')
               FROM runtime_control WHERE id = 1 AND is_paused = 1
                 AND browser_job_id = ?1 AND browser_session_generation = ?2
                 AND browser_worker_session_id = ?3 AND pause_request_id IS NOT NULL;",
            params![job_id, generation, worker_id],
        )?;
    }
    tx.commit()?;
    Ok(updated == 1)
}

pub fn clear_worker_browser_snapshot(
    job_id: &str,
    generation: i64,
    custom_path: Option<&Path>,
) -> Result<(), DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    conn.execute(
        "UPDATE runtime_control
         SET browser_active = 0, browser_is_closed = 1, browser_url = '', browser_page_text = '',
             browser_updated_at = datetime('now'), browser_job_id = ?1,
             browser_session_generation = ?2, updated_at = datetime('now')
         WHERE id = 1 AND browser_job_id = ?1 AND browser_session_generation = ?2;",
        params![job_id, generation],
    )?;
    Ok(())
}

pub fn renew_quiesced_job(
    job_id: &str,
    worker_id: &str,
    generation: i64,
    lease_seconds: i64,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let updated = conn.execute(
        "UPDATE automation_jobs
         SET lease_expires_at = datetime('now', printf('%+d seconds', ?1)),
             updated_at = datetime('now')
         WHERE id = ?2 AND lease_owner = ?3 AND fencing_generation = ?4
           AND is_cancelled = 0 AND datetime(lease_expires_at) > datetime('now')
           AND EXISTS (SELECT 1 FROM runtime_control WHERE id = 1 AND is_paused = 1 AND is_stopped = 0);",
        params![lease_seconds, job_id, worker_id, generation],
    )?;
    Ok(updated == 1)
}

pub fn set_runtime_pause(paused: bool, custom_path: Option<&Path>) -> Result<(), DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let pause_request_id = paused.then(|| Uuid::new_v4().to_string());
    conn.execute(
        "UPDATE runtime_control
         SET is_paused = ?1, pause_request_id = ?2, updated_at = ?3 WHERE id = 1;",
        params![
            if paused { 1 } else { 0 },
            pause_request_id,
            now_local_str()
        ],
    )?;
    Ok(())
}

pub fn claim_takeover(
    owner: &str,
    ttl_seconds: i64,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    if !(1..=300).contains(&ttl_seconds) {
        return Err(DbError::Coordination(
            "takeover TTL must be between 1 and 300 seconds".into(),
        ));
    }
    init_db(custom_path)?;
    let _guard = takeover_lock().lock().unwrap();
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let expires = (Utc::now() + Duration::seconds(ttl_seconds))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let updated = tx.execute(
        "UPDATE runtime_control
         SET manual_takeover_owner = ?1, manual_takeover_expires_at = ?2, is_paused = 1,
             pause_request_id = ?3, updated_at = ?4
         WHERE id = 1
           AND (manual_takeover_owner IS NULL
                OR manual_takeover_expires_at IS NULL
                OR datetime(manual_takeover_expires_at) IS NULL
                OR datetime(manual_takeover_expires_at) <= datetime('now')
                OR manual_takeover_owner = ?1);",
        params![owner, expires, Uuid::new_v4().to_string(), now_local_str()],
    )?;
    tx.commit()?;
    Ok(updated == 1)
}

pub fn renew_takeover(
    owner: &str,
    ttl_seconds: i64,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    if !(1..=300).contains(&ttl_seconds) {
        return Err(DbError::Coordination(
            "takeover TTL must be between 1 and 300 seconds".into(),
        ));
    }
    init_db(custom_path)?;
    let _guard = takeover_lock().lock().unwrap();
    let conn = get_connection(custom_path)?;
    let now_utc = now_utc_str();
    let expires = (Utc::now() + Duration::seconds(ttl_seconds))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let updated = conn.execute(
        "UPDATE runtime_control
         SET manual_takeover_expires_at = ?1, updated_at = ?2
         WHERE id = 1 AND manual_takeover_owner = ?3 AND manual_takeover_expires_at > ?4;",
        params![expires, now_local_str(), owner, now_utc],
    )?;
    Ok(updated > 0)
}

pub fn release_takeover(owner: Option<&str>, custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let _guard = takeover_lock().lock().unwrap();
    let conn = get_connection(custom_path)?;
    let updated = if let Some(o) = owner {
        conn.execute(
            "UPDATE runtime_control
             SET manual_takeover_owner = NULL, manual_takeover_expires_at = NULL, updated_at = ?1
             WHERE id = 1 AND manual_takeover_owner = ?2;",
            params![now_local_str(), o],
        )?
    } else {
        conn.execute(
            "UPDATE runtime_control
             SET manual_takeover_owner = NULL, manual_takeover_expires_at = NULL, updated_at = ?1
             WHERE id = 1;",
            params![now_local_str()],
        )?
    };
    Ok(updated > 0)
}

pub fn record_event_on_conn(
    conn: &Connection,
    job_id: Option<&str>,
    app_id: Option<&str>,
    event_type: &str,
    level: &str,
    step: &str,
    message: &str,
    details: Option<&Value>,
) -> Result<i64, DbError> {
    let details_json = details.map(|d| d.to_string());
    conn.execute(
        "INSERT INTO automation_events (
            job_id, app_id, event_type, level, step, message, details_json, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8);",
        params![
            job_id,
            app_id,
            event_type,
            level,
            step,
            message,
            details_json,
            now_local_str()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn record_event(
    job_id: Option<&str>,
    app_id: Option<&str>,
    event_type: &str,
    level: &str,
    step: &str,
    message: &str,
    details: Option<&Value>,
    custom_path: Option<&Path>,
) -> Result<i64, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    record_event_on_conn(
        &conn, job_id, app_id, event_type, level, step, message, details,
    )
}

pub fn enqueue_notification_on_conn(
    conn: &Connection,
    category: &str,
    title: &str,
    message: &str,
    urgency: &str,
    severity: &str,
    job_id: Option<&str>,
    app_id: Option<&str>,
    url: Option<&str>,
    payload: Option<&Value>,
) -> Result<String, DbError> {
    let notif_id = Uuid::new_v4().to_string();
    let now = now_local_str();
    let payload_str = payload.map(|p| p.to_string());

    conn.execute(
        "INSERT INTO notifications (
            notification_id, job_id, app_id, category, severity, title, message, url, details_json, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10);",
        params![notif_id, job_id, app_id, category, severity, title, message, url, payload_str, now],
    )?;

    conn.execute(
        "INSERT INTO notification_outbox (
            id, status, category, urgency, title, message, url, payload_json, created_at
        ) VALUES (?1, 'pending', ?2, ?3, ?4, ?5, ?6, ?7, ?8);",
        params![
            notif_id,
            category,
            urgency,
            title,
            message,
            url,
            payload_str,
            now
        ],
    )?;

    Ok(notif_id)
}

pub fn enqueue_notification(
    category: &str,
    title: &str,
    message: &str,
    urgency: &str,
    severity: &str,
    job_id: Option<&str>,
    app_id: Option<&str>,
    url: Option<&str>,
    payload: Option<&Value>,
    custom_path: Option<&Path>,
) -> Result<String, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    enqueue_notification_on_conn(
        &conn, category, title, message, urgency, severity, job_id, app_id, url, payload,
    )
}

pub fn list_notifications(
    only_unacked: bool,
    limit: i64,
    custom_path: Option<&Path>,
) -> Result<Vec<NotificationRecord>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let sql = if only_unacked {
        "SELECT id, notification_id, job_id, app_id, event_id, category, severity, title, message, url, details_json, acknowledged, acknowledged_at, created_at
         FROM notifications WHERE acknowledged = 0 ORDER BY id DESC LIMIT ?1;"
    } else {
        "SELECT id, notification_id, job_id, app_id, event_id, category, severity, title, message, url, details_json, acknowledged, acknowledged_at, created_at
         FROM notifications ORDER BY id DESC LIMIT ?1;"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![limit], |r| {
            Ok(NotificationRecord {
                id: r.get(0)?,
                notification_id: r.get(1)?,
                job_id: r.get(2)?,
                app_id: r.get(3)?,
                event_id: r.get(4)?,
                category: r.get(5)?,
                severity: r.get(6)?,
                title: r.get(7)?,
                message: r.get(8)?,
                url: r.get(9)?,
                details_json: r.get(10)?,
                acknowledged: r.get::<_, i64>(11)? != 0,
                acknowledged_at: r.get(12)?,
                created_at: r.get(13)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn list_notifications_after_on_conn(
    conn: &rusqlite::Connection,
    after: Option<&str>,
    only_unacked: bool,
    limit: i64,
) -> Result<Vec<NotificationRecord>, DbError> {
    let after_id = match after {
        Some(value) if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {
            value.parse().ok()
        }
        Some(value) => conn
            .query_row(
                "SELECT id FROM notifications WHERE notification_id = ?1;",
                [value],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
        None => None,
    };
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<NotificationRecord> {
        Ok(NotificationRecord {
            id: row.get(0)?,
            notification_id: row.get(1)?,
            job_id: row.get(2)?,
            app_id: row.get(3)?,
            event_id: row.get(4)?,
            category: row.get(5)?,
            severity: row.get(6)?,
            title: row.get(7)?,
            message: row.get(8)?,
            url: row.get(9)?,
            details_json: row.get(10)?,
            acknowledged: row.get::<_, i64>(11)? != 0,
            acknowledged_at: row.get(12)?,
            created_at: row.get(13)?,
        })
    };
    let cols = "id, notification_id, job_id, app_id, event_id, category, severity, title, message, url, details_json, acknowledged, acknowledged_at, created_at";
    let rows = match (after_id, only_unacked) {
        (None, false) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {cols} FROM notifications ORDER BY id DESC LIMIT ?1;"
            ))?;
            let r = stmt
                .query_map(params![limit], map_row)?
                .collect::<Result<Vec<_>, _>>()?;
            r
        }
        (None, true) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {cols} FROM notifications WHERE acknowledged = 0 ORDER BY id DESC LIMIT ?1;"
            ))?;
            let r = stmt
                .query_map(params![limit], map_row)?
                .collect::<Result<Vec<_>, _>>()?;
            r
        }
        (Some(aid), false) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {cols} FROM notifications WHERE id > ?1 ORDER BY id ASC LIMIT ?2;"
            ))?;
            let r = stmt
                .query_map(params![aid, limit], map_row)?
                .collect::<Result<Vec<_>, _>>()?;
            r
        }
        (Some(aid), true) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {cols} FROM notifications WHERE acknowledged = 0 AND id > ?1 ORDER BY id ASC LIMIT ?2;"
            ))?;
            let r = stmt
                .query_map(params![aid, limit], map_row)?
                .collect::<Result<Vec<_>, _>>()?;
            r
        }
    };
    Ok(rows)
}

pub fn list_notifications_after(
    after: Option<&str>,
    only_unacked: bool,
    limit: i64,
    custom_path: Option<&Path>,
) -> Result<Vec<NotificationRecord>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    list_notifications_after_on_conn(&conn, after, only_unacked, limit)
}

pub fn ack_notification(
    notification_id: &str,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let n = conn.execute(
        "UPDATE notifications SET acknowledged = 1, acknowledged_at = ?1 WHERE notification_id = ?2;",
        params![now_local_str(), notification_id],
    )?;
    Ok(n > 0)
}

pub fn ack_all_notifications(custom_path: Option<&Path>) -> Result<usize, DbError> {
    ack_notifications(None, custom_path)
}

/// Acknowledges unread notifications, only those with `id <= up_to_id` when given.
pub fn ack_notifications(
    up_to_id: Option<i64>,
    custom_path: Option<&Path>,
) -> Result<usize, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let n = conn.execute(
        "UPDATE notifications SET acknowledged = 1, acknowledged_at = ?1
         WHERE acknowledged = 0 AND (?2 IS NULL OR id <= ?2);",
        params![now_local_str(), up_to_id],
    )?;
    Ok(n)
}

pub fn delete_notification(
    notification_id: &str,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let n = conn.execute(
        "DELETE FROM notifications WHERE notification_id = ?1;",
        params![notification_id],
    )?;
    Ok(n > 0)
}

pub fn clear_notifications(custom_path: Option<&Path>) -> Result<usize, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let n = conn.execute("DELETE FROM notifications;", [])?;
    Ok(n)
}

fn insert_ready_job(
    conn: &rusqlite::Connection,
    app_id: &str,
    adapter: &str,
    priority: i64,
    now: &str,
) -> Result<String, DbError> {
    let job_id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO automation_jobs (
            id, app_id, adapter, state, priority, created_at, updated_at
        ) VALUES (?1, ?2, ?3, 'ready', ?4, ?5, ?6);",
        params![job_id, app_id, adapter, priority, now, now],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO automation_job_status (job_id, app_id, state, step, updated_at)
         VALUES (?1, ?2, 'ready', 'queued', ?3);",
        params![job_id, app_id, now],
    )?;
    Ok(job_id)
}

pub fn enqueue_job(
    app_id: &str,
    adapter: &str,
    priority: i64,
    custom_path: Option<&Path>,
) -> Result<String, DbError> {
    init_db(custom_path)?;
    let _guard = queue_lock().lock().unwrap();
    let conn = get_connection(custom_path)?;
    let now = now_local_str();
    insert_ready_job(&conn, app_id, adapter, priority, &now)
}

/// IDs of all applications that already had an automation job.
pub fn app_ids_with_jobs(custom_path: Option<&Path>) -> Result<HashSet<String>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let mut statement = conn.prepare("SELECT DISTINCT app_id FROM automation_jobs;")?;
    let ids = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// True when `app_id` has a job that can still run or waits for the operator.
pub fn has_live_job(app_id: &str, custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM automation_jobs
             WHERE app_id = ?1 AND is_cancelled = 0
               AND state NOT IN ('applied', 'cancelled', 'failed_retryable', 'failed_permanent', 'skipped')
         );",
        params![app_id],
        |r| r.get(0),
    )?)
}

/// Eligibility predicate enforced atomically when requeuing an application.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequeueEligibility<'a> {
    pub status_filter: Option<&'a str>,
    pub exclude_dismissed: bool,
}

impl RequeueEligibility<'_> {
    pub fn matches(&self, status: &str) -> bool {
        self.status_filter
            .is_none_or(|filter| status.eq_ignore_ascii_case(filter))
            && !(self.exclude_dismissed && status.eq_ignore_ascii_case("dismissed"))
    }
}

fn enqueue_or_requeue_job_on_tx(
    tx: &Connection,
    app_id: &str,
    adapter: &str,
    priority: i64,
    now: &str,
) -> Result<String, DbError> {
    let active_job_id: Option<String> = tx
        .query_row(
            "SELECT id FROM automation_jobs
             WHERE app_id = ?1
               AND is_cancelled = 0
               AND state IN ('ready', 'claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying')
             ORDER BY updated_at DESC, rowid DESC
             LIMIT 1;",
            params![app_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(job_id) = active_job_id {
        return Ok(job_id);
    }

    let existing_job_id: Option<String> = tx
        .query_row(
            "SELECT id FROM automation_jobs
             WHERE app_id = ?1
             ORDER BY updated_at DESC, rowid DESC
             LIMIT 1;",
            params![app_id],
            |r| r.get(0),
        )
        .optional()?;

    if let Some(job_id) = existing_job_id {
        tx.execute(
            "UPDATE automation_jobs
             SET adapter = ?1,
                 state = 'ready',
                 priority = ?2,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 fencing_generation = fencing_generation + 1,
                 attempt_count = 0,
                 next_retry_at = NULL,
                 is_cancelled = 0,
                 error_code = NULL,
                 error_message = NULL,
                 updated_at = ?3
             WHERE id = ?4;",
            params![adapter, priority, now, job_id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO automation_job_status (job_id, app_id, state, step, updated_at)
             VALUES (?1, ?2, 'ready', 'queued', ?3);",
            params![job_id, app_id, now],
        )?;
        Ok(job_id)
    } else {
        insert_ready_job(tx, app_id, adapter, priority, now)
    }
}

/// Enqueues a new automation job or resets the latest inactive job for `app_id` back to `'ready'`.
///
/// Active non-cancelled jobs (`ready`, `claimed`, `navigating`, `filling`, `validating`,
/// `submit_intent`, `verifying`) are reused instead of inserting duplicate queue entries.
pub fn enqueue_or_requeue_job(
    app_id: &str,
    adapter: &str,
    priority: i64,
    custom_path: Option<&Path>,
) -> Result<String, DbError> {
    init_db(custom_path)?;
    let _guard = queue_lock().lock().unwrap();
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_local_str();
    let job_id = enqueue_or_requeue_job_on_tx(&tx, app_id, adapter, priority, &now)?;
    tx.commit()?;
    Ok(job_id)
}

/// Runs `action` inside the process write lock and a SQLite `BEGIN IMMEDIATE`
/// transaction. If `COMMIT;` fails, `rollback_side_effect` runs while the write
/// lock is still held so no concurrent writer observes an un-restored file move.
pub fn with_immediate_write_tx<T, E, F, R, M>(
    conn: &mut Connection,
    action: F,
    rollback_side_effect: R,
    map_tx_err: M,
) -> Result<T, E>
where
    F: FnOnce(&Connection) -> Result<T, E>,
    R: FnOnce() -> Result<(), String>,
    M: Fn(String) -> E,
{
    let _guard = queue_lock().lock().unwrap_or_else(|e| e.into_inner());
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| map_tx_err(format!("Failed to start write transaction: {e}")))?;
    let outcome = action(&tx)?;
    // Not `tx.commit()`: that releases the write lock on failure, before the
    // folder is back. Here `tx` rolls back on drop, after the restore.
    if let Err(commit_err) = tx.execute_batch("COMMIT;") {
        return match rollback_side_effect() {
            Ok(()) => Err(map_tx_err(format!(
                "Failed to commit transaction: {commit_err}"
            ))),
            Err(rb_err) => Err(map_tx_err(format!(
                "Failed to commit transaction: {commit_err}; {rb_err}"
            ))),
        };
    }
    Ok(outcome)
}

/// Conditionally marks an application pending and enqueues its automation job
/// on an already-open write transaction. Returns `Ok(None)` when the row no
/// longer satisfies `eligibility`.
pub fn requeue_application_on_tx(
    tx: &Connection,
    record: &ApplicationRecord,
    is_existing: bool,
    eligibility: RequeueEligibility<'_>,
    priority: i64,
) -> Result<Option<String>, String> {
    let now = now_local_str();
    let exclude_dismissed = i64::from(eligibility.exclude_dismissed);

    let changed = if is_existing {
        tx.execute(
            "UPDATE applications
             SET status = 'pending',
                 folder_name = CASE WHEN ?1 != '' THEN ?1 ELSE folder_name END,
                 platform = CASE WHEN TRIM(platform) = '' AND ?2 != '' THEN ?2 ELSE platform END,
                 updated_at = ?3
             WHERE id = ?4
               AND (?5 IS NULL OR LOWER(status) = LOWER(?5))
               AND (?6 = 0 OR LOWER(status) != 'dismissed');",
            params![
                record.folder_name,
                record.platform,
                now,
                record.id,
                eligibility.status_filter,
                exclude_dismissed,
            ],
        )
    } else {
        tx.execute(
            "INSERT INTO applications (
                id, company, title, job_url, platform, status, submission_type,
                folder_name, cv_filename, has_cover_letter, proof_screenshot,
                notes, has_artifacts, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(id) DO UPDATE SET
                 status = 'pending',
                 folder_name = CASE WHEN applications.folder_name = '' AND excluded.folder_name != ''
                                    THEN excluded.folder_name ELSE applications.folder_name END,
                 platform = CASE WHEN TRIM(applications.platform) = '' AND excluded.platform != ''
                                 THEN excluded.platform ELSE applications.platform END,
                 updated_at = excluded.updated_at
             WHERE (?15 IS NULL OR LOWER(applications.status) = LOWER(?15))
               AND (?16 = 0 OR LOWER(applications.status) != 'dismissed');",
            params![
                record.id,
                record.company,
                record.title,
                record.job_url,
                record.platform,
                record.submission_type,
                record.folder_name,
                record.cv_filename,
                i64::from(record.has_cover_letter),
                record.proof_screenshot,
                record.notes,
                i64::from(record.has_artifacts),
                record.created_at,
                now,
                eligibility.status_filter,
                exclude_dismissed,
            ],
        )
    }
    .map_err(|e| format!("Failed to update application record: {e}"))?;

    if changed == 0 {
        return Ok(None);
    }

    let current_platform: String = tx
        .query_row(
            "SELECT platform FROM applications WHERE id = ?1;",
            params![record.id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| record.platform.clone());
    let adapter = {
        let lower = current_platform.trim().to_lowercase();
        if lower.is_empty() {
            "generic".to_string()
        } else {
            lower
        }
    };
    let job_id = enqueue_or_requeue_job_on_tx(tx, &record.id, &adapter, priority, &now)
        .map_err(|e| format!("Failed to enqueue automation job: {e}"))?;
    Ok(Some(job_id))
}

/// Conditionally marks an application pending, enqueues its automation job,
/// and runs `before_commit` (such as moving the applied folder) inside one
/// immediate transaction. Returns `Ok(None)` without running `before_commit`
/// when the row no longer satisfies `eligibility`. If the commit fails,
/// `rollback_side_effect` runs while the write lock is still held, and its
/// error is reported rather than ignored.
pub fn requeue_application_and_enqueue_job<F, R>(
    record: &ApplicationRecord,
    is_existing: bool,
    eligibility: RequeueEligibility<'_>,
    priority: i64,
    custom_path: Option<&Path>,
    before_commit: F,
    rollback_side_effect: R,
) -> Result<Option<String>, String>
where
    F: FnOnce() -> Result<(), String>,
    R: FnOnce() -> Result<(), String>,
{
    init_db(custom_path).map_err(|e| format!("Failed to initialize database: {e}"))?;
    let mut conn =
        get_connection(custom_path).map_err(|e| format!("Failed to open database: {e}"))?;
    with_immediate_write_tx(
        &mut conn,
        |tx| {
            let Some(job_id) =
                requeue_application_on_tx(tx, record, is_existing, eligibility, priority)?
            else {
                return Ok(None);
            };
            before_commit()?;
            Ok(Some(job_id))
        },
        rollback_side_effect,
        |e| e,
    )
}

fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<AutomationJob> {
    Ok(AutomationJob {
        id: r.get("id")?,
        app_id: r.get("app_id")?,
        adapter: r.get("adapter")?,
        adapter_version: r.get("adapter_version")?,
        state: r.get("state")?,
        priority: r.get("priority")?,
        lease_owner: r.get("lease_owner")?,
        lease_expires_at: r.get("lease_expires_at")?,
        fencing_generation: r.get("fencing_generation")?,
        checkpoint: r.get("checkpoint")?,
        attempt_count: r.get("attempt_count")?,
        max_retries: r.get("max_retries")?,
        next_retry_at: r.get("next_retry_at")?,
        error_code: r.get("error_code")?,
        error_message: r.get("error_message")?,
        is_cancelled: r.get::<_, i64>("is_cancelled")? != 0,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

pub fn claim_next_job(
    worker_id: &str,
    lease_seconds: i64,
    custom_path: Option<&Path>,
) -> Result<Option<AutomationJob>, DbError> {
    init_db(custom_path)?;
    let _guard = queue_lock().lock().unwrap();
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let (paused, stopped, takeover_active): (i64, i64, i64) = tx.query_row(
        "SELECT is_paused, is_stopped,
                CASE WHEN manual_takeover_owner IS NOT NULL
                          AND manual_takeover_expires_at > datetime('now') THEN 1 ELSE 0 END
         FROM runtime_control WHERE id = 1;",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if paused != 0 || stopped != 0 || takeover_active != 0 {
        return Ok(None);
    }

    let now_str = now_utc_str();
    let retry_now_str = now_local_str();
    let expires_str = (Utc::now() + Duration::seconds(lease_seconds))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    let candidate: Option<String> = tx
        .query_row(
            "SELECT j.id FROM automation_jobs j
             JOIN applications a ON a.id = j.app_id
             WHERE j.is_cancelled = 0
               AND LOWER(a.status) NOT IN ('dismissed', 'applied', 'skipped')
               AND (
                   j.state = 'ready'
                   OR (j.state = 'retry_wait' AND (j.next_retry_at IS NULL OR j.next_retry_at <= ?2))
                   OR (j.state IN ('claimed','navigating','filling','validating')
                       AND j.lease_expires_at IS NOT NULL AND j.lease_expires_at <= ?1)
               )
             ORDER BY j.priority DESC, j.created_at ASC, j.rowid ASC
             LIMIT 1;",
            params![now_str, retry_now_str],
            |r| r.get(0),
        )
        .optional()?;

    let Some(job_id) = candidate else {
        return Ok(None);
    };

    tx.execute(
        "UPDATE automation_jobs
         SET state = 'claimed',
             lease_owner = ?1,
             lease_expires_at = ?2,
             fencing_generation = fencing_generation + 1,
             attempt_count = attempt_count + 1,
             updated_at = ?3
         WHERE id = ?4;",
        params![worker_id, expires_str, now_str, job_id],
    )?;

    let job = tx.query_row(
        "SELECT * FROM automation_jobs WHERE id = ?1;",
        params![job_id],
        row_to_job,
    )?;

    tx.execute(
        "UPDATE automation_job_status
         SET state = 'claimed', worker_id = ?1, lease_generation = ?2, updated_at = ?3
         WHERE job_id = ?4;",
        params![worker_id, job.fencing_generation, now_str, job.id],
    )?;

    tx.commit()?;
    Ok(Some(job))
}

pub fn heartbeat_job(
    job_id: &str,
    worker_id: &str,
    generation: i64,
    lease_seconds: i64,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let updated = conn.execute(
        "UPDATE automation_jobs
         SET lease_expires_at = datetime('now', printf('%+d seconds', ?1)),
             updated_at = strftime('%Y-%m-%d %H:%M:%S', 'now')
         WHERE id = ?2 AND lease_owner = ?3 AND fencing_generation = ?4
           AND state IN ('claimed', 'navigating', 'filling', 'validating')
           AND is_cancelled = 0 AND datetime(lease_expires_at) > datetime('now')
           AND EXISTS (SELECT 1 FROM runtime_control WHERE id = 1 AND is_stopped = 0
             AND is_paused = 0 AND NOT (manual_takeover_owner IS NOT NULL
               AND manual_takeover_expires_at > datetime('now')));",
        params![lease_seconds, job_id, worker_id, generation],
    )?;
    Ok(updated > 0)
}

pub fn browser_job_active_on_connection(conn: &Connection) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM runtime_control WHERE id = 1 AND browser_is_closed = 0
               AND browser_job_id IS NOT NULL
             UNION ALL
             SELECT 1 FROM automation_jobs WHERE is_cancelled = 0
               AND state IN ('claimed', 'navigating', 'filling', 'validating', 'submit_intent',
                             'verifying', 'auth_required', 'mfa_required', 'captcha_required',
                             'unknown_question', 'ambiguous_submission')
               AND lease_owner IS NOT NULL AND lease_expires_at IS NOT NULL
               AND datetime(lease_expires_at) > datetime('now')
         );",
        [],
        |row| row.get::<_, i64>(0).map(|value| value != 0),
    )?)
}

pub fn browser_job_active(custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    browser_job_active_on_connection(&conn)
}

pub fn transition_job_state(
    job_id: &str,
    new_state: &str,
    worker_id: Option<&str>,
    expected_generation: Option<i64>,
    checkpoint: Option<&str>,
    error_code: Option<&str>,
    error_message: Option<&str>,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_utc_str();
    let redacted_error = error_message.map(|msg| redact_error_message(msg, 512));
    let updated = if new_state == "cancelled" && worker_id.is_none() {
        tx.execute(
            "UPDATE automation_jobs
             SET state = 'cancelled', is_cancelled = 1,
                 fencing_generation = fencing_generation + 1,
                 lease_owner = NULL, lease_expires_at = NULL,
                 checkpoint = COALESCE(?1, checkpoint),
                 error_code = COALESCE(?2, error_code),
                 error_message = COALESCE(?3, error_message), updated_at = ?4
             WHERE id = ?5 AND is_cancelled = 0;",
            params![
                checkpoint,
                error_code,
                redacted_error.as_deref(),
                now,
                job_id
            ],
        )?
    } else if let (Some(w), Some(g)) = (worker_id, expected_generation) {
        tx.execute(
            "UPDATE automation_jobs
             SET state = ?1, checkpoint = COALESCE(?2, checkpoint),
                 error_code = COALESCE(?3, error_code),
                 error_message = COALESCE(?4, error_message),
                 updated_at = ?5
             WHERE id = ?6 AND lease_owner = ?7 AND fencing_generation = ?8
               AND state IN ('claimed', 'navigating', 'filling', 'validating')
               AND is_cancelled = 0 AND datetime(lease_expires_at) > datetime('now');",
            params![
                new_state,
                checkpoint,
                error_code,
                redacted_error.as_deref(),
                now,
                job_id,
                w,
                g
            ],
        )?
    } else {
        tx.execute(
            "UPDATE automation_jobs
             SET state = ?1, checkpoint = COALESCE(?2, checkpoint),
                 error_code = COALESCE(?3, error_code),
                 error_message = COALESCE(?4, error_message),
                 updated_at = ?5
             WHERE id = ?6;",
            params![
                new_state,
                checkpoint,
                error_code,
                redacted_error.as_deref(),
                now,
                job_id
            ],
        )?
    };
    if updated > 0 {
        tx.execute(
            "UPDATE automation_job_status SET state = ?1, step = COALESCE(?2, step), updated_at = ?3 WHERE job_id = ?4;",
            params![new_state, checkpoint, now, job_id],
        )?;
    }
    tx.commit()?;
    Ok(updated > 0)
}

/// Releases a job back to `ready` after a launch-environment failure without consuming an attempt.
pub fn release_job_after_launch_failure(
    job_id: &str,
    worker_id: &str,
    expected_generation: i64,
    error_code: &str,
    error_message: &str,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_utc_str();
    let redacted_error = redact_error_message(error_message, 512);
    let updated = tx.execute(
        "UPDATE automation_jobs
         SET state = 'ready',
             lease_owner = NULL,
             lease_expires_at = NULL,
             fencing_generation = fencing_generation + 1,
             attempt_count = MAX(0, attempt_count - 1),
             checkpoint = 'error',
             error_code = ?1,
             error_message = ?2,
             updated_at = ?3
         WHERE id = ?4
           AND lease_owner = ?5
           AND fencing_generation = ?6
           AND state IN ('claimed', 'navigating', 'filling', 'validating')
           AND is_cancelled = 0
           AND datetime(lease_expires_at) > datetime('now');",
        params![
            error_code,
            redacted_error,
            now,
            job_id,
            worker_id,
            expected_generation
        ],
    )?;
    if updated > 0 {
        tx.execute(
            "UPDATE automation_job_status
             SET state = 'ready', step = 'error', updated_at = ?1
             WHERE job_id = ?2;",
            params![now, job_id],
        )?;
    }
    tx.commit()?;
    Ok(updated > 0)
}

pub fn complete_worker_job(
    job_id: &str,
    app_id: &str,
    worker_id: &str,
    generation: i64,
    new_state: &str,
    checkpoint: &str,
    application_status: Option<&str>,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_utc_str();
    let updated = tx.execute(
        "UPDATE automation_jobs SET state = ?1, checkpoint = ?2, updated_at = ?3
         WHERE id = ?4 AND app_id = ?5 AND lease_owner = ?6 AND fencing_generation = ?7
           AND state IN ('claimed', 'navigating', 'filling', 'validating')
           AND is_cancelled = 0 AND datetime(lease_expires_at) > datetime('now');",
        params![new_state, checkpoint, now, job_id, app_id, worker_id, generation],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE automation_job_status SET state = ?1, step = ?2, updated_at = ?3 WHERE job_id = ?4;",
        params![new_state, checkpoint, now, job_id],
    )?;
    if let Some(status) = application_status {
        tx.execute(
            "UPDATE applications SET status = ?1, updated_at = ?2 WHERE id = ?3;",
            params![status, now, app_id],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn resolve_job(
    job_id: &str,
    resolution_type: &str,
    answer_value: &str,
    question_key: &str,
    approved_scope: &str,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row: Option<(String, String, String, i64)> = tx
        .query_row(
            "SELECT id, app_id, state, fencing_generation FROM automation_jobs
             WHERE id = ?1 OR app_id = ?1 ORDER BY created_at DESC LIMIT 1;",
            [job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((actual_id, app_id, previous_state, generation)) = row else {
        return Ok(false);
    };
    if !matches!(
        previous_state.as_str(),
        "auth_required"
            | "mfa_required"
            | "captcha_required"
            | "unknown_question"
            | "site_changed"
            | "ambiguous_submission"
            | "skipped"
    ) {
        return Ok(false);
    }
    let answer_to_store = if resolution_type == "answer" {
        let scope_trimmed = approved_scope.trim();
        let effective_scope = if scope_trimmed.eq_ignore_ascii_case("job") {
            format!("job:{actual_id}")
        } else if scope_trimmed.eq_ignore_ascii_case("employer") {
            let company: Option<String> = tx
                .query_row(
                    "SELECT company FROM applications WHERE id = ?1;",
                    [&app_id],
                    |row| row.get(0),
                )
                .optional()?;
            company
                .as_deref()
                .and_then(normalize_employer_scope_key)
                .unwrap_or_else(|| format!("job:{actual_id}"))
        } else if scope_trimmed.eq_ignore_ascii_case("global") || scope_trimmed.is_empty() {
            "global".to_string()
        } else {
            return Err(DbError::InvalidInput(format!(
                "unsupported approved_scope '{scope_trimmed}'"
            )));
        };
        let normalized_key = canonical_approval_question_key(question_key);
        let existing_status: Option<String> = tx
            .query_row(
                "SELECT approval_status FROM approved_answers WHERE question_key = ?1 AND scope = ?2;",
                params![&normalized_key, &effective_scope],
                |row| row.get(0),
            )
            .optional()?;
        if existing_status.as_deref() == Some("revoked") {
            return Err(DbError::InvalidInput(format!(
                "approved answer '{normalized_key}' in scope '{effective_scope}' is revoked"
            )));
        }
        Some((normalized_key, effective_scope))
    } else {
        None
    };
    let now = now_local_str();
    let updated = tx.execute(
        "UPDATE automation_jobs SET state = 'ready', is_cancelled = 0, lease_owner = NULL,
             lease_expires_at = NULL, fencing_generation = fencing_generation + 1,
             error_code = NULL, error_message = NULL, next_retry_at = NULL, updated_at = ?1
         WHERE id = ?2 AND state = ?3 AND fencing_generation = ?4;",
        params![now, actual_id, previous_state, generation],
    )?;
    if updated != 1 {
        return Ok(false);
    }
    if let Some((normalized_key, effective_scope)) = answer_to_store {
        let answer_id = format!("ans_{}", Uuid::new_v4().simple());
        tx.execute(
            "INSERT INTO approved_answers (
                 id, question_key, answer_value, provenance, sensitivity_class, scope,
                 approval_status, expires_at, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'manual_approval', 'standard', ?4, 'approved', NULL, ?5, ?5)
             ON CONFLICT(question_key, scope) DO UPDATE SET
                 answer_value = excluded.answer_value,
                 expires_at = CASE
                     WHEN approved_answers.expires_at IS NOT NULL
                          AND trim(approved_answers.expires_at) != ''
                          AND datetime(approved_answers.expires_at) <= datetime('now')
                     THEN NULL
                     ELSE approved_answers.expires_at
                 END,
                 revision = approved_answers.revision + 1,
                 updated_at = excluded.updated_at;",
            params![
                answer_id,
                normalized_key,
                answer_value.trim(),
                effective_scope,
                now
            ],
        )?;
    }
    tx.execute(
        "UPDATE automation_job_status SET state = 'ready', step = 'resolved', updated_at = ?1 WHERE job_id = ?2;",
        params![now, actual_id],
    )?;
    if matches!(
        previous_state.as_str(),
        "ambiguous_submission" | "failed" | "skipped"
    ) {
        tx.execute(
            "UPDATE applications SET status = 'pending', updated_at = ?1
             WHERE id = ?2 AND status IN ('ambiguous', 'failed', 'skipped');",
            params![now, app_id],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

fn canonical_approval_question_key(key: &str) -> String {
    let trimmed = key.trim();
    if let Some(rest) = trimmed
        .strip_prefix("field:")
        .or_else(|| trimmed.strip_prefix("FIELD:"))
    {
        if let Some((site, field_id)) = rest.split_once(':') {
            let site = site.trim().to_ascii_lowercase();
            let field_id = field_id.trim();
            if !site.is_empty() && !field_id.is_empty() {
                return format!("field:{site}:{field_id}");
            }
        }
    }
    trimmed.to_lowercase()
}

fn normalize_employer_scope_key(company: &str) -> Option<String> {
    let mut canonical = String::new();
    let mut prev_ws = true;
    for ch in company.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                canonical.push(' ');
                prev_ws = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                canonical.push(lc);
            }
            prev_ws = false;
        }
    }
    let canonical = canonical.trim();
    let placeholder_check: String = canonical
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    if canonical.is_empty()
        || matches!(
            placeholder_check.trim_matches('_'),
            "unknown"
                | "unknown_company"
                | "n_a"
                | "na"
                | "none"
                | "null"
                | "tbd"
                | "confidential"
                | "anonymous"
                | "not_specified"
                | "unspecified"
                | "missing"
                | "unlisted"
        )
    {
        return None;
    }
    let mut encoded = String::with_capacity(canonical.len() + 16);
    encoded.push_str("employer:");
    for byte in canonical.as_bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            encoded.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "%{byte:02x}");
        }
    }
    Some(encoded)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedApprovedAnswer {
    pub key: String,
    pub value: String,
    /// Scope precedence rank: 1 = global, 2 = employer, 3 = job.
    pub scope_rank: u8,
}

/// Loads non-expired approved screening replies applicable to `job_id` while
/// preserving each answer's scope rank (`3 = job > 2 = employer > 1 = global`).
pub fn load_scoped_approved_answers_for_job(
    job_id: &str,
    custom_path: Option<&Path>,
) -> Result<Vec<ScopedApprovedAnswer>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let job_scope = format!("job:{job_id}");
    let employer_scope = conn
        .query_row(
            "SELECT a.company
             FROM automation_jobs j
             JOIN applications a ON a.id = j.app_id
             WHERE j.id = ?1;",
            [job_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .as_deref()
        .and_then(normalize_employer_scope_key);

    let mut by_key: std::collections::HashMap<String, ScopedApprovedAnswer> =
        std::collections::HashMap::new();
    let mut collect_rows = |rows: Vec<(String, String, u8)>| {
        for (key, value, scope_rank) in rows {
            let norm_key = canonical_approval_question_key(&key);
            let norm_val = value.trim().to_string();
            if !norm_key.is_empty() && !norm_val.is_empty() {
                by_key.insert(
                    norm_key.clone(),
                    ScopedApprovedAnswer {
                        key: norm_key,
                        value: norm_val,
                        scope_rank,
                    },
                );
            }
        }
    };

    if let Some(emp_scope) = employer_scope {
        let mut stmt = conn.prepare(
            "SELECT question_key, answer_value,
                    CASE
                        WHEN scope = 'global' THEN 1
                        WHEN scope = ?1 THEN 2
                        ELSE 3
                    END AS scope_rank
             FROM approved_answers
             WHERE approval_status = 'approved'
               AND (expires_at IS NULL OR trim(expires_at) = '' OR datetime(expires_at) > datetime('now'))
               AND scope IN ('global', ?1, ?2)
             ORDER BY scope_rank ASC, revision ASC;",
        )?;
        let rows = stmt
            .query_map(params![emp_scope, job_scope], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u8>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        collect_rows(rows);
    } else {
        let mut stmt = conn.prepare(
            "SELECT question_key, answer_value,
                    CASE
                        WHEN scope = 'global' THEN 1
                        ELSE 3
                    END AS scope_rank
             FROM approved_answers
             WHERE approval_status = 'approved'
               AND (expires_at IS NULL OR trim(expires_at) = '' OR datetime(expires_at) > datetime('now'))
               AND scope IN ('global', ?1)
             ORDER BY scope_rank ASC, revision ASC;",
        )?;
        let rows = stmt
            .query_map([job_scope], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u8>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        collect_rows(rows);
    }

    let mut out: Vec<ScopedApprovedAnswer> = by_key.into_values().collect();
    out.sort_by(|a, b| {
        b.scope_rank
            .cmp(&a.scope_rank)
            .then_with(|| a.key.cmp(&b.key))
    });
    Ok(out)
}

/// Loads non-expired approved screening replies applicable to `job_id`, preferring
/// job-scoped answers over employer-scoped (matched by normalized employer key)
/// over global answers.
pub fn load_approved_answers_for_job(
    job_id: &str,
    custom_path: Option<&Path>,
) -> Result<std::collections::HashMap<String, String>, DbError> {
    let scoped = load_scoped_approved_answers_for_job(job_id, custom_path)?;
    Ok(scoped
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect())
}

pub fn operator_transition_job_state(
    job_id: &str,
    new_state: &str,
    checkpoint: Option<&str>,
    application_status: Option<&str>,
    custom_path: Option<&Path>,
) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let app_id: Option<String> = tx
        .query_row(
            "SELECT app_id FROM automation_jobs WHERE id = ?1;",
            [job_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(app_id) = app_id else {
        return Ok(false);
    };
    let now = now_local_str();
    let updated = tx.execute(
        "UPDATE automation_jobs
         SET state = ?1, lease_owner = NULL, lease_expires_at = NULL,
             fencing_generation = fencing_generation + 1,
             checkpoint = COALESCE(?2, checkpoint), updated_at = ?3
         WHERE id = ?4 AND is_cancelled = 0;",
        params![new_state, checkpoint, now, job_id],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE automation_job_status
         SET state = ?1, step = COALESCE(?2, step), updated_at = ?3
         WHERE job_id = ?4;",
        params![new_state, checkpoint, now, job_id],
    )?;
    if let Some(status) = application_status {
        tx.execute(
            "UPDATE applications SET status = ?1, updated_at = ?2 WHERE id = ?3;",
            params![status, now, app_id],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn dismiss_application(app_id: &str, custom_path: Option<&Path>) -> Result<bool, DbError> {
    init_db(custom_path)?;
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_local_str();
    let updated = tx.execute(
        "UPDATE applications
         SET status = 'dismissed',
             notes = CASE WHEN notes = '' THEN 'Dismissed from Web Dashboard'
                          ELSE notes || ' | Dismissed from Web Dashboard' END,
             updated_at = ?1
         WHERE id = ?2;",
        params![now, app_id],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    let job_ids = {
        let mut statement = tx.prepare(
            "SELECT id FROM automation_jobs WHERE app_id = ?1 AND is_cancelled = 0
             AND (lease_owner IS NOT NULL OR state IN (
                 'ready', 'retry_wait', 'claimed', 'navigating', 'filling', 'validating',
                 'submit_intent', 'verifying', 'auth_required', 'mfa_required',
                 'captcha_required', 'unknown_question', 'site_changed', 'ambiguous_submission'
             ));",
        )?;
        let rows = statement.query_map([app_id], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for id in job_ids {
        tx.execute(
            "UPDATE automation_jobs
             SET state = 'cancelled', is_cancelled = 1,
                 fencing_generation = fencing_generation + 1,
                 lease_owner = NULL, lease_expires_at = NULL, updated_at = ?1
             WHERE id = ?2;",
            params![now, id],
        )?;
        tx.execute(
            "UPDATE automation_job_status
             SET state = 'cancelled', step = 'dismissed', updated_at = ?1
             WHERE job_id = ?2;",
            params![now, id],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn get_adapter_control(
    adapter_name: &str,
    custom_path: Option<&Path>,
) -> Result<Option<AdapterControl>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let ctrl = conn
        .query_row(
            "SELECT adapter_name, is_enabled, confirmed_canary_count, min_interval_seconds,
                    max_daily_submissions, last_submission_at, updated_at
             FROM adapter_controls WHERE adapter_name = ?1;",
            params![adapter_name],
            |r| {
                Ok(AdapterControl {
                    adapter_name: r.get(0)?,
                    is_enabled: r.get::<_, i64>(1)? != 0,
                    confirmed_canary_count: r.get(2)?,
                    min_interval_seconds: r.get(3)?,
                    max_daily_submissions: r.get(4)?,
                    last_submission_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            },
        )
        .optional()?;
    Ok(ctrl)
}

pub fn get_automation_funnel(custom_path: Option<&Path>) -> Result<HashMap<String, i64>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    crate::dashboard_index::read_job_state_counts_on_conn(&conn)
}

pub fn get_queue_stats(custom_path: Option<&Path>) -> Result<Value, DbError> {
    let counts = get_automation_funnel(custom_path)?;
    let count = |state: &str| counts.get(state).copied().unwrap_or(0);
    let exceptions = [
        "auth_required",
        "mfa_required",
        "captcha_required",
        "unknown_question",
        "site_changed",
        "ambiguous_submission",
    ]
    .iter()
    .map(|state| count(state))
    .sum::<i64>();
    let in_progress = [
        "claimed",
        "navigating",
        "filling",
        "validating",
        "submit_intent",
        "verifying",
    ]
    .iter()
    .map(|state| count(state))
    .sum::<i64>();
    Ok(serde_json::json!({
        "ready": count("ready"),
        "claimed": count("claimed"),
        "in_progress": in_progress,
        "retry_wait": count("retry_wait"),
        "applied": count("applied"),
        "exceptions": exceptions,
        "total_jobs": counts.values().sum::<i64>()
    }))
}

const EVENT_COLUMNS: &str = "id, job_id, app_id, event_type, level, step, message, details_json, created_at, attempt_id, event_key, attempt_number, worker_id, lease_generation, browser_job_id, from_state, to_state, outcome_code, redaction_version";

/// Redacts secrets, URLs, and email addresses from stored error strings.
pub fn redact_error_message(message: &str, limit: usize) -> String {
    sanitize_event_message(message, "error", limit)
}

fn sanitize_event_message(message: &str, event_type: &str, limit: usize) -> String {
    static SECRET: OnceLock<regex::Regex> = OnceLock::new();
    static URL: OnceLock<regex::Regex> = OnceLock::new();
    static EMAIL: OnceLock<regex::Regex> = OnceLock::new();
    static WHITESPACE: OnceLock<regex::Regex> = OnceLock::new();
    let value = SECRET
        .get_or_init(|| {
            regex::Regex::new(r"(?i)(?:bearer\s+|token|password|passwd|cookie|secret|api[_ -]?key|authorization)\s*[:=]\s*[^,;\s]+")
                .unwrap()
        })
        .replace_all(message, "[redacted]");
    let value = URL
        .get_or_init(|| regex::Regex::new(r"(?i)https?://[^\s]+").unwrap())
        .replace_all(&value, "[url]");
    let value = EMAIL
        .get_or_init(|| {
            regex::Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap()
        })
        .replace_all(&value, "[email]");
    let value = WHITESPACE
        .get_or_init(|| regex::Regex::new(r"\s+").unwrap())
        .replace_all(&value, " ")
        .trim()
        .to_owned();
    let value = if value.is_empty() {
        format!("Automation event: {event_type}.")
    } else {
        value
    };
    value.chars().take(limit).collect()
}

fn automation_event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let event_type: String = row.get(3)?;
    let message = sanitize_event_message(&row.get::<_, String>(6)?, &event_type, 512);
    let raw_details = row
        .get::<_, Option<String>>(7)?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let mut details = serde_json::Map::new();
    if let Some(raw) = raw_details.as_object() {
        for (key, value) in raw {
            if !matches!(
                key.as_str(),
                "checkpoint"
                    | "error_code"
                    | "reason"
                    | "outcome"
                    | "from_state"
                    | "to_state"
                    | "retry_count"
                    | "attempt_number"
                    | "confirmation_type"
            ) {
                continue;
            }
            match value {
                Value::Bool(_) | Value::Number(_) => {
                    details.insert(key.clone(), value.clone());
                }
                Value::String(value) => {
                    details.insert(
                        key.clone(),
                        Value::String(sanitize_event_message(value, "detail", 256)),
                    );
                }
                _ => {}
            }
        }
    }
    let details = Value::Object(details);
    let details_json = serde_json::to_string(&details).unwrap_or_else(|_| "{}".into());
    Ok(serde_json::json!({
        "id": row.get::<_, i64>(0)?,
        "job_id": row.get::<_, Option<String>>(1)?,
        "app_id": row.get::<_, Option<String>>(2)?,
        "event_type": event_type,
        "level": row.get::<_, String>(4)?,
        "step": row.get::<_, String>(5)?,
        "message": message,
        "details_json": details_json,
        "details": details,
        "created_at": row.get::<_, String>(8)?,
        "attempt_id": row.get::<_, Option<String>>(9)?,
        "event_key": row.get::<_, Option<String>>(10)?,
        "attempt_number": row.get::<_, Option<i64>>(11)?,
        "worker_id": row.get::<_, Option<String>>(12)?,
        "lease_generation": row.get::<_, Option<i64>>(13)?,
        "browser_job_id": row.get::<_, Option<String>>(14)?,
        "from_state": row.get::<_, Option<String>>(15)?,
        "to_state": row.get::<_, Option<String>>(16)?,
        "outcome_code": row.get::<_, Option<String>>(17)?,
        "redaction_version": row.get::<_, i64>(18)?,
    }))
}

pub fn list_events_after(
    after_id: i64,
    limit: i64,
    custom_path: Option<&Path>,
) -> Result<Vec<Value>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    let mut statement = conn.prepare(&format!(
        "SELECT {EVENT_COLUMNS} FROM automation_events WHERE id > ?1 ORDER BY id ASC LIMIT ?2"
    ))?;
    let rows = statement
        .query_map(params![after_id, limit], automation_event_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn list_events(
    job_id: Option<&str>,
    app_id: Option<&str>,
    limit: i64,
    custom_path: Option<&Path>,
) -> Result<Vec<Value>, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    if let Some(jid) = job_id {
        let mut stmt = conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM automation_events WHERE job_id = ?1 ORDER BY id DESC LIMIT ?2;"
        ))?;
        let rows = stmt
            .query_map(params![jid, limit], automation_event_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(rows);
    }
    if let Some(aid) = app_id {
        let mut stmt = conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM automation_events WHERE app_id = ?1 ORDER BY id DESC LIMIT ?2;"
        ))?;
        let rows = stmt
            .query_map(params![aid, limit], automation_event_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(rows);
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT {EVENT_COLUMNS} FROM automation_events ORDER BY id DESC LIMIT ?1;"
    ))?;
    let rows = stmt
        .query_map(params![limit], automation_event_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod requeue_tests {
    use super::*;

    #[test]
    fn failed_commit_undoes_side_effect_while_write_lock_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("commit.db");
        let record = ApplicationRecord {
            id: "app-1".into(),
            company: "Nova".into(),
            title: "Engineer".into(),
            job_url: "https://example.test/1".into(),
            platform: "Generic".into(),
            status: "applied".into(),
            submission_type: "manual".into(),
            folder_name: "app-1".into(),
            cv_filename: String::new(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: false,
            created_at: "2026-01-01 00:00:00".into(),
            updated_at: "2026-01-01 00:00:00".into(),
        };
        crate::db::upsert_application(&record, Some(&db_path)).unwrap();
        // A deferred foreign key violation makes COMMIT itself fail.
        let other = Connection::open(&db_path).unwrap();
        other
            .execute_batch(
                "CREATE TABLE t_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE t_child (
                     p INTEGER REFERENCES t_parent(id) DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER t_fail AFTER INSERT ON automation_jobs
                 BEGIN INSERT INTO t_child VALUES (1); END;",
            )
            .unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();

        let moved = std::cell::Cell::new(false);
        let error = requeue_application_and_enqueue_job(
            &record,
            true,
            RequeueEligibility::default(),
            5,
            Some(&db_path),
            || {
                moved.set(true);
                Ok(())
            },
            || {
                assert!(moved.get());
                assert!(
                    other.execute_batch("BEGIN IMMEDIATE;").is_err(),
                    "another writer must not run before the side effect is undone"
                );
                Err("folder restore failed".to_string())
            },
        )
        .unwrap_err();
        assert!(error.contains("Failed to commit"), "{error}");
        assert!(error.contains("folder restore failed"), "{error}");

        let (status, jobs): (String, i64) = other
            .query_row(
                "SELECT status, (SELECT COUNT(*) FROM automation_jobs) FROM applications;",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), jobs), ("applied", 0));
    }
}

#[cfg(test)]
mod takeover_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration as StdDuration;

    #[test]
    fn takeover_ttl_is_bounded_in_the_queue_layer() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("ttl.db");
        assert!(claim_takeover("operator", 0, Some(&db_path)).is_err());
        assert!(claim_takeover("operator", 301, Some(&db_path)).is_err());
        assert!(renew_takeover("operator", 0, Some(&db_path)).is_err());
        assert!(renew_takeover("operator", 301, Some(&db_path)).is_err());
        assert!(claim_takeover("operator", 1, Some(&db_path)).unwrap());
        let renewal_path = temp.path().join("renewal.db");
        assert!(claim_takeover("operator", 300, Some(&renewal_path)).unwrap());
        assert!(renew_takeover("operator", 300, Some(&renewal_path)).unwrap());
    }

    #[test]
    fn worker_completion_fences_all_status_projections_together() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("completion.db");
        let now = now_local_str();
        crate::db::upsert_application(
            &crate::db::ApplicationRecord {
                id: "completion-app".into(),
                company: "Example".into(),
                title: "Engineer".into(),
                job_url: "https://example.test/jobs/2".into(),
                platform: "Generic".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "completion-app".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&db_path),
        )
        .unwrap();
        let job_id = enqueue_job("completion-app", "generic", 0, Some(&db_path)).unwrap();
        let job = claim_next_job("worker", 60, Some(&db_path))
            .unwrap()
            .unwrap();
        assert_eq!(job.id, job_id);
        assert!(complete_worker_job(
            &job.id,
            &job.app_id,
            "worker",
            job.fencing_generation,
            "skipped",
            "fill_only_completed",
            Some("filled_only"),
            Some(&db_path)
        )
        .unwrap());
        let conn = get_connection(Some(&db_path)).unwrap();
        let job_state: String = conn
            .query_row(
                "SELECT state FROM automation_jobs WHERE id = ?1",
                [&job.id],
                |r| r.get(0),
            )
            .unwrap();
        let status_state: String = conn
            .query_row(
                "SELECT state FROM automation_job_status WHERE job_id = ?1",
                [&job.id],
                |r| r.get(0),
            )
            .unwrap();
        let app_state: String = conn
            .query_row(
                "SELECT status FROM applications WHERE id = ?1",
                [&job.app_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            (
                job_state.as_str(),
                status_state.as_str(),
                app_state.as_str()
            ),
            ("skipped", "skipped", "filled_only")
        );
        assert!(operator_transition_job_state(
            &job.id,
            "skipped",
            Some("skipped"),
            Some("skipped"),
            Some(&db_path)
        )
        .unwrap());
        assert!(!complete_worker_job(
            &job.id,
            &job.app_id,
            "worker",
            job.fencing_generation,
            "skipped",
            "late",
            Some("filled_only"),
            Some(&db_path)
        )
        .unwrap());
        let app_state: String = conn
            .query_row(
                "SELECT status FROM applications WHERE id = ?1",
                [&job.app_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(app_state, "skipped");
    }

    #[test]
    fn resolve_requeues_and_saves_answer_without_marking_applied() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("resolve.db");
        let now = now_local_str();
        crate::db::upsert_application(
            &crate::db::ApplicationRecord {
                id: "resolve-app".into(),
                company: "Example".into(),
                title: "Engineer".into(),
                job_url: "https://example.test/jobs/3".into(),
                platform: "Generic".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "resolve-app".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&db_path),
        )
        .unwrap();
        let job_id = enqueue_job("resolve-app", "generic", 0, Some(&db_path)).unwrap();
        assert!(operator_transition_job_state(
            &job_id,
            "unknown_question",
            None,
            None,
            Some(&db_path)
        )
        .unwrap());
        assert!(resolve_job(
            &job_id,
            "answer",
            "Yes",
            "Authorized",
            "global",
            Some(&db_path)
        )
        .unwrap());
        let conn = get_connection(Some(&db_path)).unwrap();
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_jobs WHERE id = ?1",
                [&job_id],
                |r| r.get(0),
            )
            .unwrap();
        let answer: String = conn
            .query_row(
                "SELECT answer_value FROM approved_answers WHERE question_key = 'authorized'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let app_state: String = conn
            .query_row(
                "SELECT status FROM applications WHERE id = 'resolve-app'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "ready");
        assert_eq!(answer, "Yes");
        assert_eq!(app_state, "pending");
    }

    #[test]
    fn job_claim_is_blocked_by_an_active_takeover_even_if_not_paused() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("queue.db");
        let now = now_local_str();
        crate::db::upsert_application(
            &crate::db::ApplicationRecord {
                id: "takeover-test-app".into(),
                company: "Example".into(),
                title: "Engineer".into(),
                job_url: "https://example.test/jobs/1".into(),
                platform: "Generic".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "takeover-test-app".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&db_path),
        )
        .unwrap();
        enqueue_job("takeover-test-app", "generic", 0, Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute(
            "UPDATE runtime_control SET is_paused = 0, manual_takeover_owner = 'viewer',
             manual_takeover_expires_at = datetime('now', '+5 minutes') WHERE id = 1;",
            [],
        )
        .unwrap();
        drop(conn);

        assert!(claim_next_job("worker", 60, Some(&db_path))
            .unwrap()
            .is_none());
    }

    #[test]
    fn enqueue_or_requeue_job_resets_terminal_job_and_reuses_ready_job() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("requeue.db");
        let now = now_local_str();
        crate::db::upsert_application(
            &crate::db::ApplicationRecord {
                id: "requeue-app".into(),
                company: "Example".into(),
                title: "Engineer".into(),
                job_url: "https://example.test/jobs/requeue".into(),
                platform: "Greenhouse".into(),
                status: "applied".into(),
                submission_type: "manual".into(),
                folder_name: "requeue-app".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&db_path),
        )
        .unwrap();

        let first_id =
            enqueue_or_requeue_job("requeue-app", "greenhouse", 5, Some(&db_path)).unwrap();
        let reused_id =
            enqueue_or_requeue_job("requeue-app", "greenhouse", 5, Some(&db_path)).unwrap();
        assert_eq!(reused_id, first_id);

        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute(
            "UPDATE automation_jobs
             SET state = 'failed_permanent', attempt_count = 3, is_cancelled = 1,
                 error_code = 'ERR', error_message = 'boom'
             WHERE id = ?1;",
            [&first_id],
        )
        .unwrap();
        drop(conn);

        let reset_id =
            enqueue_or_requeue_job("requeue-app", "greenhouse", 5, Some(&db_path)).unwrap();
        assert_eq!(reset_id, first_id);

        let conn = get_connection(Some(&db_path)).unwrap();
        let (state, attempts, cancelled, error_code): (String, i64, i64, Option<String>) = conn
            .query_row(
                "SELECT state, attempt_count, is_cancelled, error_code FROM automation_jobs WHERE id = ?1;",
                [&first_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(state, "ready");
        assert_eq!(attempts, 0);
        assert_eq!(cancelled, 0);
        assert!(error_code.is_none());
    }

    #[test]
    fn takeover_claim_race_child() {
        let Ok(db_path) = std::env::var("JOB_APPLIER_TAKEOVER_RACE_DB") else {
            return;
        };
        let owner = std::env::var("JOB_APPLIER_TAKEOVER_RACE_OWNER").unwrap();
        let ready_path = std::env::var("JOB_APPLIER_TAKEOVER_RACE_READY").unwrap();
        let start_path = std::env::var("JOB_APPLIER_TAKEOVER_RACE_START").unwrap();
        std::fs::write(ready_path, b"ready").unwrap();
        while !Path::new(&start_path).exists() {
            std::thread::sleep(StdDuration::from_millis(1));
        }
        let claimed = claim_takeover(&owner, 300, Some(Path::new(&db_path))).unwrap();
        println!("CLAIMED={claimed}");
    }

    #[test]
    fn takeover_claim_is_exclusive_across_processes() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("race.db");
        init_db(Some(&db_path)).unwrap();
        let test_binary = std::env::current_exe().unwrap();
        let start_path = temp.path().join("start-race");
        let ready_paths = [
            temp.path().join("first-ready"),
            temp.path().join("second-ready"),
        ];
        let children = ["first", "second"]
            .into_iter()
            .zip(&ready_paths)
            .map(|(owner, ready)| {
                Command::new(&test_binary)
                    .args([
                        "--exact",
                        "queue::takeover_tests::takeover_claim_race_child",
                        "--nocapture",
                    ])
                    .env("JOB_APPLIER_TAKEOVER_RACE_DB", &db_path)
                    .env("JOB_APPLIER_TAKEOVER_RACE_OWNER", owner)
                    .env("JOB_APPLIER_TAKEOVER_RACE_READY", ready)
                    .env("JOB_APPLIER_TAKEOVER_RACE_START", &start_path)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let wait_until = std::time::Instant::now() + StdDuration::from_secs(10);
        while ready_paths.iter().any(|path| !path.exists()) {
            assert!(
                std::time::Instant::now() < wait_until,
                "claim race children did not become ready"
            );
            std::thread::sleep(StdDuration::from_millis(1));
        }
        std::fs::write(start_path, b"go").unwrap();
        let outputs = children
            .into_iter()
            .map(|child| child.wait_with_output().unwrap())
            .collect::<Vec<_>>();
        for output in &outputs {
            assert!(output.status.success());
        }
        let winners = outputs
            .iter()
            .filter(|output| String::from_utf8_lossy(&output.stdout).contains("CLAIMED=true"))
            .count();
        assert_eq!(winners, 1);
    }

    #[test]
    fn get_existing_runtime_control_fails_closed_without_creating_missing_db() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nonexistent_dir/runtime.db");
        let err =
            get_existing_runtime_control(Some(&missing)).expect_err("missing DB must fail closed");
        assert!(
            matches!(err, DbError::Io(_)),
            "expected Io error, got {err:?}"
        );
        assert!(
            !missing.exists() && !missing.parent().unwrap().exists(),
            "read-only check must not create missing DB file or parent directory"
        );

        let existing = dir.path().join("existing.db");
        init_db(Some(&existing)).unwrap();
        let rc = get_existing_runtime_control(Some(&existing)).unwrap();
        assert!(!rc.browser_active);
        assert!(rc.browser_is_closed);
    }

    #[test]
    fn job_scoped_approved_answers_do_not_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("job_answers.db");
        init_db(Some(&db)).unwrap();

        let make_job = |app_id: &str| {
            crate::db::upsert_application(
                &crate::db::ApplicationRecord {
                    id: app_id.into(),
                    company: "Acme".into(),
                    title: "Engineer".into(),
                    job_url: format!("https://example.test/jobs/{app_id}"),
                    platform: "greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "manual".into(),
                    folder_name: app_id.into(),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: false,
                    created_at: "2026-01-01 00:00:00".into(),
                    updated_at: "2026-01-01 00:00:00".into(),
                },
                Some(&db),
            )
            .unwrap();
            let jid = enqueue_job(app_id, "greenhouse", 0, Some(&db)).unwrap();
            transition_job_state(
                &jid,
                "unknown_question",
                None,
                None,
                Some("question"),
                None,
                None,
                Some(&db),
            )
            .unwrap();
            jid
        };

        let j1 = make_job("app_a");
        let j2 = make_job("app_b");

        assert!(resolve_job(&j1, "answer", "Yes", "work_auth", "job", Some(&db)).unwrap());
        assert!(resolve_job(&j2, "answer", "No", "work_auth", "job", Some(&db)).unwrap());

        let a1 = load_approved_answers_for_job(&j1, Some(&db)).unwrap();
        let a2 = load_approved_answers_for_job(&j2, Some(&db)).unwrap();
        assert_eq!(a1.get("work_auth").map(String::as_str), Some("Yes"));
        assert_eq!(a2.get("work_auth").map(String::as_str), Some("No"));
    }

    #[test]
    fn employer_scoped_approved_answers_are_isolated_per_normalized_employer() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("employer_answers.db");
        init_db(Some(&db)).unwrap();

        let make_job = |app_id: &str, company: &str| {
            crate::db::upsert_application(
                &crate::db::ApplicationRecord {
                    id: app_id.into(),
                    company: company.into(),
                    title: "Engineer".into(),
                    job_url: format!("https://example.test/jobs/{app_id}"),
                    platform: "greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "manual".into(),
                    folder_name: app_id.into(),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: false,
                    created_at: "2026-01-01 00:00:00".into(),
                    updated_at: "2026-01-01 00:00:00".into(),
                },
                Some(&db),
            )
            .unwrap();
            let jid = enqueue_job(app_id, "greenhouse", 0, Some(&db)).unwrap();
            transition_job_state(
                &jid,
                "unknown_question",
                None,
                None,
                Some("question"),
                None,
                None,
                Some(&db),
            )
            .unwrap();
            jid
        };

        let acme_1 = make_job("app_acme_1", "Acme Corp");
        let acme_2 = make_job("app_acme_2", "  ACME   corp ");
        let beta_1 = make_job("app_beta_1", "Beta Labs");
        let gamma_1 = make_job("app_gamma_1", "Gamma LLC");

        // Global baseline answer.
        assert!(resolve_job(
            &gamma_1,
            "answer",
            "GlobalDefault",
            "sponsorship",
            "global",
            Some(&db)
        )
        .unwrap());
        // Employer-scoped answer for Acme and a different one for Beta.
        assert!(resolve_job(
            &acme_1,
            "answer",
            "No-Acme",
            "sponsorship",
            "employer",
            Some(&db)
        )
        .unwrap());
        assert!(resolve_job(
            &beta_1,
            "answer",
            "Yes-Beta",
            "sponsorship",
            "employer",
            Some(&db)
        )
        .unwrap());
        assert!(resolve_job(
            &acme_2,
            "answer",
            "AcmeOnlyNotice",
            "notice_period",
            "employer",
            Some(&db)
        )
        .unwrap());

        // Acme jobs share normalized employer scope; Beta does not overwrite Acme; Gamma sees only global.
        let ans_acme_1 = load_approved_answers_for_job(&acme_1, Some(&db)).unwrap();
        let ans_acme_2 = load_approved_answers_for_job(&acme_2, Some(&db)).unwrap();
        let ans_beta = load_approved_answers_for_job(&beta_1, Some(&db)).unwrap();
        let ans_gamma = load_approved_answers_for_job(&gamma_1, Some(&db)).unwrap();

        assert_eq!(
            ans_acme_1.get("sponsorship").map(String::as_str),
            Some("No-Acme")
        );
        assert_eq!(
            ans_acme_2.get("sponsorship").map(String::as_str),
            Some("No-Acme")
        );
        assert_eq!(
            ans_acme_1.get("notice_period").map(String::as_str),
            Some("AcmeOnlyNotice")
        );
        assert_eq!(
            ans_beta.get("sponsorship").map(String::as_str),
            Some("Yes-Beta")
        );
        assert_eq!(ans_beta.get("notice_period"), None);
        assert_eq!(
            ans_gamma.get("sponsorship").map(String::as_str),
            Some("GlobalDefault")
        );
        assert_eq!(ans_gamma.get("notice_period"), None);

        // Job-scoped answer overrides employer-scoped answer for that single job only.
        transition_job_state(
            &acme_2,
            "unknown_question",
            None,
            None,
            Some("question"),
            None,
            None,
            Some(&db),
        )
        .unwrap();
        assert!(resolve_job(
            &acme_2,
            "answer",
            "JobOverride",
            "sponsorship",
            "job",
            Some(&db)
        )
        .unwrap());
        assert_eq!(
            load_approved_answers_for_job(&acme_2, Some(&db))
                .unwrap()
                .get("sponsorship")
                .map(String::as_str),
            Some("JobOverride")
        );
        assert_eq!(
            load_approved_answers_for_job(&acme_1, Some(&db))
                .unwrap()
                .get("sponsorship")
                .map(String::as_str),
            Some("No-Acme")
        );

        // Blank company names fall back to job scope so they never leak across unrelated jobs.
        let blank_1 = make_job("app_blank_1", "   ");
        let blank_2 = make_job("app_blank_2", "---");
        assert!(resolve_job(
            &blank_1,
            "answer",
            "BlankOnly",
            "custom_q",
            "employer",
            Some(&db)
        )
        .unwrap());
        assert_eq!(
            load_approved_answers_for_job(&blank_1, Some(&db))
                .unwrap()
                .get("custom_q")
                .map(String::as_str),
            Some("BlankOnly")
        );
        assert_eq!(
            load_approved_answers_for_job(&blank_2, Some(&db))
                .unwrap()
                .get("custom_q"),
            None
        );
    }

    #[test]
    fn unknown_company_placeholder_falls_back_to_job_scope() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("unknown_company.db");
        init_db(Some(&db)).unwrap();

        let make_job = |app_id: &str, company: &str| {
            crate::db::upsert_application(
                &crate::db::ApplicationRecord {
                    id: app_id.into(),
                    company: company.into(),
                    title: "Engineer".into(),
                    job_url: format!("https://example.test/jobs/{app_id}"),
                    platform: "greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "autonomous_browser".into(),
                    folder_name: app_id.into(),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: false,
                    created_at: "2026-01-01 00:00:00".into(),
                    updated_at: "2026-01-01 00:00:00".into(),
                },
                Some(&db),
            )
            .unwrap();
            let job_id = enqueue_job(app_id, "greenhouse", 0, Some(&db)).unwrap();
            transition_job_state(
                &job_id,
                "unknown_question",
                None,
                None,
                Some("question"),
                None,
                None,
                Some(&db),
            )
            .unwrap();
            job_id
        };

        let job_a = make_job("app_unk_a", "Unknown");
        let job_b = make_job("app_unk_b", "Unknown");

        assert!(resolve_job(
            &job_a,
            "answer",
            "Yes",
            "sponsorship_required",
            "employer",
            Some(&db)
        )
        .unwrap());
        assert_eq!(
            load_approved_answers_for_job(&job_b, Some(&db))
                .unwrap()
                .get("sponsorship_required"),
            None,
            "unrelated job with Unknown company must not inherit another job's employer approval"
        );

        assert!(resolve_job(
            &job_b,
            "answer",
            "No",
            "sponsorship_required",
            "employer",
            Some(&db)
        )
        .unwrap());
        assert_eq!(
            load_approved_answers_for_job(&job_a, Some(&db))
                .unwrap()
                .get("sponsorship_required")
                .map(String::as_str),
            Some("Yes"),
            "approving No for unrelated Unknown-company job B must not overwrite job A"
        );
        assert_eq!(
            load_approved_answers_for_job(&job_b, Some(&db))
                .unwrap()
                .get("sponsorship_required")
                .map(String::as_str),
            Some("No")
        );
    }

    #[test]
    fn expired_approved_answers_are_excluded_for_known_and_blank_employers() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("expired_answers.db");
        init_db(Some(&db)).unwrap();

        let make_job = |app_id: &str, company: &str| {
            crate::db::upsert_application(
                &crate::db::ApplicationRecord {
                    id: app_id.into(),
                    company: company.into(),
                    title: "Engineer".into(),
                    job_url: format!("https://example.test/jobs/{app_id}"),
                    platform: "greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "autonomous_browser".into(),
                    folder_name: app_id.into(),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: false,
                    created_at: "2026-01-01 00:00:00".into(),
                    updated_at: "2026-01-01 00:00:00".into(),
                },
                Some(&db),
            )
            .unwrap();
            enqueue_job(app_id, "greenhouse", 0, Some(&db)).unwrap()
        };

        let known_job = make_job("app_exp_known", "Acme Corp");
        let blank_job = make_job("app_exp_blank", "");
        let conn = get_connection(Some(&db)).unwrap();
        conn.execute(
            "INSERT INTO approved_answers
                (id, question_key, answer_value, provenance, sensitivity_class, scope, approval_status, expires_at, created_at, updated_at)
             VALUES
                ('a1', 'work_auth', 'Yes', 'manual_approval', 'standard', ?1, 'approved', '2021-01-01 00:00:00', '2020-01-01 00:00:00', '2020-01-01 00:00:00'),
                ('a2', 'work_auth', 'No', 'manual_approval', 'standard', 'global', 'approved', NULL, '2025-01-01 00:00:00', '2025-01-01 00:00:00'),
                ('a3', 'clearance', 'Yes', 'manual_approval', 'standard', 'employer:acme%20corp', 'approved', '2021-06-01T00:00:00Z', '2020-01-01 00:00:00', '2020-01-01 00:00:00'),
                ('a4', 'notice_period', '90 days', 'manual_approval', 'standard', ?2, 'approved', '2021-01-01T00:00:00Z', '2020-01-01 00:00:00', '2020-01-01 00:00:00'),
                ('a5', 'relocation_consent', 'Yes', 'manual_approval', 'standard', ?2, 'approved', '2099-01-01 00:00:00', '2025-01-01 00:00:00', '2025-01-01 00:00:00');",
            params![format!("job:{known_job}"), format!("job:{blank_job}")],
        )
        .unwrap();

        let known_answers = load_approved_answers_for_job(&known_job, Some(&db)).unwrap();
        assert_eq!(
            known_answers.get("work_auth").map(String::as_str),
            Some("No"),
            "expired job answer must be excluded before scope precedence"
        );
        assert_eq!(
            known_answers.get("clearance"),
            None,
            "expired employer answer must be excluded"
        );

        let blank_answers = load_approved_answers_for_job(&blank_job, Some(&db)).unwrap();
        assert_eq!(
            blank_answers.get("notice_period"),
            None,
            "expired job answer on blank employer must be excluded"
        );
        assert_eq!(
            blank_answers.get("relocation_consent").map(String::as_str),
            Some("Yes"),
            "unexpired future answer must remain active"
        );
    }

    #[test]
    fn resolve_job_rejects_unsupported_scope_and_revoked_row_reapproval() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("resolve_validation.db");
        init_db(Some(&db)).unwrap();
        crate::db::upsert_application(
            &crate::db::ApplicationRecord {
                id: "app_res_val".into(),
                company: "Acme Corp".into(),
                title: "Rust Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/909".into(),
                platform: "Greenhouse".into(),
                status: "pending".into(),
                submission_type: "autonomous_browser".into(),
                folder_name: "Acme_909".into(),
                cv_filename: "cv.pdf".into(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: "2026-01-01 00:00:00".into(),
                updated_at: "2026-01-01 00:00:00".into(),
            },
            Some(&db),
        )
        .unwrap();
        let job_id = enqueue_job("app_res_val", "greenhouse", 0, Some(&db)).unwrap();
        transition_job_state(
            &job_id,
            "unknown_question",
            None,
            None,
            Some("question"),
            None,
            None,
            Some(&db),
        )
        .unwrap();

        // Unsupported scope must fail before requeueing the job.
        assert!(
            resolve_job(&job_id, "answer", "Yes", "work_auth", "other", Some(&db)).is_err(),
            "unsupported approved_scope must return an error"
        );
        let state_after_bad_scope: String = get_connection(Some(&db))
            .unwrap()
            .query_row(
                "SELECT state FROM automation_jobs WHERE id = ?1;",
                [&job_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            state_after_bad_scope, "unknown_question",
            "job must not be requeued when scope is unsupported"
        );

        // Revoked row must not silently stay revoked while requeueing, nor silently restore permission.
        get_connection(Some(&db))
            .unwrap()
            .execute(
                "INSERT INTO approved_answers
                    (id, question_key, answer_value, provenance, sensitivity_class, scope, approval_status, created_at, updated_at)
                 VALUES ('rev1', 'work_auth', 'Yes', 'manual_approval', 'standard', 'employer:acme%20corp', 'revoked', '2026-01-01 00:00:00', '2026-01-01 00:00:00');",
                [],
            )
            .unwrap();
        assert!(
            resolve_job(&job_id, "answer", "No", "work_auth", "employer", Some(&db)).is_err(),
            "reapproving a revoked employer answer must fail explicitly rather than silently leaving it revoked or restoring it"
        );
        let (state_after_revoked, approval_status, revision): (String, String, i64) = {
            let conn = get_connection(Some(&db)).unwrap();
            let st: String = conn
                .query_row(
                    "SELECT state FROM automation_jobs WHERE id = ?1;",
                    [&job_id],
                    |row| row.get(0),
                )
                .unwrap();
            let (status, rev): (String, i64) = conn
                .query_row(
                    "SELECT approval_status, revision FROM approved_answers WHERE id = 'rev1';",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            (st, status, rev)
        };
        assert_eq!(state_after_revoked, "unknown_question");
        assert_eq!(approval_status, "revoked");
        assert_eq!(revision, 1);
    }

    #[test]
    fn renewing_expired_approved_answer_clears_expiry_and_takes_effect() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("renew_expired.db");
        init_db(Some(&db)).unwrap();
        crate::db::upsert_application(
            &crate::db::ApplicationRecord {
                id: "app_renew".into(),
                company: "Acme Corp".into(),
                title: "Rust Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/910".into(),
                platform: "Greenhouse".into(),
                status: "pending".into(),
                submission_type: "autonomous_browser".into(),
                folder_name: "Acme_910".into(),
                cv_filename: "cv.pdf".into(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: "2026-01-01 00:00:00".into(),
                updated_at: "2026-01-01 00:00:00".into(),
            },
            Some(&db),
        )
        .unwrap();
        let job_id = enqueue_job("app_renew", "greenhouse", 0, Some(&db)).unwrap();
        transition_job_state(
            &job_id,
            "unknown_question",
            None,
            None,
            Some("question"),
            None,
            None,
            Some(&db),
        )
        .unwrap();
        {
            let conn = get_connection(Some(&db)).unwrap();
            conn.execute(
                "INSERT INTO approved_answers
                    (id, question_key, answer_value, provenance, sensitivity_class, scope, approval_status, expires_at, created_at, updated_at)
                 VALUES
                    ('g1', 'work_auth', 'No', 'manual_approval', 'standard', 'global', 'approved', NULL, '2025-01-01 00:00:00', '2025-01-01 00:00:00'),
                    ('j1', 'work_auth', 'No', 'manual_approval', 'standard', ?1, 'approved', '2021-01-01 00:00:00', '2020-01-01 00:00:00', '2020-01-01 00:00:00');",
                params![format!("job:{job_id}")],
            )
            .unwrap();
        }
        assert!(resolve_job(&job_id, "answer", "Yes", "work_auth", "job", Some(&db)).unwrap());
        let (expires_at, revision): (Option<String>, i64) = get_connection(Some(&db))
            .unwrap()
            .query_row(
                "SELECT expires_at, revision FROM approved_answers WHERE id = 'j1';",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(revision, 2);
        assert_eq!(
            expires_at, None,
            "renewing an expired answer must atomically clear the old expires_at"
        );
        let answers = load_approved_answers_for_job(&job_id, Some(&db)).unwrap();
        assert_eq!(
            answers.get("work_auth").map(String::as_str),
            Some("Yes"),
            "renewed job-specific answer must be returned and override global No"
        );

        // Changing an active approval with a future expiry date must keep its future expiry.
        {
            let conn = get_connection(Some(&db)).unwrap();
            conn.execute(
                "INSERT INTO approved_answers
                    (id, question_key, answer_value, provenance, sensitivity_class, scope, approval_status, expires_at, created_at, updated_at)
                 VALUES
                    ('j2', 'notice period', '30 days', 'manual_approval', 'standard', ?1, 'approved', '2099-06-01 00:00:00', '2026-01-01 00:00:00', '2026-01-01 00:00:00');",
                params![format!("job:{job_id}")],
            )
            .unwrap();
        }
        transition_job_state(
            &job_id,
            "unknown_question",
            None,
            None,
            Some("question"),
            None,
            None,
            Some(&db),
        )
        .unwrap();
        assert!(resolve_job(
            &job_id,
            "answer",
            "60 days",
            "notice period",
            "job",
            Some(&db)
        )
        .unwrap());
        let (future_expiry, updated_val, future_rev): (Option<String>, String, i64) =
            get_connection(Some(&db))
                .unwrap()
                .query_row(
                    "SELECT expires_at, answer_value, revision FROM approved_answers WHERE id = 'j2';",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
        assert_eq!(updated_val, "60 days");
        assert_eq!(future_rev, 2);
        assert_eq!(
            future_expiry.as_deref(),
            Some("2099-06-01 00:00:00"),
            "updating an active approval must preserve its future expiry date"
        );
    }

    #[test]
    fn distinct_employers_with_different_punctuation_do_not_share_approvals() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("employer_collision.db");
        init_db(Some(&db)).unwrap();

        let make_job = |app_id: &str, company: &str| {
            crate::db::upsert_application(
                &crate::db::ApplicationRecord {
                    id: app_id.into(),
                    company: company.into(),
                    title: "Rust Engineer".into(),
                    job_url: format!("https://boards.greenhouse.io/acme/jobs/{app_id}"),
                    platform: "Greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "autonomous_browser".into(),
                    folder_name: format!("Folder_{app_id}"),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: false,
                    created_at: "2026-01-01 00:00:00".into(),
                    updated_at: "2026-01-01 00:00:00".into(),
                },
                Some(&db),
            )
            .unwrap();
            enqueue_job(app_id, "greenhouse", 0, Some(&db)).unwrap()
        };

        let job_plus = make_job("app_plus", "A+B Consulting");
        let job_dash = make_job("app_dash", "A-B Consulting");
        transition_job_state(
            &job_plus,
            "unknown_question",
            None,
            None,
            Some("question"),
            None,
            None,
            Some(&db),
        )
        .unwrap();
        assert!(resolve_job(
            &job_plus,
            "answer",
            "Yes",
            "Are you willing to relocate?",
            "employer",
            Some(&db)
        )
        .unwrap());

        let plus_answers = load_approved_answers_for_job(&job_plus, Some(&db)).unwrap();
        let dash_answers = load_approved_answers_for_job(&job_dash, Some(&db)).unwrap();
        assert_eq!(
            plus_answers
                .get("are you willing to relocate?")
                .map(String::as_str),
            Some("Yes")
        );
        assert_eq!(
            dash_answers.get("are you willing to relocate?"),
            None,
            "A-B Consulting must never inherit A+B Consulting employer approvals"
        );
    }
}
