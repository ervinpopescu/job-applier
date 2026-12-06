use chrono::{Local, NaiveDateTime};
use job_applier_core::db::{get_connection, init_db};
use job_applier_core::queue::{get_adapter_control, get_runtime_control};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyDecision {
    pub allowed: bool,
    pub reason: String,
}

/// Enforces canary approval, daily submission caps (5/day), pacing (300s),
/// global pause/stop state, and worker lease fencing before final submit.
pub fn check_submission_safety(
    adapter_name: &str,
    job_id: &str,
    worker_id: &str,
    expected_generation: i64,
    custom_db_path: Option<&Path>,
) -> anyhow::Result<SafetyDecision> {
    init_db(custom_db_path)?;

    let rc = get_runtime_control(custom_db_path)?;
    if rc.is_stopped {
        return Ok(SafetyDecision {
            allowed: false,
            reason: "global_emergency_stop_active".into(),
        });
    }
    if rc.is_paused {
        return Ok(SafetyDecision {
            allowed: false,
            reason: "runtime_paused".into(),
        });
    }

    let conn = get_connection(custom_db_path)?;

    // Verify worker still owns active lease at expected fencing generation
    let lease_valid: bool = conn
        .query_row(
            "SELECT 1 FROM automation_jobs
             WHERE id = ?1 AND lease_owner = ?2 AND fencing_generation = ?3 AND is_cancelled = 0;",
            params![job_id, worker_id, expected_generation],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !lease_valid {
        return Ok(SafetyDecision {
            allowed: false,
            reason: "worker_lease_fenced_or_cancelled".into(),
        });
    }

    let Some(ctrl) = get_adapter_control(adapter_name, custom_db_path)? else {
        return Ok(SafetyDecision {
            allowed: false,
            reason: format!("unknown_adapter:{adapter_name}"),
        });
    };

    if !ctrl.is_enabled {
        return Ok(SafetyDecision {
            allowed: false,
            reason: format!("adapter_disabled:{adapter_name}"),
        });
    }
    if ctrl.confirmed_canary_count < 1 {
        return Ok(SafetyDecision {
            allowed: false,
            reason: format!("canary_approval_required:{adapter_name}"),
        });
    }

    // Pacing check (default 300s)
    if let Some(last_str) = &ctrl.last_submission_at {
        if let Ok(last_dt) = NaiveDateTime::parse_from_str(last_str, "%Y-%m-%d %H:%M:%S") {
            let elapsed = (Local::now().naive_local() - last_dt).num_seconds();
            if elapsed >= 0 && elapsed < ctrl.min_interval_seconds {
                return Ok(SafetyDecision {
                    allowed: false,
                    reason: format!(
                        "pacing_cooldown_active:{}_of_{}s",
                        elapsed, ctrl.min_interval_seconds
                    ),
                });
            }
        }
    }

    // Daily cap check (default 5/day)
    let today_prefix = format!("{}%", Local::now().format("%Y-%m-%d"));
    let today_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM application_attempts
         WHERE outcome = 'applied' AND created_at LIKE ?1;",
        params![today_prefix],
        |r| r.get(0),
    )?;
    if today_count >= ctrl.max_daily_submissions {
        return Ok(SafetyDecision {
            allowed: false,
            reason: format!(
                "daily_limit_reached:{today_count}/{}",
                ctrl.max_daily_submissions
            ),
        });
    }

    Ok(SafetyDecision {
        allowed: true,
        reason: "allowed".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_applier_core::db::{upsert_application, ApplicationRecord};
    use job_applier_core::queue::{claim_next_job, enqueue_job};
    use job_applier_core::utils::now_local_str;

    #[test]
    fn test_safety_guard_blocks_disabled_adapter_and_canary() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("safety.db");
        init_db(Some(&db)).unwrap();

        let rec = ApplicationRecord {
            id: "a1".into(),
            company: "Acme".into(),
            title: "Eng".into(),
            job_url: "https://boards.greenhouse.io/acme/jobs/1".into(),
            platform: "Greenhouse".into(),
            status: "pending".into(),
            submission_type: "auto".into(),
            folder_name: "a1".into(),
            cv_filename: "cv.pdf".into(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now_local_str(),
            updated_at: now_local_str(),
        };
        upsert_application(&rec, Some(&db)).unwrap();
        let _jid = enqueue_job("a1", "greenhouse", 1, Some(&db)).unwrap();
        let job = claim_next_job("w1", 120, Some(&db)).unwrap().unwrap();

        let dec = check_submission_safety(
            "greenhouse",
            &job.id,
            "w1",
            job.fencing_generation,
            Some(&db),
        )
        .unwrap();
        assert!(!dec.allowed);
        assert!(dec.reason.contains("adapter_disabled"));
    }
}
