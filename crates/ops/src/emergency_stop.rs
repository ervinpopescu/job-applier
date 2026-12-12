use job_applier_core::db::{get_connection, init_db};
use job_applier_core::queue::{
    enqueue_notification_on_conn, queue_lock, record_event, record_event_on_conn, takeover_lock,
};
use job_applier_core::utils::{now_local_str, now_utc_str};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;

fn owner_matches_on_conn(conn: &Connection, owner: &str, now_utc: &str) -> rusqlite::Result<bool> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT manual_takeover_owner, manual_takeover_expires_at FROM runtime_control WHERE id = 1;",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(matches!(
        row,
        Some((Some(o), Some(exp))) if o == owner && exp.as_str() > now_utc
    ))
}

pub fn emergency_stop(
    reason: &str,
    custom_db_path: Option<&Path>,
    expected_owner: Option<&str>,
) -> anyhow::Result<Value> {
    init_db(custom_db_path)?;
    let _t_guard = takeover_lock().lock().unwrap();
    let _q_guard = queue_lock().lock().unwrap();

    let mut conn = get_connection(custom_db_path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

    if let Some(owner) = expected_owner {
        if !owner_matches_on_conn(&tx, owner, &now_utc_str())? {
            return Ok(json!({
                "status": "rejected",
                "reason": "takeover_owner_required",
                "message": "Only the current takeover owner may engage emergency stop."
            }));
        }
    }

    let now_str = now_local_str();

    // Convert in-flight submit_intent / verifying jobs to ambiguous_submission
    let ambiguous_ids: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, state FROM automation_jobs WHERE state IN ('submit_intent', 'verifying') ORDER BY id;",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    for (job_id, prev_state) in ambiguous_ids {
        let msg = format!(
            "Emergency stop interrupted {prev_state}; manual outcome verification is required."
        );
        tx.execute(
            "UPDATE automation_jobs
             SET state = 'ambiguous_submission', checkpoint = 'emergency_stop_ambiguous',
                 error_code = 'EMERGENCY_STOP_AMBIGUOUS', error_message = ?1,
                 lease_owner = NULL, lease_expires_at = NULL,
                 fencing_generation = fencing_generation + 1, updated_at = ?2
             WHERE id = ?3;",
            params![msg, now_str, job_id],
        )?;
        let _ = tx.execute(
            "UPDATE automation_job_status SET state = 'ambiguous_submission', step = 'emergency_stop_ambiguous', updated_at = ?1 WHERE job_id = ?2;",
            params![now_str, job_id],
        );
        record_event_on_conn(
            &tx,
            Some(&job_id),
            None,
            "emergency_stop_ambiguous",
            "ERROR",
            "emergency_stop_ambiguous",
            &msg,
            None,
        )?;
    }

    tx.execute(
        "UPDATE runtime_control
         SET is_stopped = 1, is_paused = 1,
             pause_request_id = lower(hex(randomblob(16))),
             browser_shutdown_generation = MAX(
                 COALESCE(browser_shutdown_generation, 0),
                 COALESCE(browser_session_generation, 0)
             ) + 1,
             manual_takeover_owner = NULL,
             manual_takeover_expires_at = NULL,
             updated_at = ?1
         WHERE id = 1;",
        params![now_str],
    )?;

    let revoked = tx.execute(
        "UPDATE automation_jobs
         SET state = 'ready', lease_owner = NULL,
             fencing_generation = fencing_generation + 1,
             lease_expires_at = NULL, updated_at = ?1
         WHERE state IN ('claimed', 'navigating', 'filling', 'validating');",
        params![now_str],
    )?;

    let details = json!({"reason": reason, "revoked_jobs_count": revoked});
    record_event_on_conn(
        &tx,
        None,
        None,
        "emergency_stop_engaged",
        "CRITICAL",
        "circuit_breaker",
        &format!("EMERGENCY STOP ENGAGED: {reason}. Revoked {revoked} active worker leases."),
        Some(&details),
    )?;
    enqueue_notification_on_conn(
        &tx,
        "system_failure",
        "Global Emergency Stop Engaged",
        &format!("System emergency stop triggered: {reason}. All workers halted."),
        "critical",
        "critical",
        None,
        None,
        None,
        Some(&details),
    )?;

    tx.commit()?;
    Ok(json!({
        "status": "success",
        "is_stopped": true,
        "is_paused": true,
        "revoked_leases_count": revoked,
        "message": format!("Emergency stop engaged. {revoked} leases revoked."),
        "timestamp": now_str,
    }))
}

pub fn clear_emergency_stop(
    reason: &str,
    custom_db_path: Option<&Path>,
    expected_owner: Option<&str>,
) -> anyhow::Result<Value> {
    init_db(custom_db_path)?;
    let _t_guard = takeover_lock().lock().unwrap();
    let now_str = now_local_str();
    let conn = get_connection(custom_db_path)?;

    if let Some(owner) = expected_owner {
        if !owner_matches_on_conn(&conn, owner, &now_utc_str())? {
            return Ok(json!({
                "status": "rejected",
                "reason": "takeover_owner_required",
                "message": "Only the current takeover owner may clear emergency stop."
            }));
        }
    }

    conn.execute(
        "UPDATE runtime_control SET is_stopped = 0, updated_at = ?1 WHERE id = 1;",
        params![now_str],
    )?;
    drop(conn);

    record_event(
        None,
        None,
        "emergency_stop_cleared",
        "INFO",
        "circuit_breaker",
        &format!("Emergency stop cleared by operator: {reason}. Workers remain paused awaiting safe resume."),
        Some(&json!({"reason": reason})),
        custom_db_path,
    )?;

    Ok(json!({
        "status": "success",
        "is_stopped": false,
        "is_paused": true,
        "message": "Emergency stop cleared. Automation remains paused awaiting safe resume.",
        "timestamp": now_str,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_applier_core::queue::get_runtime_control;

    #[test]
    fn emergency_stop_and_clear_leave_automation_paused() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("emergency-stop.db");

        let engaged = emergency_stop("test stop", Some(&db_path), None).unwrap();
        assert_eq!(engaged["status"], "success");
        let stopped = get_runtime_control(Some(&db_path)).unwrap();
        assert!(stopped.is_stopped);
        assert!(stopped.is_paused);

        let cleared = clear_emergency_stop("test clear", Some(&db_path), None).unwrap();
        assert_eq!(cleared["status"], "success");
        let resumed = get_runtime_control(Some(&db_path)).unwrap();
        assert!(!resumed.is_stopped);
        assert!(resumed.is_paused);
    }
}
