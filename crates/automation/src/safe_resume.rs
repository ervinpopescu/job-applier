use crate::adapters::{destination_allowed, select_adapter};
use job_applier_core::db::{get_connection, init_db, DbError};
use job_applier_core::queue::{record_event_on_conn, takeover_lock};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeResumeReport {
    pub safe: bool,
    pub reason: String,
}

struct RuntimeBrowserState {
    closed: bool,
    current_url: String,
    job_id: Option<String>,
    generation: Option<i64>,
    worker_session_id: Option<String>,
    pause_request_id: Option<String>,
    paused: bool,
}

/// Revalidates browser URL scheme, domain, and tenant match before resuming automation
/// after operator manual takeover or pause.
pub fn verify_safe_resume(expected_job_url: &str, current_browser_url: &str) -> SafeResumeReport {
    let Ok(expected) = Url::parse(expected_job_url) else {
        return SafeResumeReport {
            safe: false,
            reason: "invalid_expected_job_url".into(),
        };
    };
    let Ok(current) = Url::parse(current_browser_url) else {
        return SafeResumeReport {
            safe: false,
            reason: "invalid_current_browser_url".into(),
        };
    };

    if current.scheme() != "https" {
        return SafeResumeReport {
            safe: false,
            reason: format!("insecure_scheme:{}", current.scheme()),
        };
    }

    if expected.host_str().is_none() || current.host_str().is_none() {
        return SafeResumeReport {
            safe: false,
            reason: "missing_hostname".into(),
        };
    }

    let adapter = select_adapter(expected_job_url);
    if destination_allowed(expected_job_url, adapter.name(), current_browser_url) {
        return SafeResumeReport {
            safe: true,
            reason: "verified".into(),
        };
    }
    let expected_tenant = expected
        .path()
        .trim_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    let current_tenant = current
        .path()
        .trim_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    SafeResumeReport {
        safe: false,
        reason: if matches!(adapter.name(), "greenhouse" | "lever" | "ashby")
            && !expected_tenant.is_empty()
            && expected_tenant != current_tenant
        {
            "tenant_mismatch".into()
        } else {
            "destination_mismatch".into()
        },
    }
}

#[derive(Debug)]
pub enum TakeoverResumeOutcome {
    Resumed,
    NotOwner,
    Unsafe(SafeResumeReport),
}

/// Validates the durable browser/job snapshot, releases the current owner's
/// lease, and unpauses in one immediate transaction.
pub fn resume_takeover(
    owner: &str,
    custom_path: Option<&Path>,
) -> Result<TakeoverResumeOutcome, DbError> {
    init_db(custom_path)?;
    let _fence = takeover_lock().lock().unwrap();
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let outcome = resume_active_takeover(&tx, owner)?;
    if matches!(outcome, TakeoverResumeOutcome::Resumed) {
        tx.commit()?;
    }
    Ok(outcome)
}

/// Resumes automation only if there is no other owner's live takeover.
pub fn resume_automation(
    owner: &str,
    custom_path: Option<&Path>,
) -> Result<TakeoverResumeOutcome, DbError> {
    init_db(custom_path)?;
    let _fence = takeover_lock().lock().unwrap();
    let mut conn = get_connection(custom_path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (active_owner, takeover_active): (Option<String>, bool) = tx.query_row(
        "SELECT manual_takeover_owner,
                CASE WHEN manual_takeover_owner IS NOT NULL
                          AND manual_takeover_expires_at > datetime('now') THEN 1 ELSE 0 END
         FROM runtime_control WHERE id = 1;",
        [],
        |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
    )?;
    if takeover_active {
        if active_owner.as_deref() != Some(owner) {
            return Ok(TakeoverResumeOutcome::NotOwner);
        }
        let outcome = resume_active_takeover(&tx, owner)?;
        if matches!(outcome, TakeoverResumeOutcome::Resumed) {
            tx.commit()?;
        }
        return Ok(outcome);
    }

    let resumed = tx.execute(
        "UPDATE runtime_control
         SET is_stopped = 0, is_paused = 0, pause_request_id = NULL,
             updated_at = datetime('now')
         WHERE id = 1
           AND NOT (manual_takeover_owner IS NOT NULL
                    AND manual_takeover_expires_at > datetime('now'));",
        [],
    )?;
    if resumed != 1 {
        return Ok(TakeoverResumeOutcome::NotOwner);
    }
    record_event_on_conn(
        &tx,
        None,
        None,
        "emergency_stop_cleared",
        "INFO",
        "circuit_breaker",
        "Emergency stop cleared by operator: API resume.",
        Some(&serde_json::json!({"reason": "API resume"})),
    )?;
    tx.commit()?;
    Ok(TakeoverResumeOutcome::Resumed)
}

fn resume_active_takeover(
    tx: &Transaction<'_>,
    owner: &str,
) -> Result<TakeoverResumeOutcome, DbError> {
    let owns_active_lease: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM runtime_control WHERE id = 1
              AND manual_takeover_owner = ?1
              AND manual_takeover_expires_at > datetime('now')
        );",
        [owner],
        |row| row.get::<_, i64>(0).map(|value| value != 0),
    )?;
    if !owns_active_lease {
        return Ok(TakeoverResumeOutcome::NotOwner);
    }

    let report = verify_runtime_browser(tx)?;
    if !report.safe {
        return Ok(TakeoverResumeOutcome::Unsafe(report));
    }
    let released = tx.execute(
        "UPDATE runtime_control
         SET manual_takeover_owner = NULL, manual_takeover_expires_at = NULL, updated_at = datetime('now')
         WHERE id = 1 AND manual_takeover_owner = ?1
           AND manual_takeover_expires_at > datetime('now');",
        [owner],
    )?;
    if released != 1 {
        return Ok(TakeoverResumeOutcome::NotOwner);
    }
    tx.execute(
        "UPDATE runtime_control SET is_paused = 0, pause_request_id = NULL,
         updated_at = datetime('now') WHERE id = 1;",
        [],
    )?;
    Ok(TakeoverResumeOutcome::Resumed)
}

fn verify_runtime_browser(conn: &Connection) -> Result<SafeResumeReport, DbError> {
    let state: RuntimeBrowserState = conn.query_row(
        "SELECT browser_is_closed, COALESCE(browser_url, ''), browser_job_id,
                browser_session_generation, browser_worker_session_id, pause_request_id,
                is_paused
         FROM runtime_control WHERE id = 1;",
        [],
        |row| {
            Ok(RuntimeBrowserState {
                closed: row.get::<_, i64>(0)? != 0,
                current_url: row.get(1)?,
                job_id: row.get(2)?,
                generation: row.get(3)?,
                worker_session_id: row.get(4)?,
                pause_request_id: row.get(5)?,
                paused: row.get::<_, i64>(6)? != 0,
            })
        },
    )?;
    if !state.closed {
        let (Some(job_id), Some(generation)) = (state.job_id, state.generation) else {
            return Ok(SafeResumeReport {
                safe: false,
                reason: "browser_owner_invalid".into(),
            });
        };
        let acknowledged = match (state.worker_session_id, state.pause_request_id) {
            (Some(worker_session_id), Some(pause_request_id)) if state.paused => conn.query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM worker_quiescence_acks
                    WHERE job_id = ?1 AND generation = ?2 AND worker_session_id = ?3
                      AND pause_request_id = ?4
                 );",
                params![job_id, generation, worker_session_id, pause_request_id],
                |row| row.get::<_, i64>(0).map(|value| value != 0),
            )?,
            _ => false,
        };
        if !acknowledged {
            return Ok(SafeResumeReport {
                safe: false,
                reason: "browser_not_quiesced".into(),
            });
        }
        let expected_url = conn
            .query_row(
                "SELECT a.job_url FROM automation_jobs j
                 JOIN applications a ON a.id = j.app_id
                 WHERE j.id = ?1 AND j.fencing_generation = ?2 AND j.is_cancelled = 0
                   AND j.state IN ('claimed', 'navigating', 'filling', 'validating',
                     'submit_intent', 'verifying', 'auth_required', 'mfa_required',
                     'captcha_required', 'unknown_question', 'ambiguous_submission');",
                params![job_id, generation],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        return Ok(match expected_url {
            Some(expected_url) => verify_safe_resume(&expected_url, &state.current_url),
            None => SafeResumeReport {
                safe: false,
                reason: "browser_owner_invalid".into(),
            },
        });
    }

    let active_job: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_jobs WHERE state IN (
            'claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying',
            'auth_required', 'mfa_required', 'captcha_required', 'unknown_question',
            'ambiguous_submission'
        ));",
        [],
        |row| row.get::<_, i64>(0).map(|value| value != 0),
    )?;
    Ok(if active_job {
        SafeResumeReport {
            safe: false,
            reason: "browser_unavailable".into(),
        }
    } else {
        SafeResumeReport {
            safe: true,
            reason: "no_active_job".into(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_resume_checks() {
        assert!(
            verify_safe_resume(
                "https://boards.greenhouse.io/acme/jobs/1",
                "https://boards.greenhouse.io/acme/jobs/1#app"
            )
            .safe
        );
        assert!(
            !verify_safe_resume(
                "https://boards.greenhouse.io/acme/jobs/1",
                "http://boards.greenhouse.io/acme/jobs/1"
            )
            .safe
        );
        assert!(
            !verify_safe_resume(
                "https://boards.greenhouse.io/acme/jobs/1",
                "https://evil.example.com/phish"
            )
            .safe
        );
        assert_eq!(
            verify_safe_resume(
                "https://boards.greenhouse.io/acme/jobs/1",
                "https://boards.greenhouse.io/other/jobs/1"
            )
            .reason,
            "tenant_mismatch"
        );
        assert!(
            verify_safe_resume(
                "https://boards.greenhouse.io/acme/jobs/1",
                "https://job-boards.greenhouse.io/acme/jobs/1"
            )
            .safe
        );
        assert!(
            !verify_safe_resume(
                "https://boards.greenhouse.io/acme/jobs/1",
                "https://job-boards.greenhouse.io:444/acme/jobs/1"
            )
            .safe
        );
    }

    #[test]
    fn automation_resume_keeps_another_owners_takeover_paused() {
        use job_applier_core::db::get_connection;
        use job_applier_core::queue::get_runtime_control;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("automation-resume.db");
        init_db(Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute(
            "UPDATE runtime_control SET is_paused = 1, is_stopped = 1,
             manual_takeover_owner = 'holder',
             manual_takeover_expires_at = datetime('now', '+5 minutes') WHERE id = 1;",
            [],
        )
        .unwrap();
        drop(conn);

        assert!(matches!(
            resume_automation("other", Some(&db_path)).unwrap(),
            TakeoverResumeOutcome::NotOwner
        ));
        let control = get_runtime_control(Some(&db_path)).unwrap();
        assert_eq!(control.manual_takeover_owner.as_deref(), Some("holder"));
        assert!(control.is_paused);
        assert!(control.is_stopped);

        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute(
            "UPDATE runtime_control SET manual_takeover_owner = NULL,
             manual_takeover_expires_at = NULL WHERE id = 1;",
            [],
        )
        .unwrap();
        drop(conn);
        assert!(matches!(
            resume_automation("operator", Some(&db_path)).unwrap(),
            TakeoverResumeOutcome::Resumed
        ));
        let control = get_runtime_control(Some(&db_path)).unwrap();
        assert!(!control.is_paused);
        assert!(!control.is_stopped);
    }

    #[test]
    fn takeover_resume_uses_durable_browser_url_and_releases_only_after_checks() {
        use job_applier_core::db::{upsert_application, ApplicationRecord};
        use job_applier_core::queue::{
            claim_next_job, claim_takeover, enqueue_job, get_runtime_control,
            publish_worker_browser_snapshot,
        };
        use job_applier_core::utils::now_local_str;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("resume.db");
        let now = now_local_str();
        upsert_application(
            &ApplicationRecord {
                id: "resume-app".into(),
                company: "Acme".into(),
                title: "Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/1".into(),
                platform: "Greenhouse".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "resume-app".into(),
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
        let job_id = enqueue_job("resume-app", "greenhouse", 0, Some(&db_path)).unwrap();
        let job = claim_next_job("worker", 120, Some(&db_path))
            .unwrap()
            .unwrap();
        assert_eq!(job.id, job_id);
        assert!(claim_takeover("operator", 300, Some(&db_path)).unwrap());
        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://boards.greenhouse.io/acme/jobs/1",
            "Engineer application",
            false,
            Some(&db_path),
        )
        .unwrap());
        assert!(matches!(
            resume_takeover("operator", Some(&db_path)).unwrap(),
            TakeoverResumeOutcome::Unsafe(SafeResumeReport {
                reason,
                ..
            }) if reason == "browser_not_quiesced"
        ));
        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://evil.example/phish",
            "Unexpected page",
            true,
            Some(&db_path),
        )
        .unwrap());

        assert!(matches!(
            resume_takeover("operator", Some(&db_path)).unwrap(),
            TakeoverResumeOutcome::Unsafe(_)
        ));
        let control = get_runtime_control(Some(&db_path)).unwrap();
        assert_eq!(control.manual_takeover_owner.as_deref(), Some("operator"));
        assert!(control.is_paused);

        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://boards.greenhouse.io/acme/jobs/1",
            "Engineer application",
            true,
            Some(&db_path),
        )
        .unwrap());
        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute(
            "DELETE FROM worker_quiescence_acks WHERE job_id = ?1 AND generation = ?2 AND worker_session_id = 'worker';",
            params![job.id, job.fencing_generation],
        ).unwrap();
        let pause_request_id: String = conn
            .query_row(
                "SELECT pause_request_id FROM runtime_control WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO worker_quiescence_acks (job_id, generation, worker_session_id, pause_request_id, acknowledged_at)
             VALUES (?1, ?2, 'other-session', ?3, datetime('now'));",
            params![job.id, job.fencing_generation, pause_request_id],
        ).unwrap();
        drop(conn);
        assert!(matches!(
            resume_takeover("operator", Some(&db_path)).unwrap(),
            TakeoverResumeOutcome::Unsafe(SafeResumeReport { reason, .. }) if reason == "browser_not_quiesced"
        ));
        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://boards.greenhouse.io/acme/jobs/1",
            "Engineer application",
            true,
            Some(&db_path),
        )
        .unwrap());
        assert!(matches!(
            resume_takeover("operator", Some(&db_path)).unwrap(),
            TakeoverResumeOutcome::Resumed
        ));
        let control = get_runtime_control(Some(&db_path)).unwrap();
        assert!(control.manual_takeover_owner.is_none());
        assert!(!control.is_paused);
    }
}
