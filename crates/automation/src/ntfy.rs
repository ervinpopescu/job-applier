use anyhow::Result;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use job_applier_core::db::{get_connection, init_db};
use job_applier_core::utils::{get_secret, now_local_str};
use reqwest::Client;
use rusqlite::{
    params,
    types::{ToSqlOutput, ValueRef},
    ToSql, TransactionBehavior,
};
use std::path::Path;
use tracing::warn;

const MAX_ATTEMPTS: i64 = 5;
const CLAIM_LEASE_SECS: i64 = 60;

fn format_utc_rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

enum RawSqliteValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl RawSqliteValue {
    fn from_ref(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(i) => Self::Integer(i),
            ValueRef::Real(r) => Self::Real(r),
            ValueRef::Text(bytes) => Self::Text(bytes.to_vec()),
            ValueRef::Blob(bytes) => Self::Blob(bytes.to_vec()),
        }
    }

    fn sqlite_type(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Integer(_) => "integer",
            Self::Real(_) => "real",
            Self::Text(_) => "text",
            Self::Blob(_) => "blob",
        }
    }
}

impl ToSql for RawSqliteValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let value = match self {
            Self::Null => ValueRef::Null,
            Self::Integer(i) => ValueRef::Integer(*i),
            Self::Real(r) => ValueRef::Real(*r),
            Self::Text(bytes) => ValueRef::Text(bytes),
            Self::Blob(bytes) => ValueRef::Blob(bytes),
        };
        Ok(ToSqlOutput::Borrowed(value))
    }
}

fn is_deferred_utc_rfc3339(value: &RawSqliteValue, now: DateTime<Utc>) -> bool {
    let RawSqliteValue::Text(bytes) = value else {
        return false;
    };
    let Ok(s) = std::str::from_utf8(bytes) else {
        return false;
    };
    DateTime::parse_from_rfc3339(s).is_ok_and(|dt| {
        let utc = dt.with_timezone(&Utc);
        format_utc_rfc3339(utc) == s && utc > now
    })
}

struct OutboxCandidate {
    id: String,
    status: String,
    next_retry_at: RawSqliteValue,
    title: String,
    message: String,
    urgency: String,
    attempt_count: i64,
}

fn claim_outbox_row(
    conn: &mut rusqlite::Connection,
    id: &str,
    expected_status: &str,
    expected_next_retry_at: &RawSqliteValue,
    claim_token: &str,
    lease_secs: i64,
) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Compute the lease deadline only after acquiring the SQLite write lock so
    // lock contention cannot consume the lease before the claim commits.
    let claim_until = format_utc_rfc3339(Utc::now() + Duration::seconds(lease_secs));
    let updated = tx.execute(
        "UPDATE notification_outbox
         SET status = ?1, next_retry_at = ?2
         WHERE id = ?3
           AND status = ?4
           AND typeof(next_retry_at) = ?5
           AND +next_retry_at IS ?6;",
        params![
            claim_token,
            claim_until,
            id,
            expected_status,
            expected_next_retry_at.sqlite_type(),
            expected_next_retry_at
        ],
    )?;
    tx.commit()?;
    Ok(updated)
}

fn new_claim_token(conn: &rusqlite::Connection) -> Result<String> {
    let token: String = conn.query_row(
        "SELECT 'sending:' || lower(hex(randomblob(16)));",
        [],
        |r| r.get(0),
    )?;
    Ok(token)
}

/// Dispatches pending notifications from `notification_outbox` to ntfy with exponential backoff.
pub async fn dispatch_outbox(custom_db_path: Option<&Path>) -> Result<usize> {
    dispatch_outbox_with_lease(custom_db_path, CLAIM_LEASE_SECS).await
}

async fn dispatch_outbox_with_lease(
    custom_db_path: Option<&Path>,
    lease_secs: i64,
) -> Result<usize> {
    init_db(custom_db_path)?;
    let ntfy_url = std::env::var("NTFY_URL").unwrap_or_else(|_| "http://ntfy:80".to_string());
    let topic = std::env::var("NTFY_TOPIC").unwrap_or_else(|_| "job-alerts".to_string());
    let token = get_secret("NTFY_TOKEN", "");

    let due: Vec<OutboxCandidate> = {
        let conn = get_connection(custom_db_path)?;
        let now = Utc::now();
        // Only valid canonical UTC RFC3339 `Z` values in the future wait; NULL,
        // non-text (e.g. BLOB), invalid UTF-8 text, legacy, and invalid calendar
        // values are due now.
        let mut stmt = conn.prepare(
            "SELECT id, status, next_retry_at, title, message, urgency,
                    CASE WHEN typeof(attempt_count) = 'integer' AND attempt_count >= 0 THEN attempt_count ELSE 0 END
             FROM notification_outbox
             WHERE status = 'pending' OR status LIKE 'sending:%'
             ORDER BY created_at ASC;",
        )?;
        let mut rows = stmt.query([])?;
        let mut collected = Vec::new();
        while let Some(r) = rows.next()? {
            let next_retry_at = RawSqliteValue::from_ref(r.get_ref(2)?);
            if is_deferred_utc_rfc3339(&next_retry_at, now) {
                continue;
            }
            collected.push(OutboxCandidate {
                id: r.get(0)?,
                status: r.get(1)?,
                next_retry_at,
                title: r.get(3)?,
                message: r.get(4)?,
                urgency: r.get(5)?,
                attempt_count: r.get(6)?,
            });
            if collected.len() == 20 {
                break;
            }
        }
        collected
    };

    if due.is_empty() {
        return Ok(0);
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let endpoint = format!("{}/{}", ntfy_url.trim_end_matches('/'), topic);
    let mut sent = 0usize;

    for row in due {
        // Delivery is at-least-once: the claim lease (60s) exceeds the HTTP timeout
        // (10s), but a duplicate POST can still happen, for example after a process
        // crash, a lost or timed-out response, or a failed acknowledgement DB write.
        let claim_token = {
            let mut conn = get_connection(custom_db_path)?;
            let claim_token = new_claim_token(&conn)?;
            let claimed = claim_outbox_row(
                &mut conn,
                &row.id,
                &row.status,
                &row.next_retry_at,
                &claim_token,
                lease_secs,
            )?;
            if claimed == 0 {
                continue;
            }
            claim_token
        };

        let priority = match row.urgency.as_str() {
            "critical" => "5",
            "high" => "4",
            "low" => "2",
            _ => "3",
        };
        let mut req = client
            .post(&endpoint)
            .header("Title", row.title)
            .header("Priority", priority)
            .body(row.message);
        if !token.is_empty() {
            req = req.bearer_auth(&token);
        }

        let send_result = req.send().await;
        let conn = get_connection(custom_db_path)?;
        match send_result {
            Ok(resp) if resp.status().is_success() => {
                let updated = conn.execute(
                    "UPDATE notification_outbox
                     SET status = 'sent', sent_at = ?1, next_retry_at = NULL
                     WHERE id = ?2 AND status = ?3;",
                    params![now_local_str(), row.id, claim_token],
                )?;
                if updated == 1 {
                    sent += 1;
                }
            }
            Ok(resp) => {
                let err = format!("HTTP {}", resp.status());
                mark_outbox_retry(
                    &conn,
                    &row.id,
                    &claim_token,
                    row.attempt_count.saturating_add(1),
                    &err,
                )?;
            }
            Err(e) => {
                warn!(id = row.id, error = %e, "ntfy dispatch failed");
                mark_outbox_retry(
                    &conn,
                    &row.id,
                    &claim_token,
                    row.attempt_count.saturating_add(1),
                    &e.to_string(),
                )?;
            }
        }
    }

    Ok(sent)
}

fn mark_outbox_retry(
    conn: &rusqlite::Connection,
    id: &str,
    claim_token: &str,
    next_attempt: i64,
    err: &str,
) -> Result<()> {
    if next_attempt >= MAX_ATTEMPTS {
        conn.execute(
            "UPDATE notification_outbox
             SET status = 'failed', attempt_count = ?1, last_error = ?2
             WHERE id = ?3 AND status = ?4;",
            params![next_attempt, err, id, claim_token],
        )?;
    } else {
        let backoff_secs = 30i64 * (1i64 << next_attempt.clamp(0, 5));
        let next_retry = format_utc_rfc3339(Utc::now() + Duration::seconds(backoff_secs));
        conn.execute(
            "UPDATE notification_outbox
             SET status = 'pending', attempt_count = ?1, last_error = ?2, next_retry_at = ?3
             WHERE id = ?4 AND status = ?5;",
            params![next_attempt, err, next_retry, id, claim_token],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_applier_core::queue::enqueue_notification;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, Notify};

    static ENV_LOCK: Mutex<()> = Mutex::const_new(());

    fn set_env(url: &str) {
        std::env::set_var("NTFY_URL", url);
        std::env::set_var("NTFY_TOPIC", "test-alerts");
        std::env::remove_var("NTFY_TOKEN");
    }

    fn new_row(db_path: &Path, title: &str) -> String {
        enqueue_notification(
            "test",
            title,
            "Synthetic message",
            "normal",
            "info",
            None,
            None,
            None,
            None,
            Some(db_path),
        )
        .unwrap()
    }

    async fn mock_ntfy(
        statuses: Vec<&'static str>,
        block_first: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_t = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let idx = hits_t.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if idx == 0 {
                    if let Some((entered, release)) = &block_first {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
                let status = statuses
                    .get(idx)
                    .copied()
                    .unwrap_or_else(|| *statuses.last().unwrap());
                let resp =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn outbox_retries_after_backoff_and_handles_legacy_or_broken_rows() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let conn = get_connection(Some(&db_path)).unwrap();

        let retry_id = new_row(&db_path, "retry");
        let (url, hits) = mock_ntfy(vec!["500 Internal Server Error", "200 OK"], None).await;
        set_env(&url);

        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 0);
        let (status, attempts, next_retry): (String, i64, String) = conn
            .query_row(
                "SELECT status, attempt_count, next_retry_at FROM notification_outbox WHERE id = ?1;",
                params![retry_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 1));
        assert!(next_retry.ends_with('Z') && next_retry.len() == 20);
        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Make retry due in fixed UTC RFC3339 form and confirm same row sends.
        let past_utc = format_utc_rfc3339(Utc::now() - Duration::seconds(5));
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = ?1 WHERE id = ?2;",
            params![past_utc, retry_id],
        )
        .unwrap();
        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Non-canonical rows (old Python local, old Rust space, broken text/attempt_count) are due now; valid future waits.
        let old_python = new_row(&db_path, "old-python");
        let old_rust = new_row(&db_path, "old-rust");
        let broken = new_row(&db_path, "broken");
        let valid_future = new_row(&db_path, "valid-future");
        let future_utc = format_utc_rfc3339(Utc::now() + Duration::seconds(300));
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = '2099-01-01 12:00:00' WHERE id = ?1;",
            params![old_python],
        )
        .unwrap();
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = '2099-02-02 08:30:00+02:00' WHERE id = ?1;",
            params![old_rust],
        )
        .unwrap();
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = 'not-a-date', attempt_count = 'bad' WHERE id = ?1;",
            params![broken],
        )
        .unwrap();
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = ?1 WHERE id = ?2;",
            params![future_utc, valid_future],
        )
        .unwrap();

        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 3);
        let status_of = |row_id: &str| -> String {
            conn.query_row(
                "SELECT status FROM notification_outbox WHERE id = ?1;",
                params![row_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(status_of(&old_python), "sent");
        assert_eq!(status_of(&old_rust), "sent");
        assert_eq!(status_of(&broken), "sent");
        assert_eq!(status_of(&valid_future), "pending");
    }

    #[tokio::test]
    async fn outbox_blob_retry_time_does_not_abort_batch() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let conn = get_connection(Some(&db_path)).unwrap();

        let blob_id = new_row(&db_path, "blob-retry");
        let sibling_id = new_row(&db_path, "valid-sibling");
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = x'FF' WHERE id = ?1;",
            params![blob_id],
        )
        .unwrap();
        let (url, hits) = mock_ntfy(vec!["200 OK"], None).await;
        set_env(&url);

        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 2);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        for row_id in [&blob_id, &sibling_id] {
            let status: String = conn
                .query_row(
                    "SELECT status FROM notification_outbox WHERE id = ?1;",
                    params![row_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "sent");
        }
    }

    #[tokio::test]
    async fn outbox_invalid_utf8_text_retry_time_does_not_panic_or_block_sibling() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let mut conn = get_connection(Some(&db_path)).unwrap();

        let bad_utf8_id = new_row(&db_path, "invalid-utf8-text");
        let sibling_id = new_row(&db_path, "valid-sibling");
        conn.execute(
            "UPDATE notification_outbox SET next_retry_at = CAST(x'FF' AS TEXT) WHERE id = ?1;",
            params![bad_utf8_id],
        )
        .unwrap();
        let stored_type: String = conn
            .query_row(
                "SELECT typeof(next_retry_at) FROM notification_outbox WHERE id = ?1;",
                params![bad_utf8_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_type, "text");

        let (url, hits) = mock_ntfy(vec!["200 OK"], None).await;
        set_env(&url);

        // CAS must distinguish SQLite storage class and raw bytes before claiming.
        assert_eq!(
            claim_outbox_row(
                &mut conn,
                &bad_utf8_id,
                "pending",
                &RawSqliteValue::Blob(vec![0xFF]),
                "sending:wrong-type",
                CLAIM_LEASE_SECS,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            claim_outbox_row(
                &mut conn,
                &bad_utf8_id,
                "pending",
                &RawSqliteValue::Text(vec![0xFE]),
                "sending:wrong-bytes",
                CLAIM_LEASE_SECS,
            )
            .unwrap(),
            0
        );

        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 2);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        for row_id in [&bad_utf8_id, &sibling_id] {
            let (status, next_retry): (String, Option<String>) = conn
                .query_row(
                    "SELECT status, next_retry_at FROM notification_outbox WHERE id = ?1;",
                    params![row_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(status, "sent");
            assert_eq!(next_retry, None);
        }
    }

    #[tokio::test]
    async fn outbox_invalid_calendar_claim_is_reclaimed() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let conn = get_connection(Some(&db_path)).unwrap();

        let orphan_id = new_row(&db_path, "invalid-calendar-orphan");
        conn.execute(
            "UPDATE notification_outbox SET status = 'sending:orphan', next_retry_at = '2099-19-39T29:59:59Z' WHERE id = ?1;",
            params![orphan_id],
        )
        .unwrap();
        let (url, hits) = mock_ntfy(vec!["200 OK"], None).await;
        set_env(&url);

        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let status: String = conn
            .query_row(
                "SELECT status FROM notification_outbox WHERE id = ?1;",
                params![orphan_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "sent");
    }

    #[tokio::test]
    async fn outbox_claim_prevents_double_send_and_protects_sent() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let id = new_row(&db_path, "concurrent");
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (url, hits) = mock_ntfy(
            vec!["200 OK"],
            Some((Arc::clone(&entered), Arc::clone(&release))),
        )
        .await;
        set_env(&url);

        let db1 = db_path.clone();
        let first = tokio::spawn(async move { dispatch_outbox(Some(&db1)).await.unwrap() });
        entered.notified().await;
        let second_sent = dispatch_outbox(Some(&db_path)).await.unwrap();
        release.notify_waiters();
        assert_eq!(first.await.unwrap() + second_sent, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let conn = get_connection(Some(&db_path)).unwrap();
        mark_outbox_retry(&conn, &id, "sending:stale", MAX_ATTEMPTS, "HTTP 500").unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM notification_outbox WHERE id = ?1;",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "sent");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn outbox_write_lock_wait_does_not_expire_claim_lease() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let id = new_row(&db_path, "lock-contention");
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (url, hits) = mock_ntfy(
            vec!["200 OK"],
            Some((Arc::clone(&entered), Arc::clone(&release))),
        )
        .await;
        set_env(&url);

        // Hold a SQLite write lock longer than the lease duration so a lease
        // computed before acquiring the write lock is already expired on commit.
        let lease_secs = 3;
        let (lock_acquired_tx, lock_acquired_rx) = std::sync::mpsc::channel();
        let (begin_wait_tx, begin_wait_rx) = std::sync::mpsc::channel();
        let (lock_released_tx, lock_released_rx) = std::sync::mpsc::channel();
        let lock_db = db_path.clone();
        let lock_holder = std::thread::spawn(move || {
            let mut conn = get_connection(Some(&lock_db)).unwrap();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            lock_acquired_tx.send(()).unwrap();
            begin_wait_rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3200));
            let released_at = Utc::now();
            tx.commit().unwrap();
            lock_released_tx.send(released_at).unwrap();
        });
        lock_acquired_rx.recv().unwrap();

        let db1 = db_path.clone();
        let first = tokio::spawn(async move {
            dispatch_outbox_with_lease(Some(&db1), lease_secs)
                .await
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        begin_wait_tx.send(()).unwrap();

        entered.notified().await;
        let released_at = lock_released_rx.recv().unwrap();
        lock_holder.join().unwrap();

        let (status, next_retry): (String, String) = {
            let conn = get_connection(Some(&db_path)).unwrap();
            conn.query_row(
                "SELECT status, next_retry_at FROM notification_outbox WHERE id = ?1;",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        // Claim connection must be dropped before sending HTTP POST (no DB lock held in flight).
        job_applier_core::db::exclusive_db_operation(
            Some(&db_path),
            std::time::Duration::from_millis(200),
            || Ok(()),
        )
        .expect("dispatch must not hold a DB connection across HTTP POST");
        assert!(status.starts_with("sending:"));
        let lease_deadline = DateTime::parse_from_rfc3339(&next_retry)
            .unwrap()
            .with_timezone(&Utc);
        assert!(
            lease_deadline > Utc::now(),
            "claim lease expired while waiting on write lock: lease={lease_deadline}, released_at={released_at}"
        );
        assert!(
            lease_deadline >= released_at + Duration::seconds(lease_secs - 1),
            "claim lease was computed before write lock release: lease={lease_deadline}, released_at={released_at}"
        );

        let second_sent = dispatch_outbox_with_lease(Some(&db_path), lease_secs)
            .await
            .unwrap();
        assert_eq!(second_sent, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        release.notify_waiters();
        assert_eq!(first.await.unwrap(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn outbox_max_attempt_count_fails_cleanly_on_both_error_paths() {
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let conn = get_connection(Some(&db_path)).unwrap();

        let http_id = new_row(&db_path, "max-http");
        conn.execute(
            "UPDATE notification_outbox SET attempt_count = ?1 WHERE id = ?2;",
            params![i64::MAX, http_id],
        )
        .unwrap();
        let (url, _) = mock_ntfy(vec!["500 Internal Server Error"], None).await;
        set_env(&url);
        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 0);

        let err_id = new_row(&db_path, "max-err");
        conn.execute(
            "UPDATE notification_outbox SET attempt_count = ?1 WHERE id = ?2;",
            params![i64::MAX, err_id],
        )
        .unwrap();
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        set_env(&format!("http://{closed_addr}"));
        assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 0);

        for row_id in [&http_id, &err_id] {
            let (status, attempts, err): (String, i64, String) = conn
                .query_row(
                    "SELECT status, attempt_count, last_error FROM notification_outbox WHERE id = ?1;",
                    params![row_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "failed");
            assert_eq!(attempts, i64::MAX);
            assert!(!err.is_empty());
        }
    }
}
