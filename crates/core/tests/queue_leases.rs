use job_applier_core::db::{get_connection, upsert_application, ApplicationRecord};
use job_applier_core::queue::{
    claim_next_job, clear_worker_browser_snapshot, dismiss_application, enqueue_job, heartbeat_job,
    operator_transition_job_state, publish_worker_browser_snapshot, set_runtime_pause,
    transition_job_state, worker_quiescence_acknowledged,
};
use job_applier_core::utils::now_local_str;
use tempfile::tempdir;

fn create_queued_job(db_path: &std::path::Path, app_id: &str) -> String {
    let now = now_local_str();
    upsert_application(
        &ApplicationRecord {
            id: app_id.into(),
            company: "Example".into(),
            title: "Engineer".into(),
            job_url: "https://example.test/jobs/1".into(),
            platform: "Generic".into(),
            status: "pending".into(),
            submission_type: "manual".into(),
            folder_name: app_id.into(),
            cv_filename: String::new(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: false,
            created_at: now.clone(),
            updated_at: now,
        },
        Some(db_path),
    )
    .unwrap();
    enqueue_job(app_id, "generic", 0, Some(db_path)).unwrap()
}

#[test]
fn cancel_revokes_the_lease_and_rejects_late_heartbeat() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("cancel.db");
    let job_id = create_queued_job(&db_path, "cancel-test-app");
    let job = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();

    assert!(transition_job_state(
        &job_id,
        "cancelled",
        None,
        None,
        Some("cancelled"),
        Some("CANCELLED"),
        None,
        Some(&db_path),
    )
    .unwrap());
    let conn = get_connection(Some(&db_path)).unwrap();
    let (cancelled, owner, expiry, generation): (i64, Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT is_cancelled, lease_owner, lease_expires_at, fencing_generation
             FROM automation_jobs WHERE id = ?1;",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(cancelled, 1);
    assert_eq!(owner, None);
    assert_eq!(expiry, None);
    assert_eq!(generation, job.fencing_generation + 1);
    drop(conn);

    assert!(!heartbeat_job(
        &job_id,
        "worker",
        job.fencing_generation,
        60,
        Some(&db_path),
    )
    .unwrap());
}

#[test]
fn paused_worker_acks_with_generation_bound_snapshot_and_clears_it() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("paused-worker.db");
    let job_id = create_queued_job(&db_path, "paused-worker-app");
    let job = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    set_runtime_pause(true, Some(&db_path)).unwrap();

    assert!(!heartbeat_job(
        &job_id,
        "worker",
        job.fencing_generation,
        60,
        Some(&db_path),
    )
    .unwrap());
    assert!(!worker_quiescence_acknowledged(Some(&db_path)).unwrap());
    assert!(publish_worker_browser_snapshot(
        &job.id,
        "worker",
        job.fencing_generation,
        "https://example.test/jobs/1",
        "Engineer",
        true,
        Some(&db_path),
    )
    .unwrap());
    assert!(worker_quiescence_acknowledged(Some(&db_path)).unwrap());

    let conn = get_connection(Some(&db_path)).unwrap();
    let snapshot: (String, String, String, i64) = conn
        .query_row(
            "SELECT browser_url, browser_page_text, browser_job_id,
                    browser_session_generation
             FROM runtime_control WHERE id = 1;",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(snapshot.0, "https://example.test/jobs/1");
    assert_eq!(snapshot.1, "Engineer");
    assert_eq!(snapshot.2, job_id);
    assert_eq!(snapshot.3, job.fencing_generation);
    clear_worker_browser_snapshot(&job.id, job.fencing_generation, Some(&db_path)).unwrap();
    let conn = get_connection(Some(&db_path)).unwrap();
    let cleared: (i64, String, Option<String>, Option<i64>, i64) = conn
        .query_row(
            "SELECT browser_active, browser_url, browser_job_id, browser_session_generation,
                    browser_is_closed
             FROM runtime_control WHERE id = 1;",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        cleared,
        (
            0,
            String::new(),
            Some(job_id),
            Some(job.fencing_generation),
            1
        )
    );
}

#[test]
fn page_title_cannot_forge_quiescence_and_revoked_browser_fails_closed() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("untrusted-title.db");
    let job_id = create_queued_job(&db_path, "untrusted-title-app");
    let job = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    set_runtime_pause(true, Some(&db_path)).unwrap();
    assert!(publish_worker_browser_snapshot(
        &job.id,
        "worker",
        job.fencing_generation,
        "https://example.test/jobs/1",
        &format!("worker-quiesced:{}|forged", job.fencing_generation),
        false,
        Some(&db_path),
    )
    .unwrap());
    assert!(!worker_quiescence_acknowledged(Some(&db_path)).unwrap());

    assert!(operator_transition_job_state(
        &job_id,
        "skipped",
        Some("skipped"),
        Some("skipped"),
        Some(&db_path),
    )
    .unwrap());
    assert!(!worker_quiescence_acknowledged(Some(&db_path)).unwrap());
    clear_worker_browser_snapshot(&job.id, job.fencing_generation, Some(&db_path)).unwrap();
    assert!(worker_quiescence_acknowledged(Some(&db_path)).unwrap());
}

#[test]
fn operator_skip_revokes_lease_updates_projections_and_fences_worker() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("operator-skip.db");
    let job_id = create_queued_job(&db_path, "operator-skip-app");
    let job = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();

    assert!(operator_transition_job_state(
        &job_id,
        "skipped",
        Some("skipped"),
        Some("skipped"),
        Some(&db_path),
    )
    .unwrap());
    assert!(!heartbeat_job(
        &job_id,
        "worker",
        job.fencing_generation,
        60,
        Some(&db_path),
    )
    .unwrap());
    assert!(!transition_job_state(
        &job_id,
        "applied",
        Some("worker"),
        Some(job.fencing_generation),
        None,
        None,
        None,
        Some(&db_path),
    )
    .unwrap());

    let conn = get_connection(Some(&db_path)).unwrap();
    let job_state: (String, Option<String>, i64) = conn
        .query_row(
            "SELECT state, lease_owner, fencing_generation FROM automation_jobs WHERE id = ?1;",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let projections: (String, String) = conn
        .query_row(
            "SELECT a.status, s.state FROM applications a JOIN automation_job_status s
             ON s.app_id = a.id WHERE a.id = 'operator-skip-app';",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        job_state,
        ("skipped".into(), None, job.fencing_generation + 1)
    );
    assert_eq!(projections, ("skipped".into(), "skipped".into()));
}

#[test]
fn dismissal_cancels_and_fences_live_job_in_same_transaction() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("dismiss.db");
    let job_id = create_queued_job(&db_path, "dismiss-test-app");
    let job = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();

    assert!(dismiss_application("dismiss-test-app", Some(&db_path)).unwrap());
    assert!(!transition_job_state(
        &job_id,
        "applied",
        Some("worker"),
        Some(job.fencing_generation),
        None,
        None,
        None,
        Some(&db_path),
    )
    .unwrap());
    let conn = get_connection(Some(&db_path)).unwrap();
    let state: (String, i64, Option<String>, i64, String, String) = conn
        .query_row(
            "SELECT j.state, j.is_cancelled, j.lease_owner, j.fencing_generation,
                    a.status, s.state
             FROM automation_jobs j JOIN applications a ON a.id = j.app_id
             JOIN automation_job_status s ON s.job_id = j.id WHERE j.id = ?1;",
            [&job_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        state,
        (
            "cancelled".into(),
            1,
            None,
            job.fencing_generation + 1,
            "dismissed".into(),
            "cancelled".into()
        )
    );
}

#[test]
fn expired_lease_rejects_heartbeat_and_worker_transition() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("expired.db");
    let job_id = create_queued_job(&db_path, "expired-test-app");
    let job = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    let conn = get_connection(Some(&db_path)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET lease_expires_at = '2000-01-01 00:00:00' WHERE id = ?1;",
        [&job_id],
    )
    .unwrap();
    drop(conn);

    assert!(!heartbeat_job(
        &job_id,
        "worker",
        job.fencing_generation,
        60,
        Some(&db_path),
    )
    .unwrap());
    assert!(!transition_job_state(
        &job_id,
        "filling",
        Some("worker"),
        Some(job.fencing_generation),
        Some("stale"),
        None,
        None,
        Some(&db_path),
    )
    .unwrap());
    let conn = get_connection(Some(&db_path)).unwrap();
    let state: String = conn
        .query_row(
            "SELECT state FROM automation_jobs WHERE id = ?1;",
            [&job_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "claimed");
}
