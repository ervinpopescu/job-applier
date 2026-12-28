use anyhow::Result;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use job_applier_core::db::{get_connection, init_db};
use job_applier_core::utils::{get_secret, now_local_str};
use reqwest::Client;
use rusqlite::params;
use std::path::Path;
use tracing::warn;
use uuid::Uuid;

const MAX_ATTEMPTS: i64 = 5;
const CLAIM_LEASE_SECS: i64 = 60;

fn format_utc_rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

struct OutboxCandidate {
    id: String,
    status: String,
    next_retry_at: Option<String>,
    title: String,
    message: String,
    urgency: String,
    attempt_count: i64,
}

/// Dispatches pending notifications from `notification_outbox` to ntfy with exponential backoff.
pub async fn dispatch_outbox(custom_db_path: Option<&Path>) -> Result<usize> {
    init_db(custom_db_path)?;
    let ntfy_url = std::env::var("NTFY_URL").unwrap_or_else(|_| "http://ntfy:80".to_string());
    let topic = std::env::var("NTFY_TOPIC").unwrap_or_else(|_| "job-alerts".to_string());
    let token = get_secret("NTFY_TOKEN", "");

    let due: Vec<OutboxCandidate> = {
        let conn = get_connection(custom_db_path)?;
        let now = format_utc_rfc3339(Utc::now());
        // Only fixed-width UTC RFC3339 `Z` values wait; legacy/malformed values are due now.
        let mut stmt = conn.prepare(
            "SELECT id, status, next_retry_at, title, message, urgency,
                    CASE WHEN typeof(attempt_count) = 'integer' AND attempt_count >= 0 THEN attempt_count ELSE 0 END
             FROM notification_outbox
             WHERE (status = 'pending' OR status LIKE 'sending:%')
               AND (
                 next_retry_at IS NULL
                 OR next_retry_at NOT GLOB '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9]T[0-2][0-9]:[0-5][0-9]:[0-5][0-9]Z'
                 OR next_retry_at <= ?1
               )
             ORDER BY created_at ASC
             LIMIT 20;",
        )?;
        let rows = stmt
            .query_map(params![now], |r| {
                Ok(OutboxCandidate {
                    id: r.get(0)?,
                    status: r.get(1)?,
                    next_retry_at: r.get(2)?,
                    title: r.get(3)?,
                    message: r.get(4)?,
                    urgency: r.get(5)?,
                    attempt_count: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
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
        // (10s), so only a crash between POST and DB update can send a row twice.
        let claim_token = format!("sending:{}", Uuid::new_v4());
        let claim_until = format_utc_rfc3339(Utc::now() + Duration::seconds(CLAIM_LEASE_SECS));
        let claimed = {
            let conn = get_connection(custom_db_path)?;
            conn.execute(
                "UPDATE notification_outbox
                 SET status = ?1, next_retry_at = ?2
                 WHERE id = ?3 AND status = ?4 AND next_retry_at IS ?5;",
                params![
                    claim_token,
                    claim_until,
                    row.id,
                    row.status,
                    row.next_retry_at
                ],
            )?
        };
        if claimed == 0 {
            continue;
        }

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

        let conn = get_connection(custom_db_path)?;
        match req.send().await {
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
