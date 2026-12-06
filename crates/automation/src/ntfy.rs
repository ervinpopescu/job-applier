use anyhow::Result;
use chrono::{Duration, Utc};
use job_applier_core::db::{get_connection, init_db};
use job_applier_core::utils::{get_secret, now_local_str};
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
        let now = now_local_str();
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
