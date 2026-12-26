use anyhow::Result;
use chrono::{Duration, Utc};
use job_applier_core::db::{get_connection, init_db};
use job_applier_core::utils::{get_secret, now_local_str, now_utc_str};
use reqwest::Client;
use rusqlite::params;
use std::path::Path;
use tracing::warn;

const MAX_ATTEMPTS: i64 = 5;

/// Dispatches pending notifications from `notification_outbox` to ntfy with exponential backoff.
pub async fn dispatch_outbox(custom_db_path: Option<&Path>) -> Result<usize> {
    init_db(custom_db_path)?;
    let ntfy_url = std::env::var("NTFY_URL").unwrap_or_else(|_| "http://ntfy:80".to_string());
    let topic = std::env::var("NTFY_TOPIC").unwrap_or_else(|_| "job-alerts".to_string());
    let token = get_secret("NTFY_TOKEN", "");

    let pending: Vec<(String, String, String, String, i64)> = {
        let conn = get_connection(custom_db_path)?;
        let now = now_utc_str();
        let mut stmt = conn.prepare(
            "SELECT id, title, message, urgency, attempt_count
             FROM notification_outbox
             WHERE status = 'pending' AND (next_retry_at IS NULL OR next_retry_at <= ?1)
             ORDER BY created_at ASC LIMIT 20;",
        )?;
        let rows = stmt
            .query_map(params![now], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    if pending.is_empty() {
        return Ok(0);
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let endpoint = format!("{}/{}", ntfy_url.trim_end_matches('/'), topic);
    let mut sent = 0usize;

    for (id, title, message, urgency, attempts) in pending {
        let priority = match urgency.as_str() {
            "critical" => "5",
            "high" => "4",
            "low" => "2",
            _ => "3",
        };
        let mut req = client
            .post(&endpoint)
            .header("Title", title)
            .header("Priority", priority)
            .body(message);
        if !token.is_empty() {
            req = req.bearer_auth(&token);
        }

        let conn = get_connection(custom_db_path)?;
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                conn.execute(
                    "UPDATE notification_outbox SET status = 'sent', sent_at = ?1 WHERE id = ?2;",
                    params![now_local_str(), id],
                )?;
                sent += 1;
            }
            Ok(resp) => {
                let err = format!("HTTP {}", resp.status());
                mark_outbox_retry(&conn, &id, attempts + 1, &err)?;
            }
            Err(e) => {
                warn!(id, error = %e, "ntfy dispatch failed");
                mark_outbox_retry(&conn, &id, attempts + 1, &e.to_string())?;
            }
        }
    }

    Ok(sent)
}

fn mark_outbox_retry(
    conn: &rusqlite::Connection,
    id: &str,
    next_attempt: i64,
    err: &str,
) -> Result<()> {
    if next_attempt >= MAX_ATTEMPTS {
        conn.execute(
            "UPDATE notification_outbox SET status = 'failed', attempt_count = ?1, last_error = ?2 WHERE id = ?3;",
            params![next_attempt, err, id],
        )?;
    } else {
        let backoff_secs = 30i64 * (1i64 << next_attempt.min(5));
        let next_retry = (Utc::now() + Duration::seconds(backoff_secs))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        conn.execute(
            "UPDATE notification_outbox SET attempt_count = ?1, last_error = ?2, next_retry_at = ?3 WHERE id = ?4;",
            params![next_attempt, err, next_retry, id],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_applier_core::queue::enqueue_notification;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn start_mock_ntfy(status_line: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_task.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), hits)
    }

    async fn run_child_scenario(scenario: &str) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("outbox.db");
        let id = enqueue_notification(
            "test",
            "Test Alert",
            "Synthetic message",
            "normal",
            "info",
            None,
            None,
            None,
            None,
            Some(&db_path),
        )
        .unwrap();

        match scenario {
            "east" => {
                let (url, hits) = start_mock_ntfy("500 Internal Server Error").await;
                std::env::set_var("NTFY_URL", url);
                std::env::set_var("NTFY_TOPIC", "test-alerts");
                std::env::remove_var("NTFY_TOKEN");

                assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 0);
                assert_eq!(hits.load(Ordering::SeqCst), 1);

                // Retry backoff is 60s; an immediate second dispatch must not send again.
                assert_eq!(dispatch_outbox(Some(&db_path)).await.unwrap(), 0);
                assert_eq!(
                    hits.load(Ordering::SeqCst),
                    1,
                    "east of UTC (+02:00) retried immediately without honoring backoff"
                );
            }
            "west" => {
                let (url, hits) = start_mock_ntfy("200 OK").await;
                std::env::set_var("NTFY_URL", url);
                std::env::set_var("NTFY_TOPIC", "test-alerts");
                std::env::remove_var("NTFY_TOKEN");

                let due_utc = (Utc::now() - Duration::seconds(5))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
                let conn = get_connection(Some(&db_path)).unwrap();
                conn.execute(
                    "UPDATE notification_outbox SET attempt_count = 1, next_retry_at = ?1 WHERE id = ?2;",
                    params![due_utc, id],
                )
                .unwrap();

                assert_eq!(
                    dispatch_outbox(Some(&db_path)).await.unwrap(),
                    1,
                    "west of UTC (-05:00) stalled a retry that was already due in UTC"
                );
                assert_eq!(hits.load(Ordering::SeqCst), 1);
            }
            other => panic!("unknown scenario: {other}"),
        }
    }

    #[tokio::test]
    async fn outbox_retry_uses_utc_regardless_of_local_timezone() {
        if let Ok(scenario) = std::env::var("NTFY_TZ_TEST_SCENARIO") {
            run_child_scenario(&scenario).await;
            return;
        }

        for (scenario, tz) in [("east", "<+02>-2"), ("west", "<-05>5")] {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ntfy::tests::outbox_retry_uses_utc_regardless_of_local_timezone",
                    "--nocapture",
                ])
                .env("NTFY_TZ_TEST_SCENARIO", scenario)
                .env("TZ", tz)
                .output()
                .expect("re-exec ntfy tz test");
            assert!(
                out.status.success(),
                "scenario '{scenario}' (TZ={tz}) failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
