use chrono::{Duration, Utc};
use job_applier_core::db::{get_connection, upsert_application, ApplicationRecord};
use job_applier_core::queue::{claim_next_job, enqueue_job};
use job_applier_core::utils::now_local_str;
use tempfile::tempdir;

fn create_job(db_path: &std::path::Path, app_id: &str, status: &str) -> String {
    let now = now_local_str();
    upsert_application(
        &ApplicationRecord {
            id: app_id.into(),
            company: "Example".into(),
            title: "Engineer".into(),
            job_url: "https://example.test/jobs/1".into(),
            platform: "Generic".into(),
            status: status.into(),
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
fn retry_wait_job_is_claimed_after_its_retry_time() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("retry.db");
    let job_id = create_job(&db_path, "retry-test-app", "pending");
    let conn = get_connection(Some(&db_path)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'retry_wait', next_retry_at = '2000-01-01 00:00:00' WHERE id = ?1;",
        [&job_id],
    )
    .unwrap();
    drop(conn);

    let claimed = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, job_id);
    assert_eq!(claimed.state, "claimed");
}

#[test]
fn claim_excludes_applied_and_dismissed_applications() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("terminal-apps.db");
    create_job(&db_path, "applied-test-app", "applied");
    create_job(&db_path, "dismissed-test-app", "dismissed");
    assert!(claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .is_none());
}

#[test]
fn claim_compares_expiry_against_utc_time() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("utc-expiry.db");
    let job_id = create_job(&db_path, "utc-expiry-app", "pending");
    let original = claim_next_job("first-worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    let conn = get_connection(Some(&db_path)).unwrap();
    let future = (Utc::now() + Duration::minutes(5))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    conn.execute(
        "UPDATE automation_jobs SET lease_expires_at = ?1 WHERE id = ?2;",
        (&future, &job_id),
    )
    .unwrap();
    drop(conn);
    assert!(claim_next_job("second-worker", 60, Some(&db_path))
        .unwrap()
        .is_none());

    let conn = get_connection(Some(&db_path)).unwrap();
    let expired = (Utc::now() - Duration::minutes(5))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    conn.execute(
        "UPDATE automation_jobs SET lease_expires_at = ?1 WHERE id = ?2;",
        (&expired, &job_id),
    )
    .unwrap();
    drop(conn);
    let reclaimed = claim_next_job("second-worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    assert_eq!(reclaimed.id, original.id);
    assert_eq!(reclaimed.lease_owner.as_deref(), Some("second-worker"));
}

#[test]
fn jobs_of_the_same_second_are_claimed_in_queue_order() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("fifo.db");
    let first = create_job(&db_path, "first", "pending");
    create_job(&db_path, "second", "pending");
    create_job(&db_path, "third", "pending");
    let conn = get_connection(Some(&db_path)).unwrap();
    // Same creation second; the first job has a different update time, as after
    // a released claim.
    conn.execute(
        "UPDATE automation_jobs SET created_at = '2026-01-01 00:00:00',
             updated_at = CASE id WHEN ?1 THEN '2026-01-01' ELSE '2026-01-02' END",
        [&first],
    )
    .unwrap();
    drop(conn);
    let claimed = claim_next_job("worker", 60, Some(&db_path))
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, first);
}
