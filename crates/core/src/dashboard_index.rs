use crate::db::{
    canonical_url_rules, canonicalize_url, get_connection, init_db, ApplicationRecord,
    DashboardStats, DbError, TrackerStats,
};
use rusqlite::{
    params, params_from_iter, types::Value as SqlValue, Connection, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const FLAG_ALL: i64 = 1;
pub const FLAG_QUEUED: i64 = 2;
pub const FLAG_ACTION_REQUIRED: i64 = 4;
pub const FLAG_PENDING: i64 = 8;
pub const FLAG_APPLIED: i64 = 16;
pub const FLAG_SKIPPED: i64 = 32;
pub const FLAG_FAILED: i64 = 64;

const CHAR_MASK_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789.-_/: ";

/// Mask bit for rows where the FTS5 trigram index can miss a match that Rust's
/// `to_lowercase` finds. Searches always check these rows with the exact matcher.
const FTS_UNSAFE_BIT: i64 = 1 << 62;
/// U+0130 lowercases to two characters in Rust, and FTS5 stops at a NUL. The test
/// `fts_search_finds_every_character_that_rust_folds` proves that the list is complete.
const FTS_UNSAFE_CHARS: &[u32] = &[0, 0x130];

fn char_bit(ch: char) -> Option<i64> {
    if !ch.is_ascii() {
        return None;
    }
    let byte = (ch as u8).to_ascii_lowercase();
    CHAR_MASK_ALPHABET
        .iter()
        .position(|&candidate| candidate == byte)
        .map(|idx| 1_i64 << idx)
}

pub fn char_mask_for_str(text: &str) -> Option<i64> {
    let mut mask = 0_i64;
    for ch in text.chars() {
        mask |= char_bit(ch)?;
    }
    Some(mask)
}

fn sql_char_mask_expr(company: &str, title: &str, job_url: &str) -> String {
    let haystack =
        format!("LOWER({company}) || char(10) || LOWER({title}) || char(10) || LOWER({job_url})");
    let mut parts = Vec::with_capacity(CHAR_MASK_ALPHABET.len());
    for (idx, &byte) in CHAR_MASK_ALPHABET.iter().enumerate() {
        let ch = byte as char;
        let bit = 1_i64 << idx;
        let extra = match ch {
            'k' => format!(" OR instr({haystack}, char(8490)) > 0"),
            'i' => format!(" OR instr({haystack}, char(304)) > 0"),
            _ => String::new(),
        };
        parts.push(format!(
            "(CASE WHEN instr({haystack}, '{ch}') > 0{extra} THEN {bit} ELSE 0 END)"
        ));
    }
    let unsafe_checks = FTS_UNSAFE_CHARS
        .iter()
        .map(|code| format!("instr({haystack}, char({code})) > 0"))
        .collect::<Vec<_>>()
        .join(" OR ");
    parts.push(format!(
        "(CASE WHEN {unsafe_checks} THEN {FTS_UNSAFE_BIT} ELSE 0 END)"
    ));
    parts.join(" | ")
}

/// SQL predicate for an active, non-cancelled automation job.
pub const ACTIVE_JOB_SQL: &str = "is_cancelled = 0 AND state IN ('ready', 'claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying')";

/// Shared current-job ordering for dashboard rows, Mark Done, and requeue.
/// Uses only columns watched by `trg_jobs_au` so heartbeats stay quiet.
pub const CURRENT_JOB_ORDER_SQL: &str = "(is_cancelled = 0 AND state IN ('ready', 'claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying')) DESC, created_at DESC, id DESC";

fn sql_flags_expr(status_lc: &str, job_state_lc: &str) -> String {
    format!(
        "((CASE WHEN {s} != 'dismissed' THEN 1 ELSE 0 END) \
         | (CASE WHEN {s} NOT IN ('dismissed', 'skipped', 'applied', 'failed_permanent', 'failed_retryable', 'failed', 'cancelled') \
             AND (({j} IS NOT NULL AND {j} NOT IN ('skipped', 'applied', 'failed_permanent', 'failed_retryable', 'failed', 'cancelled', 'dismissed')) \
               OR ({j} IS NULL AND {s} IN ('ready', 'queued', 'retry_wait'))) THEN 2 ELSE 0 END) \
         | (CASE WHEN {s} != 'dismissed' AND (\
             {j} IN ('auth_required', 'mfa_required', 'captcha_required', 'manual', 'manual_takeover', 'site_changed', 'unknown_question', 'action_required', 'ambiguous_submission') \
             OR {s} IN ('auth_required', 'mfa_required', 'captcha_required', 'manual', 'manual_takeover', 'site_changed', 'unknown_question', 'action_required', 'ambiguous_submission')) THEN 4 ELSE 0 END) \
         | (CASE WHEN {s} IN ('pending', 'auto_filled') THEN 8 ELSE 0 END) \
         | (CASE WHEN {s} = 'applied' OR {j} = 'applied' THEN 16 ELSE 0 END) \
         | (CASE WHEN {s} IN ('skipped', 'dismissed') OR {j} = 'skipped' THEN 32 ELSE 0 END) \
         | (CASE WHEN {s} NOT IN ('dismissed', 'applied') AND (\
             {s} IN ('failed', 'validation_failed', 'failed_retryable', 'failed_permanent') \
             OR {j} IN ('failed', 'failed_permanent', 'failed_retryable')) THEN 64 ELSE 0 END))",
        s = status_lc,
        j = job_state_lc
    )
}

fn sql_flags_and_attempt_triggers() -> String {
    let mask_new = sql_char_mask_expr("NEW.company", "NEW.title", "NEW.job_url");
    let flags_new_with_job = sql_flags_expr("LOWER(NEW.status)", "LOWER(j.state)");
    let flags_das_new_status = sql_flags_expr("LOWER(NEW.status)", "latest_job_state_lc");
    let flags_das_self = sql_flags_expr("status_lc", "latest_job_state_lc");
    let bump_version = "UPDATE dashboard_counters
                SET count = CASE key WHEN 'apps_version' THEN count + 1 ELSE random() END
                WHERE bucket = 'meta';";
    format!(
        "DROP TRIGGER IF EXISTS trg_apps_ai;
        DROP TRIGGER IF EXISTS trg_apps_au;
        DROP TRIGGER IF EXISTS trg_jobs_ai;
        DROP TRIGGER IF EXISTS trg_jobs_au;
        DROP TRIGGER IF EXISTS trg_jobs_ad;
        DROP TRIGGER IF EXISTS trg_attempts_ad;
        DROP TRIGGER IF EXISTS trg_events_ai;
        DROP TRIGGER IF EXISTS trg_events_ad;

        CREATE TRIGGER IF NOT EXISTS trg_apps_ai
        AFTER INSERT ON applications
        BEGIN
            -- INSERT OR REPLACE deletes conflicting rows without firing DELETE triggers.
            -- Removing displaced read rows fires trg_das_ad to clear their counters and FTS postings.
            DELETE FROM dashboard_app_state
                WHERE app_id = NEW.id OR app_rowid = NEW.rowid;
            INSERT INTO dashboard_counters(bucket, key, count) VALUES ('app_status', NEW.status, 1)
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            INSERT INTO dashboard_counters(bucket, key, count) VALUES ('app_platform', NEW.platform, 1)
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'tracker_status', NEW.status, 1 WHERE LOWER(NEW.status) != 'dismissed'
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'tracker_platform', NEW.platform, 1 WHERE LOWER(NEW.status) != 'dismissed'
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            UPDATE dashboard_counters
                SET count = count + (NEW.status = 'applied' AND COALESCE(NEW.submission_type, 'manual') != 'autonomous_browser')
                WHERE bucket = 'funnel' AND key = 'manual_applied';
            {bump_version}
            INSERT INTO dashboard_app_state (
                app_rowid, app_id, status, status_lc, platform, submission_type,
                company, title, job_url,
                latest_job_id, latest_job_state_lc, flags, char_mask,
                updated_at, created_at
            )
            SELECT
                NEW.rowid,
                NEW.id,
                NEW.status,
                LOWER(NEW.status),
                NEW.platform,
                COALESCE(NEW.submission_type, 'manual'),
                NEW.company,
                NEW.title,
                NEW.job_url,
                j.id,
                LOWER(j.state),
                {flags_new_with_job},
                {mask_new},
                NEW.updated_at,
                NEW.created_at
            FROM (SELECT 1) _one
            LEFT JOIN automation_jobs j
                ON j.id = (
                    SELECT j2.id FROM automation_jobs j2
                    WHERE j2.app_id = NEW.id
                    ORDER BY {CURRENT_JOB_ORDER_SQL}
                    LIMIT 1
                );
            INSERT INTO apps_fts(rowid, company, title, job_url)
                VALUES (NEW.rowid, NEW.company, NEW.title, NEW.job_url);
        END;

        CREATE TRIGGER IF NOT EXISTS trg_apps_au
        AFTER UPDATE ON applications
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'app_status' AND key = OLD.status AND OLD.status != NEW.status;
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'app_status', NEW.status, 1 WHERE OLD.status != NEW.status
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;

            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'app_platform' AND key = OLD.platform AND OLD.platform != NEW.platform;
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'app_platform', NEW.platform, 1 WHERE OLD.platform != NEW.platform
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;

            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'tracker_status' AND key = OLD.status
                  AND LOWER(OLD.status) != 'dismissed'
                  AND (OLD.status != NEW.status OR LOWER(NEW.status) = 'dismissed');
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'tracker_status', NEW.status, 1
                WHERE LOWER(NEW.status) != 'dismissed'
                  AND (OLD.status != NEW.status OR LOWER(OLD.status) = 'dismissed')
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;

            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'tracker_platform' AND key = OLD.platform
                  AND LOWER(OLD.status) != 'dismissed'
                  AND (OLD.platform != NEW.platform OR LOWER(NEW.status) = 'dismissed');
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'tracker_platform', NEW.platform, 1
                WHERE LOWER(NEW.status) != 'dismissed'
                  AND (OLD.platform != NEW.platform OR LOWER(OLD.status) = 'dismissed')
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;

            UPDATE dashboard_counters
                SET count = count
                    + (NEW.status = 'applied' AND COALESCE(NEW.submission_type, 'manual') != 'autonomous_browser')
                    - (OLD.status = 'applied' AND COALESCE(OLD.submission_type, 'manual') != 'autonomous_browser')
                WHERE bucket = 'funnel' AND key = 'manual_applied';

            {bump_version}

            UPDATE dashboard_app_state
                SET app_id = NEW.id,
                    status = NEW.status,
                    status_lc = LOWER(NEW.status),
                    platform = NEW.platform,
                    submission_type = COALESCE(NEW.submission_type, 'manual'),
                    company = NEW.company,
                    title = NEW.title,
                    url_rules = CASE WHEN job_url = NEW.job_url THEN url_rules ELSE 0 END,
                    job_url = NEW.job_url,
                    flags = {flags_das_new_status},
                    updated_at = NEW.updated_at,
                    created_at = NEW.created_at,
                    state_revision = state_revision + 1
                WHERE app_rowid = NEW.rowid;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_jobs_ai
        AFTER INSERT ON automation_jobs
        BEGIN
            INSERT INTO dashboard_counters(bucket, key, count) VALUES ('job_state', NEW.state, 1)
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            UPDATE dashboard_counters
                SET count = count + (NEW.is_cancelled = 0 AND NEW.state = 'ready')
                WHERE bucket = 'job_ready_runnable' AND key = 'count';
            INSERT OR IGNORE INTO dashboard_attempted_jobs(job_id)
                SELECT NEW.id WHERE COALESCE(NEW.attempt_count, 0) > 0;
            {bump_version}
            UPDATE dashboard_app_state
                SET latest_job_id = (
                        SELECT id FROM automation_jobs
                        WHERE app_id = NEW.app_id
                        ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
                    ),
                    latest_job_state_lc = (
                        SELECT LOWER(state) FROM automation_jobs
                        WHERE app_id = NEW.app_id
                        ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
                    )
                WHERE app_id = NEW.app_id;
            UPDATE dashboard_app_state
                SET flags = {flags_das_self},
                    state_revision = state_revision + 1
                WHERE app_id = NEW.app_id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_jobs_au
        AFTER UPDATE OF id, app_id, state, is_cancelled, created_at, lease_owner, checkpoint, attempt_count, error_message ON automation_jobs
        WHEN OLD.id IS NOT NEW.id
          OR OLD.app_id IS NOT NEW.app_id
          OR OLD.state IS NOT NEW.state
          OR OLD.is_cancelled IS NOT NEW.is_cancelled
          OR OLD.created_at IS NOT NEW.created_at
          OR OLD.lease_owner IS NOT NEW.lease_owner
          OR OLD.checkpoint IS NOT NEW.checkpoint
          OR OLD.attempt_count IS NOT NEW.attempt_count
          OR OLD.error_message IS NOT NEW.error_message
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'job_state' AND key = OLD.state AND OLD.state != NEW.state;
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'job_state', NEW.state, 1 WHERE OLD.state != NEW.state
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            UPDATE dashboard_counters
                SET count = count
                    + (NEW.is_cancelled = 0 AND NEW.state = 'ready')
                    - (OLD.is_cancelled = 0 AND OLD.state = 'ready')
                WHERE bucket = 'job_ready_runnable' AND key = 'count';
            INSERT OR IGNORE INTO dashboard_attempted_jobs(job_id)
                SELECT NEW.id WHERE COALESCE(NEW.attempt_count, 0) > 0;
            DELETE FROM dashboard_attempted_jobs
                WHERE job_id = NEW.id
                  AND COALESCE(NEW.attempt_count, 0) <= 0
                  AND NOT EXISTS (SELECT 1 FROM application_attempts WHERE job_id = NEW.id);
            {bump_version}
            UPDATE dashboard_app_state
                SET latest_job_id = (
                        SELECT id FROM automation_jobs
                        WHERE app_id = NEW.app_id
                        ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
                    ),
                    latest_job_state_lc = (
                        SELECT LOWER(state) FROM automation_jobs
                        WHERE app_id = NEW.app_id
                        ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
                    )
                WHERE app_id = NEW.app_id;
            UPDATE dashboard_app_state
                SET flags = {flags_das_self},
                    state_revision = state_revision + 1
                WHERE app_id = NEW.app_id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_jobs_ad
        AFTER DELETE ON automation_jobs
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'job_state' AND key = OLD.state;
            UPDATE dashboard_counters
                SET count = count - (OLD.is_cancelled = 0 AND OLD.state = 'ready')
                WHERE bucket = 'job_ready_runnable' AND key = 'count';
            DELETE FROM dashboard_attempted_jobs WHERE job_id = OLD.id;
            {bump_version}
            UPDATE dashboard_app_state
                SET latest_job_id = (
                        SELECT id FROM automation_jobs
                        WHERE app_id = OLD.app_id
                        ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
                    ),
                    latest_job_state_lc = (
                        SELECT LOWER(state) FROM automation_jobs
                        WHERE app_id = OLD.app_id
                        ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
                    )
                WHERE app_id = OLD.app_id;
            UPDATE dashboard_app_state
                SET flags = {flags_das_self},
                    state_revision = state_revision + 1
                WHERE app_id = OLD.app_id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_attempts_ad
        AFTER DELETE ON application_attempts
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'attempt_outcome' AND key = COALESCE(OLD.outcome, 'unknown');
            UPDATE dashboard_counters
                SET count = count - (OLD.outcome IS 'applied' AND OLD.confirmation_evidence IS NOT NULL AND OLD.confirmation_evidence != '')
                WHERE bucket = 'funnel' AND key = 'verified_autonomous';
            DELETE FROM dashboard_attempted_jobs
                WHERE job_id = OLD.job_id
                  AND NOT EXISTS (SELECT 1 FROM application_attempts WHERE job_id = OLD.job_id)
                  AND NOT EXISTS (SELECT 1 FROM automation_jobs WHERE id = OLD.job_id AND COALESCE(attempt_count, 0) > 0);
        END;"
    )
}

pub fn migration_10_dashboard_read_indexes_and_counters(conn: &Connection) -> Result<(), DbError> {
    // SQLite allows NULL in a TEXT primary key; the read tables cannot hold it.
    let null_ids: i64 = conn.query_row(
        "SELECT COUNT(*) FROM applications WHERE id IS NULL",
        [],
        |row| row.get(0),
    )?;
    if null_ids > 0 {
        return Err(DbError::Coordination(format!(
            "schema 10 was not applied: {null_ids} application row(s) have a NULL id. \
             Give each one a unique id first, for example: \
             UPDATE applications SET id = 'recovered-' || rowid WHERE id IS NULL;"
        )));
    }

    let mask_new = sql_char_mask_expr("NEW.company", "NEW.title", "NEW.job_url");
    let mask_a = sql_char_mask_expr("a.company", "a.title", "a.job_url");
    let flags_backfill = sql_flags_expr("LOWER(a.status)", "LOWER(j.state)");
    let flags_and_attempt_triggers = sql_flags_and_attempt_triggers();

    let bump_version = "UPDATE dashboard_counters
                SET count = CASE key WHEN 'apps_version' THEN count + 1 ELSE random() END
                WHERE bucket = 'meta';";

    let ddl = format!(
        "CREATE INDEX IF NOT EXISTS idx_apps_updated_created
            ON applications(updated_at DESC, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_apps_status_updated
            ON applications(status, updated_at DESC, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_apps_folder_name
            ON applications(folder_name);
        CREATE INDEX IF NOT EXISTS idx_jobs_app_created
            ON automation_jobs(app_id, created_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_jobs_updated
            ON automation_jobs(updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_jobs_state_updated
            ON automation_jobs(state, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_jobs_retry_wait_runnable
            ON automation_jobs(next_retry_at)
            WHERE is_cancelled = 0 AND state = 'retry_wait';
        CREATE INDEX IF NOT EXISTS idx_jobs_active_lease
            ON automation_jobs(lease_expires_at)
            WHERE is_cancelled = 0
              AND state IN ('claimed', 'navigating', 'filling', 'validating')
              AND lease_expires_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_attempts_app_created
            ON application_attempts(app_id, created_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_events_app_id_id
            ON automation_events(app_id, id DESC);
        CREATE INDEX IF NOT EXISTS idx_notifications_ack_id
            ON notifications(acknowledged, id DESC);

        CREATE TABLE IF NOT EXISTS dashboard_app_state (
            app_rowid INTEGER PRIMARY KEY,
            app_id TEXT UNIQUE NOT NULL,
            status TEXT NOT NULL,
            status_lc TEXT NOT NULL,
            platform TEXT NOT NULL,
            submission_type TEXT NOT NULL,
            company TEXT NOT NULL,
            title TEXT NOT NULL,
            job_url TEXT NOT NULL,
            latest_job_id TEXT,
            latest_job_state_lc TEXT,
            flags INTEGER NOT NULL DEFAULT 0,
            char_mask INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            -- `canonical_url` is valid only while `url_rules` names the current rules.
            -- SQL cannot compute it, so triggers reset `url_rules` and Rust fills both.
            url_rules INTEGER NOT NULL DEFAULT 0,
            canonical_url TEXT NOT NULL DEFAULT '',
            state_revision INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX IF NOT EXISTS idx_das_canonical_url
            ON dashboard_app_state(url_rules, canonical_url);
        CREATE INDEX IF NOT EXISTS idx_das_fts_unsafe
            ON dashboard_app_state(app_rowid)
            WHERE (char_mask & {FTS_UNSAFE_BIT}) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_all
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 1) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_queued
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 2) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_action
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 4) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_pending
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 8) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_applied
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 16) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_skipped
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 32) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_failed
            ON dashboard_app_state(updated_at DESC, created_at DESC)
            WHERE (flags & 64) != 0;
        CREATE INDEX IF NOT EXISTS idx_das_status_updated
            ON dashboard_app_state(status_lc, updated_at DESC, created_at DESC);

        CREATE TABLE IF NOT EXISTS dashboard_counters (
            bucket TEXT NOT NULL,
            key TEXT NOT NULL,
            count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (bucket, key)
        );
        CREATE TABLE IF NOT EXISTS dashboard_attempted_jobs (
            job_id TEXT PRIMARY KEY
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS apps_fts USING fts5(
            company,
            title,
            job_url,
            content='applications',
            content_rowid='rowid',
            tokenize='trigram case_sensitive 0'
        );

        DROP TRIGGER IF EXISTS trg_das_ai;
        DROP TRIGGER IF EXISTS trg_das_au;
        DROP TRIGGER IF EXISTS trg_das_ad;
        DROP TRIGGER IF EXISTS trg_attempted_ai;
        DROP TRIGGER IF EXISTS trg_attempted_ad;

        DELETE FROM dashboard_app_state;
        DELETE FROM dashboard_counters;
        DELETE FROM dashboard_attempted_jobs;

        INSERT INTO dashboard_counters(bucket, key, count) VALUES
            ('app_scope', 'all', 0),
            ('app_scope', 'queued', 0),
            ('app_scope', 'action_required', 0),
            ('app_scope', 'pending', 0),
            ('app_scope', 'applied', 0),
            ('app_scope', 'skipped', 0),
            ('app_scope', 'failed', 0),
            ('funnel', 'manual_applied', 0),
            ('funnel', 'verified_autonomous', 0),
            ('funnel', 'jobs_with_attempt', 0),
            ('job_ready_runnable', 'count', 0),
            ('notifications', 'total', 0),
            ('notifications', 'unread', 0),
            ('meta', 'apps_version', 1),
            ('meta', 'apps_nonce', random());

        INSERT INTO dashboard_app_state (
            app_rowid, app_id, status, status_lc, platform, submission_type,
            company, title, job_url,
            latest_job_id, latest_job_state_lc, flags, char_mask,
            updated_at, created_at
        )
        SELECT
            a.rowid,
            a.id,
            a.status,
            LOWER(a.status),
            a.platform,
            COALESCE(a.submission_type, 'manual'),
            a.company,
            a.title,
            a.job_url,
            j.id,
            LOWER(j.state),
            {flags_backfill},
            {mask_a},
            a.updated_at,
            a.created_at
        FROM applications a
        LEFT JOIN automation_jobs j
            ON j.id = (
                SELECT j2.id FROM automation_jobs j2
                WHERE j2.app_id = a.id
                ORDER BY {CURRENT_JOB_ORDER_SQL}
                LIMIT 1
            );

        INSERT OR REPLACE INTO dashboard_counters(bucket, key, count)
        SELECT 'app_status', status, COUNT(*) FROM applications GROUP BY status;

        INSERT OR REPLACE INTO dashboard_counters(bucket, key, count)
        SELECT 'app_platform', platform, COUNT(*) FROM applications GROUP BY platform;

        INSERT OR REPLACE INTO dashboard_counters(bucket, key, count)
        SELECT 'tracker_status', status, COUNT(*)
        FROM applications
        WHERE LOWER(status) != 'dismissed'
        GROUP BY status;

        INSERT OR REPLACE INTO dashboard_counters(bucket, key, count)
        SELECT 'tracker_platform', platform, COUNT(*)
        FROM applications
        WHERE LOWER(status) != 'dismissed'
        GROUP BY platform;

        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 1) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'all';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 2) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'queued';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 4) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'action_required';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 8) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'pending';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 16) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'applied';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 32) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'skipped';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 64) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'failed';

        INSERT OR REPLACE INTO dashboard_counters(bucket, key, count)
        SELECT 'job_state', state, COUNT(*) FROM automation_jobs GROUP BY state;

        UPDATE dashboard_counters SET count = (
            SELECT COUNT(*) FROM automation_jobs WHERE is_cancelled = 0 AND state = 'ready'
        ) WHERE bucket = 'job_ready_runnable' AND key = 'count';

        INSERT OR REPLACE INTO dashboard_counters(bucket, key, count)
        SELECT 'attempt_outcome', COALESCE(outcome, 'unknown'), COUNT(*)
        FROM application_attempts
        GROUP BY COALESCE(outcome, 'unknown');

        UPDATE dashboard_counters SET count = (
            SELECT COUNT(*) FROM applications
            WHERE status = 'applied' AND COALESCE(submission_type, 'manual') != 'autonomous_browser'
        ) WHERE bucket = 'funnel' AND key = 'manual_applied';

        UPDATE dashboard_counters SET count = (
            SELECT COUNT(*) FROM application_attempts
            WHERE outcome = 'applied' AND confirmation_evidence IS NOT NULL AND confirmation_evidence != ''
        ) WHERE bucket = 'funnel' AND key = 'verified_autonomous';

        INSERT OR IGNORE INTO dashboard_attempted_jobs(job_id)
        SELECT j.id FROM automation_jobs j
        WHERE COALESCE(j.attempt_count, 0) > 0
           OR EXISTS (SELECT 1 FROM application_attempts a WHERE a.job_id = j.id);

        UPDATE dashboard_counters SET count = (SELECT COUNT(*) FROM dashboard_attempted_jobs)
            WHERE bucket = 'funnel' AND key = 'jobs_with_attempt';

        UPDATE dashboard_counters SET count = (SELECT COUNT(*) FROM notifications)
            WHERE bucket = 'notifications' AND key = 'total';
        UPDATE dashboard_counters SET count = (SELECT COUNT(*) FROM notifications WHERE acknowledged = 0)
            WHERE bucket = 'notifications' AND key = 'unread';

        INSERT INTO apps_fts(apps_fts) VALUES('rebuild');

        CREATE TRIGGER IF NOT EXISTS trg_das_ai
        AFTER INSERT ON dashboard_app_state
        BEGIN
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 1) != 0) WHERE bucket = 'app_scope' AND key = 'all';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 2) != 0) WHERE bucket = 'app_scope' AND key = 'queued';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 4) != 0) WHERE bucket = 'app_scope' AND key = 'action_required';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 8) != 0) WHERE bucket = 'app_scope' AND key = 'pending';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 16) != 0) WHERE bucket = 'app_scope' AND key = 'applied';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 32) != 0) WHERE bucket = 'app_scope' AND key = 'skipped';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 64) != 0) WHERE bucket = 'app_scope' AND key = 'failed';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_das_au
        AFTER UPDATE OF flags ON dashboard_app_state
        WHEN NEW.flags != OLD.flags
        BEGIN
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 1) != 0) - ((OLD.flags & 1) != 0) WHERE bucket = 'app_scope' AND key = 'all';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 2) != 0) - ((OLD.flags & 2) != 0) WHERE bucket = 'app_scope' AND key = 'queued';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 4) != 0) - ((OLD.flags & 4) != 0) WHERE bucket = 'app_scope' AND key = 'action_required';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 8) != 0) - ((OLD.flags & 8) != 0) WHERE bucket = 'app_scope' AND key = 'pending';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 16) != 0) - ((OLD.flags & 16) != 0) WHERE bucket = 'app_scope' AND key = 'applied';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 32) != 0) - ((OLD.flags & 32) != 0) WHERE bucket = 'app_scope' AND key = 'skipped';
            UPDATE dashboard_counters SET count = count + ((NEW.flags & 64) != 0) - ((OLD.flags & 64) != 0) WHERE bucket = 'app_scope' AND key = 'failed';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_das_ad
        AFTER DELETE ON dashboard_app_state
        BEGIN
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 1) != 0) WHERE bucket = 'app_scope' AND key = 'all';
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 2) != 0) WHERE bucket = 'app_scope' AND key = 'queued';
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 4) != 0) WHERE bucket = 'app_scope' AND key = 'action_required';
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 8) != 0) WHERE bucket = 'app_scope' AND key = 'pending';
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 16) != 0) WHERE bucket = 'app_scope' AND key = 'applied';
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 32) != 0) WHERE bucket = 'app_scope' AND key = 'skipped';
            UPDATE dashboard_counters SET count = count - ((OLD.flags & 64) != 0) WHERE bucket = 'app_scope' AND key = 'failed';
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'app_status' AND key = OLD.status;
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'app_platform' AND key = OLD.platform;
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'tracker_status' AND key = OLD.status AND OLD.status_lc != 'dismissed';
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'tracker_platform' AND key = OLD.platform AND OLD.status_lc != 'dismissed';
            UPDATE dashboard_counters
                SET count = count - (OLD.status = 'applied' AND OLD.submission_type != 'autonomous_browser')
                WHERE bucket = 'funnel' AND key = 'manual_applied';
            INSERT INTO apps_fts(apps_fts, rowid, company, title, job_url)
                VALUES ('delete', OLD.app_rowid, OLD.company, OLD.title, OLD.job_url);
        END;

        {flags_and_attempt_triggers}

        CREATE TRIGGER IF NOT EXISTS trg_apps_au_fts
        AFTER UPDATE OF company, title, job_url ON applications
        WHEN OLD.company != NEW.company OR OLD.title != NEW.title OR OLD.job_url != NEW.job_url
        BEGIN
            INSERT INTO apps_fts(apps_fts, rowid, company, title, job_url)
                VALUES ('delete', OLD.rowid, OLD.company, OLD.title, OLD.job_url);
            INSERT INTO apps_fts(rowid, company, title, job_url)
                VALUES (NEW.rowid, NEW.company, NEW.title, NEW.job_url);
            UPDATE dashboard_app_state
                SET char_mask = {mask_new}
                WHERE app_rowid = NEW.rowid;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_apps_bd
        BEFORE DELETE ON applications
        BEGIN
            DELETE FROM application_attempts WHERE app_id = OLD.id;
            DELETE FROM automation_jobs WHERE app_id = OLD.id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_apps_ad
        AFTER DELETE ON applications
        BEGIN
            {bump_version}
            DELETE FROM dashboard_app_state WHERE app_rowid = OLD.rowid;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_jobs_bd
        BEFORE DELETE ON automation_jobs
        BEGIN
            DELETE FROM application_attempts WHERE job_id = OLD.id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_attempted_ai
        AFTER INSERT ON dashboard_attempted_jobs
        BEGIN
            UPDATE dashboard_counters SET count = count + 1
                WHERE bucket = 'funnel' AND key = 'jobs_with_attempt';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_attempted_ad
        AFTER DELETE ON dashboard_attempted_jobs
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'funnel' AND key = 'jobs_with_attempt';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_attempts_ai
        AFTER INSERT ON application_attempts
        BEGIN
            INSERT INTO dashboard_counters(bucket, key, count)
                VALUES ('attempt_outcome', COALESCE(NEW.outcome, 'unknown'), 1)
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            UPDATE dashboard_counters
                SET count = count + (NEW.outcome IS 'applied' AND NEW.confirmation_evidence IS NOT NULL AND NEW.confirmation_evidence != '')
                WHERE bucket = 'funnel' AND key = 'verified_autonomous';
            INSERT OR IGNORE INTO dashboard_attempted_jobs(job_id)
                SELECT id FROM automation_jobs WHERE id = NEW.job_id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_attempts_au
        AFTER UPDATE ON application_attempts
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'attempt_outcome'
                  AND key = COALESCE(OLD.outcome, 'unknown')
                  AND COALESCE(OLD.outcome, 'unknown') != COALESCE(NEW.outcome, 'unknown');
            INSERT INTO dashboard_counters(bucket, key, count)
                SELECT 'attempt_outcome', COALESCE(NEW.outcome, 'unknown'), 1
                WHERE COALESCE(OLD.outcome, 'unknown') != COALESCE(NEW.outcome, 'unknown')
                ON CONFLICT(bucket, key) DO UPDATE SET count = count + 1;
            UPDATE dashboard_counters
                SET count = count
                    + (NEW.outcome IS 'applied' AND NEW.confirmation_evidence IS NOT NULL AND NEW.confirmation_evidence != '')
                    - (OLD.outcome IS 'applied' AND OLD.confirmation_evidence IS NOT NULL AND OLD.confirmation_evidence != '')
                WHERE bucket = 'funnel' AND key = 'verified_autonomous';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_notifs_ai
        AFTER INSERT ON notifications
        BEGIN
            UPDATE dashboard_counters SET count = count + 1
                WHERE bucket = 'notifications' AND key = 'total';
            UPDATE dashboard_counters SET count = count + (NEW.acknowledged = 0)
                WHERE bucket = 'notifications' AND key = 'unread';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_notifs_au
        AFTER UPDATE OF acknowledged ON notifications
        WHEN OLD.acknowledged != NEW.acknowledged
        BEGIN
            UPDATE dashboard_counters
                SET count = count + (NEW.acknowledged = 0) - (OLD.acknowledged = 0)
                WHERE bucket = 'notifications' AND key = 'unread';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_notifs_ad
        AFTER DELETE ON notifications
        BEGIN
            UPDATE dashboard_counters SET count = count - 1
                WHERE bucket = 'notifications' AND key = 'total';
            UPDATE dashboard_counters SET count = count - (OLD.acknowledged = 0)
                WHERE bucket = 'notifications' AND key = 'unread';
        END;"
    );

    conn.execute_batch(&ddl)?;
    Ok(())
}

pub fn migration_11_fix_dashboard_flags_and_attempts(conn: &Connection) -> Result<(), DbError> {
    let triggers = sql_flags_and_attempt_triggers();
    let flags_das_self = sql_flags_expr("status_lc", "latest_job_state_lc");
    let ddl = format!(
        "{triggers}

        UPDATE dashboard_app_state
        SET latest_job_id = (
                SELECT id FROM automation_jobs
                WHERE app_id = dashboard_app_state.app_id
                ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
            ),
            latest_job_state_lc = (
                SELECT LOWER(state) FROM automation_jobs
                WHERE app_id = dashboard_app_state.app_id
                ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1
            );
        UPDATE dashboard_app_state SET flags = {flags_das_self};

        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 1) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'all';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 2) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'queued';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 4) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'action_required';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 8) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'pending';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 16) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'applied';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 32) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'skipped';
        UPDATE dashboard_counters SET count = (SELECT COALESCE(SUM((flags & 64) != 0), 0) FROM dashboard_app_state)
            WHERE bucket = 'app_scope' AND key = 'failed';

        DELETE FROM dashboard_attempted_jobs;
        INSERT OR IGNORE INTO dashboard_attempted_jobs(job_id)
        SELECT j.id FROM automation_jobs j
        WHERE COALESCE(j.attempt_count, 0) > 0
           OR EXISTS (SELECT 1 FROM application_attempts a WHERE a.job_id = j.id);
        UPDATE dashboard_counters SET count = (SELECT COUNT(*) FROM dashboard_attempted_jobs)
            WHERE bucket = 'funnel' AND key = 'jobs_with_attempt';"
    );
    conn.execute_batch(&ddl)?;
    Ok(())
}

/// Names one exact state of the application data. Every change draws a new random
/// `nonce`, so a restored or replaced database cannot repeat the version of another
/// state, even when `seq` is the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DataVersion {
    pub seq: i64,
    pub nonce: i64,
}

impl DataVersion {
    fn set(&mut self, key: &str, value: i64) {
        match key {
            "apps_version" => self.seq = value,
            "apps_nonce" => self.nonce = value,
            _ => {}
        }
    }
}

impl std::fmt::Display for DataVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{:016x}", self.seq, self.nonce)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApplicationFilterCounts {
    pub all: usize,
    pub queued: usize,
    pub action_required: usize,
    pub pending: usize,
    pub applied: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Clone)]
pub struct ApplicationListRow {
    pub app: ApplicationRecord,
    pub job_state: Option<String>,
    pub job_id: Option<String>,
    pub lease_owner: Option<String>,
    pub checkpoint: Option<String>,
    pub attempt_count: i64,
    pub error_message: Option<String>,
    pub attempt_status: Option<String>,
    pub state_revision: i64,
}

#[derive(Debug, Clone)]
pub struct ApplicationsPageQuery<'a> {
    pub scope: &'a str,
    pub status_filter: &'a str,
    pub search: &'a str,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct ApplicationsPageResult {
    pub items: Vec<ApplicationListRow>,
    pub total: usize,
    pub counts: ApplicationFilterCounts,
    pub apps_version: DataVersion,
}

#[derive(Debug, Clone, Default)]
pub struct FunnelDbSummary {
    pub job_states: HashMap<String, i64>,
    pub attempt_outcomes: HashMap<String, i64>,
    pub verified_autonomous: i64,
    pub manual_applied: i64,
    pub jobs_with_attempt: i64,
    pub runnable_jobs: i64,
}

#[derive(Debug, Clone)]
pub struct TrackerPageResult {
    pub apps: Vec<ApplicationRecord>,
    pub revisions: HashMap<String, i64>,
    pub failed_ids: HashSet<String>,
    pub total_db: usize,
    pub stats: TrackerStats,
    pub apps_version: DataVersion,
}

pub fn read_app_revision_on_conn(conn: &Connection, app_id: &str) -> Result<Option<i64>, DbError> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .prepare_cached("SELECT state_revision FROM dashboard_app_state WHERE app_id = ?1;")?
        .query_row(params![app_id], |r| r.get(0))
        .optional()?)
}

pub fn read_dashboard_stats_on_conn(conn: &Connection) -> Result<DashboardStats, DbError> {
    let mut stmt = conn.prepare(
        "SELECT bucket, key, count FROM dashboard_counters
         WHERE bucket IN ('app_status', 'app_platform', 'tracker_status', 'tracker_platform', 'app_scope')
           AND count > 0;",
    )?;
    let mut total = 0usize;
    let mut pending = 0usize;
    let mut applied = 0usize;
    let mut auto_filled = 0usize;
    let mut failed = 0usize;
    let mut validation_failed = 0usize;
    let mut skipped = 0usize;
    let mut platforms: HashMap<String, usize> = HashMap::new();
    let mut tracker = TrackerStats::default();

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?.max(0) as usize,
        ))
    })?;

    for row in rows {
        let (bucket, key, count) = row?;
        match bucket.as_str() {
            "app_status" => {
                total += count;
                match key.as_str() {
                    "pending" => pending += count,
                    "applied" => applied += count,
                    "auto_filled" => auto_filled += count,
                    "failed" | "failed_retryable" | "failed_permanent" => failed += count,
                    "validation_failed" => validation_failed += count,
                    "skipped" => skipped += count,
                    _ => {}
                }
            }
            "app_platform" => {
                platforms.insert(key, count);
            }
            "tracker_status" => {
                tracker.total_records += count;
                match key.as_str() {
                    "applied" => tracker.applied += count,
                    "auto_filled" => tracker.auto_filled += count,
                    "skipped" => tracker.skipped += count,
                    _ => {}
                }
            }
            "app_scope" if key == "failed" => {
                // Distinct non-dismissed failed applications (status or latest job state).
                tracker.failed = count;
            }
            "tracker_platform" => {
                tracker.platforms.insert(key, count);
            }
            _ => {}
        }
    }

    Ok(DashboardStats {
        total,
        pending: pending + auto_filled,
        applied,
        auto_filled,
        failed,
        validation_failed,
        skipped,
        platforms,
        tracker,
    })
}

pub fn read_job_state_counts_on_conn(conn: &Connection) -> Result<HashMap<String, i64>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT key, count FROM dashboard_counters WHERE bucket = 'job_state' AND count > 0;",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (k, v) = row?;
        out.insert(k, v);
    }
    Ok(out)
}

pub fn read_notification_counts_on_conn(conn: &Connection) -> Result<(i64, i64, i64), DbError> {
    let mut total = 0_i64;
    let mut unread = 0_i64;
    let mut stmt =
        conn.prepare("SELECT key, count FROM dashboard_counters WHERE bucket = 'notifications';")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (k, v) = row?;
        if k == "total" {
            total = v.max(0);
        } else if k == "unread" {
            unread = v.max(0);
        }
    }
    let max_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM notifications;",
        [],
        |row| row.get(0),
    )?;
    Ok((total, unread, max_id))
}

pub fn read_apps_version_on_conn(conn: &Connection) -> Result<DataVersion, DbError> {
    let mut version = DataVersion::default();
    let mut stmt =
        conn.prepare("SELECT key, count FROM dashboard_counters WHERE bucket = 'meta';")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        version.set(&row.get::<_, String>(0)?, row.get(1)?);
    }
    Ok(version)
}

pub fn read_funnel_db_summary_on_conn(
    conn: &Connection,
    is_paused_or_stopped: bool,
) -> Result<FunnelDbSummary, DbError> {
    let mut summary = FunnelDbSummary::default();
    let mut ready_runnable = 0_i64;
    let mut stmt = conn.prepare(
        "SELECT bucket, key, count FROM dashboard_counters
         WHERE bucket IN ('job_state', 'attempt_outcome', 'funnel', 'job_ready_runnable');",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (bucket, key, count) = row?;
        match bucket.as_str() {
            "job_state" if count > 0 => {
                summary.job_states.insert(key, count);
            }
            "attempt_outcome" if count > 0 => {
                summary.attempt_outcomes.insert(key, count);
            }
            "funnel" => match key.as_str() {
                "verified_autonomous" => summary.verified_autonomous = count.max(0),
                "manual_applied" => summary.manual_applied = count.max(0),
                "jobs_with_attempt" => summary.jobs_with_attempt = count.max(0),
                _ => {}
            },
            "job_ready_runnable" if key == "count" => {
                ready_runnable = count.max(0);
            }
            _ => {}
        }
    }

    if !is_paused_or_stopped {
        let retry_due: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automation_jobs
             WHERE is_cancelled = 0 AND state = 'retry_wait'
               AND (next_retry_at IS NULL OR next_retry_at <= datetime('now', 'localtime'));",
            [],
            |row| row.get(0),
        )?;
        let expired_leases: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automation_jobs
             WHERE is_cancelled = 0
               AND state IN ('claimed', 'navigating', 'filling', 'validating')
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at <= datetime('now', 'localtime');",
            [],
            |row| row.get(0),
        )?;
        summary.runnable_jobs = ready_runnable + retry_due + expired_leases;
    }

    Ok(summary)
}

fn read_scope_counts_and_total(
    conn: &Connection,
) -> Result<(ApplicationFilterCounts, usize, DataVersion), DbError> {
    let mut counts = ApplicationFilterCounts::default();
    let mut total_all_rows = 0usize;
    let mut apps_version = DataVersion::default();
    let mut stmt = conn.prepare(
        "SELECT bucket, key, count FROM dashboard_counters
         WHERE bucket IN ('app_scope', 'app_status', 'meta');",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (bucket, key, count) = row?;
        match bucket.as_str() {
            "app_scope" => {
                let c = count.max(0) as usize;
                match key.as_str() {
                    "all" => counts.all = c,
                    "queued" => counts.queued = c,
                    "action_required" => counts.action_required = c,
                    "pending" => counts.pending = c,
                    "applied" => counts.applied = c,
                    "skipped" => counts.skipped = c,
                    "failed" => counts.failed = c,
                    _ => {}
                }
            }
            "app_status" => {
                total_all_rows += count.max(0) as usize;
            }
            "meta" => apps_version.set(&key, count),
            _ => {}
        }
    }
    Ok((counts, total_all_rows, apps_version))
}

fn scope_flag_predicate(scope: &str) -> Option<&'static str> {
    match scope {
        "queue" | "queued" => Some("(das.flags & 2) != 0"),
        "action_required" => Some("(das.flags & 4) != 0"),
        "pending" => Some("(das.flags & 8) != 0"),
        "applied" => Some("(das.flags & 16) != 0"),
        "skipped" => Some("(das.flags & 32) != 0"),
        "failed" => Some("(das.flags & 64) != 0"),
        "all" => Some("(das.flags & 1) != 0"),
        "legacy_inventory" => Some("1 = 1"),
        _ => None,
    }
}

fn scope_flag_predicate_unqualified(scope: &str) -> Option<&'static str> {
    match scope {
        "queue" | "queued" => Some("(flags & 2) != 0"),
        "action_required" => Some("(flags & 4) != 0"),
        "pending" => Some("(flags & 8) != 0"),
        "applied" => Some("(flags & 16) != 0"),
        "skipped" => Some("(flags & 32) != 0"),
        "failed" => Some("(flags & 64) != 0"),
        "all" => Some("(flags & 1) != 0"),
        "legacy_inventory" => Some("1 = 1"),
        _ => None,
    }
}

fn scope_count(scope: &str, counts: &ApplicationFilterCounts, total_all_rows: usize) -> usize {
    match scope {
        "queue" | "queued" => counts.queued,
        "action_required" => counts.action_required,
        "pending" => counts.pending,
        "applied" => counts.applied,
        "skipped" => counts.skipped,
        "failed" => counts.failed,
        "all" => counts.all,
        "legacy_inventory" => total_all_rows,
        _ => 0,
    }
}

/// SQLite reads a negative OFFSET as 0, so a huge offset must not wrap.
fn sql_offset(offset: usize) -> i64 {
    i64::try_from(offset).unwrap_or(i64::MAX)
}

fn fetch_rows_by_rowids(
    conn: &Connection,
    rowids: &[i64],
) -> Result<Vec<ApplicationListRow>, DbError> {
    if rowids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = std::iter::repeat_n("?", rowids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT
            a.rowid, a.id, a.company, a.title, a.job_url, a.platform, a.status,
            a.submission_type, a.folder_name, a.cv_filename, a.has_cover_letter,
            a.proof_screenshot, a.notes, COALESCE(a.has_artifacts, 1), a.created_at, a.updated_at,
            j.state, j.id, j.lease_owner, j.checkpoint, COALESCE(j.attempt_count, 0), j.error_message,
            (SELECT att.outcome FROM application_attempts att
             WHERE att.app_id = a.id
             ORDER BY att.created_at DESC, att.id DESC LIMIT 1),
            das.state_revision
         FROM applications a
         JOIN dashboard_app_state das ON das.app_rowid = a.rowid
         LEFT JOIN automation_jobs j ON j.id = das.latest_job_id
         WHERE a.rowid IN ({placeholders});"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut by_rowid: HashMap<i64, ApplicationListRow> = HashMap::with_capacity(rowids.len());
    let rows = stmt.query_map(params_from_iter(rowids.iter().copied()), |row| {
        let rowid: i64 = row.get(0)?;
        Ok((
            rowid,
            ApplicationListRow {
                app: ApplicationRecord {
                    id: row.get(1)?,
                    company: row.get(2)?,
                    title: row.get(3)?,
                    job_url: row.get(4)?,
                    platform: row.get(5)?,
                    status: row.get(6)?,
                    submission_type: row.get(7)?,
                    folder_name: row.get(8)?,
                    cv_filename: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    has_cover_letter: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                    proof_screenshot: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
                    notes: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
                    has_artifacts: row.get::<_, i64>(13)? != 0,
                    created_at: row.get(14)?,
                    updated_at: row.get(15)?,
                },
                job_state: row.get(16)?,
                job_id: row.get(17)?,
                lease_owner: row.get(18)?,
                checkpoint: row.get(19)?,
                attempt_count: row.get(20)?,
                error_message: row.get(21)?,
                attempt_status: row.get(22)?,
                state_revision: row.get(23)?,
            },
        ))
    })?;
    for row in rows {
        let (rowid, item) = row?;
        by_rowid.insert(rowid, item);
    }
    let mut ordered = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(item) = by_rowid.remove(rowid) {
            ordered.push(item);
        }
    }
    Ok(ordered)
}

fn app_matches_search(company: &str, title: &str, job_url: &str, search_lc: &str) -> bool {
    company.to_lowercase().contains(search_lc)
        || title.to_lowercase().contains(search_lc)
        || job_url.to_lowercase().contains(search_lc)
}

/// Runs a `(rowid, company, title, job_url)` query and keeps the real matches.
fn matching_rowids(
    conn: &Connection,
    sql: &str,
    bind: Vec<SqlValue>,
    search_lc: &str,
) -> Result<Vec<i64>, DbError> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(bind))?;
    let mut matched = Vec::new();
    while let Some(row) = rows.next()? {
        if app_matches_search(
            &row.get::<_, String>(1)?,
            &row.get::<_, String>(2)?,
            &row.get::<_, String>(3)?,
            search_lc,
        ) {
            matched.push(row.get(0)?);
        }
    }
    Ok(matched)
}

/// FTS5 trigram case folding is older than Rust's: above this range, and for
/// U+019B, it can miss a match, so those searches take the exact scan.
fn fts_can_prefilter(search_lc: &str) -> bool {
    search_lc.chars().count() >= 3
        && search_lc
            .chars()
            .all(|c| c != '\0' && c < '\u{250}' && c != '\u{19b}')
}

fn escape_fts_phrase(search_lc: &str) -> String {
    format!("\"{}\"", search_lc.replace('"', "\"\""))
}

struct ReadSnapshot<'a> {
    conn: &'a Connection,
}

impl<'a> ReadSnapshot<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, DbError> {
        conn.execute_batch("SAVEPOINT dashboard_read_snapshot;")?;
        Ok(Self { conn })
    }
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        let _ = self
            .conn
            .execute_batch("RELEASE SAVEPOINT dashboard_read_snapshot;");
    }
}

pub fn query_applications_page_on_conn<F>(
    conn: &Connection,
    query: &ApplicationsPageQuery<'_>,
    mut get_or_compute_search_total: F,
) -> Result<ApplicationsPageResult, DbError>
where
    F: FnMut(DataVersion, &mut dyn FnMut() -> Result<usize, DbError>) -> Result<usize, DbError>,
{
    let _snapshot = ReadSnapshot::begin(conn)?;
    let (counts, total_all_rows, apps_version) = read_scope_counts_and_total(conn)?;
    let Some(scope_pred) = scope_flag_predicate(query.scope) else {
        return Ok(ApplicationsPageResult {
            items: Vec::new(),
            total: 0,
            counts,
            apps_version,
        });
    };
    let scope_pred_unq = scope_flag_predicate_unqualified(query.scope).unwrap();
    let status_lc = query.status_filter.trim().to_lowercase();
    let search_lc = query.search.trim().to_lowercase();

    // Case 1: no search query -> direct partial-index scan.
    if search_lc.is_empty() {
        let (total, rowids) = if status_lc.is_empty() {
            let total = scope_count(query.scope, &counts, total_all_rows);
            let sql = format!(
                "SELECT app_rowid FROM dashboard_app_state
                 WHERE {scope_pred_unq}
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT ?1 OFFSET ?2;"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rowids = stmt
                .query_map(params![query.limit as i64, sql_offset(query.offset)], |r| {
                    r.get::<_, i64>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (total, rowids)
        } else {
            let count_sql = format!(
                "SELECT COUNT(*) FROM dashboard_app_state
                 WHERE status_lc = ?1 AND {scope_pred_unq};"
            );
            let total =
                conn.query_row(&count_sql, params![&status_lc], |r| r.get::<_, i64>(0))? as usize;
            let sql = format!(
                "SELECT app_rowid FROM dashboard_app_state
                 WHERE status_lc = ?1 AND {scope_pred_unq}
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT ?2 OFFSET ?3;"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rowids = stmt
                .query_map(
                    params![&status_lc, query.limit as i64, sql_offset(query.offset)],
                    |r| r.get::<_, i64>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            (total, rowids)
        };
        let items = fetch_rows_by_rowids(conn, &rowids)?;
        return Ok(ApplicationsPageResult {
            items,
            total,
            counts,
            apps_version,
        });
    }

    let status_clause = if status_lc.is_empty() {
        ""
    } else {
        " AND das.status_lc = ?2"
    };
    let status_clause_unq = if status_lc.is_empty() {
        ""
    } else {
        " AND status_lc = ?2"
    };

    // Case 2: 3+ chars -> FTS5 trigram index as a pre-filter; `app_matches_search`
    // decides both rows and totals.
    // shortcut: the exact scan below reads every row, index non-Latin text if it is common.
    if fts_can_prefilter(&search_lc) {
        let fts_query = escape_fts_phrase(&search_lc);
        let mask_filter = char_mask_for_str(&search_lc)
            .map(|mask| format!(" AND (das.char_mask & {mask}) = {mask}"))
            .unwrap_or_default();
        let unsafe_rows = format!(
            "dashboard_app_state das INDEXED BY idx_das_fts_unsafe
             WHERE (das.char_mask & {FTS_UNSAFE_BIT}) != 0{mask_filter}"
        );
        let probe_rowids: Vec<i64> = {
            let mut stmt = conn.prepare(&format!(
                "SELECT das.app_rowid FROM {unsafe_rows}
                 UNION ALL
                 SELECT rowid FROM apps_fts WHERE apps_fts MATCH ?1
                 LIMIT 501;"
            ))?;
            let rows = stmt
                .query_map(params![&fts_query], |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        if probe_rowids.is_empty() {
            return Ok(ApplicationsPageResult {
                items: Vec::new(),
                total: 0,
                counts,
                apps_version,
            });
        }

        // Selective search (<= 500 matches): filter and sort directly from those rowids.
        if probe_rowids.len() <= 500 {
            let placeholders = std::iter::repeat_n("?", probe_rowids.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut sql = format!(
                "SELECT das.app_rowid, a.company, a.title, a.job_url
                 FROM dashboard_app_state das
                 JOIN applications a ON a.rowid = das.app_rowid
                 WHERE das.app_rowid IN ({placeholders}) AND {scope_pred}"
            );
            let mut bind: Vec<SqlValue> = probe_rowids
                .iter()
                .copied()
                .map(SqlValue::Integer)
                .collect();
            if !status_lc.is_empty() {
                sql.push_str(" AND das.status_lc = ?");
                bind.push(SqlValue::Text(status_lc.clone()));
            }
            sql.push_str(" ORDER BY das.updated_at DESC, das.created_at DESC;");
            let matched = matching_rowids(conn, &sql, bind, &search_lc)?;
            let total = matched.len();
            let page_rowids: Vec<i64> = matched
                .into_iter()
                .skip(query.offset)
                .take(query.limit)
                .collect();
            let items = fetch_rows_by_rowids(conn, &page_rowids)?;
            return Ok(ApplicationsPageResult {
                items,
                total,
                counts,
                apps_version,
            });
        }

        // Broad search (> 500 matches): stream in index order for the page, and use FTS5 count (cached by apps_version).
        let needed = query.offset.saturating_add(query.limit);
        let mut page_rowids = Vec::with_capacity(query.limit);
        let status_clause_scan = if status_lc.is_empty() {
            ""
        } else {
            " AND das.status_lc = ?1"
        };
        let scan_sql = format!(
            "SELECT das.app_rowid, a.company, a.title, a.job_url
             FROM dashboard_app_state das
             JOIN applications a ON a.rowid = das.app_rowid
             WHERE {scope_pred}{status_clause_scan}{mask_filter}
             ORDER BY das.updated_at DESC, das.created_at DESC;"
        );
        let mut scan_stmt = conn.prepare(&scan_sql)?;
        let mut scan_rows = if status_lc.is_empty() {
            scan_stmt.query([])?
        } else {
            scan_stmt.query(params![&status_lc])?
        };
        let mut matched_seen = 0usize;
        while let Some(row) = scan_rows.next()? {
            let company: String = row.get(1)?;
            let title: String = row.get(2)?;
            let job_url: String = row.get(3)?;
            if app_matches_search(&company, &title, &job_url, &search_lc) {
                if matched_seen >= query.offset {
                    page_rowids.push(row.get::<_, i64>(0)?);
                    if page_rowids.len() >= query.limit {
                        break;
                    }
                }
                matched_seen += 1;
                if matched_seen >= needed && page_rowids.len() >= query.limit {
                    break;
                }
            }
        }
        drop(scan_rows);
        drop(scan_stmt);

        let total = get_or_compute_search_total(apps_version, &mut || {
            let count_sql = format!(
                "SELECT das.app_rowid, a.company, a.title, a.job_url
                 FROM apps_fts
                 JOIN dashboard_app_state das ON das.app_rowid = apps_fts.rowid
                 JOIN applications a ON a.rowid = das.app_rowid
                 WHERE apps_fts MATCH ?1 AND (das.char_mask & {FTS_UNSAFE_BIT}) = 0
                   AND {scope_pred}{status_clause}
                 UNION ALL
                 SELECT das.app_rowid, das.company, das.title, das.job_url
                 FROM {unsafe_rows} AND {scope_pred}{status_clause};"
            );
            let mut bind = vec![SqlValue::Text(fts_query.clone())];
            if !status_lc.is_empty() {
                bind.push(SqlValue::Text(status_lc.clone()));
            }
            Ok(matching_rowids(conn, &count_sql, bind, &search_lc)?.len())
        })?;
        let items = fetch_rows_by_rowids(conn, &page_rowids)?;
        return Ok(ApplicationsPageResult {
            items,
            total,
            counts,
            apps_version,
        });
    }

    // Case 3: 1-char ASCII search in char_mask -> exact bitmask filter!
    if search_lc.chars().count() == 1 {
        if let Some(bit) = char_mask_for_str(&search_lc) {
            let sql = format!(
                "SELECT app_rowid FROM dashboard_app_state
                 WHERE {scope_pred_unq}{status_clause_unq} AND (char_mask & ?1) != 0
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT ?3 OFFSET ?4;"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rowids = if status_lc.is_empty() {
                let sql_no_status = format!(
                    "SELECT app_rowid FROM dashboard_app_state
                     WHERE {scope_pred_unq} AND (char_mask & ?1) != 0
                     ORDER BY updated_at DESC, created_at DESC
                     LIMIT ?2 OFFSET ?3;"
                );
                let mut s = conn.prepare(&sql_no_status)?;
                let rows = s
                    .query_map(
                        params![bit, query.limit as i64, sql_offset(query.offset)],
                        |r| r.get::<_, i64>(0),
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            } else {
                let rows = stmt
                    .query_map(
                        params![
                            bit,
                            &status_lc,
                            query.limit as i64,
                            sql_offset(query.offset)
                        ],
                        |r| r.get::<_, i64>(0),
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };

            let total = get_or_compute_search_total(apps_version, &mut || {
                let n: i64 = if status_lc.is_empty() {
                    let count_sql = format!(
                        "SELECT COUNT(*) FROM dashboard_app_state
                         WHERE {scope_pred_unq} AND (char_mask & ?1) != 0;"
                    );
                    conn.query_row(&count_sql, params![bit], |r| r.get(0))?
                } else {
                    let count_sql = format!(
                        "SELECT COUNT(*) FROM dashboard_app_state
                         WHERE {scope_pred_unq} AND status_lc = ?2 AND (char_mask & ?1) != 0;"
                    );
                    conn.query_row(&count_sql, params![bit, &status_lc], |r| r.get(0))?
                };
                Ok(n as usize)
            })?;
            let items = fetch_rows_by_rowids(conn, &rowids)?;
            return Ok(ApplicationsPageResult {
                items,
                total,
                counts,
                apps_version,
            });
        }
    }

    // Case 4: 2-char search or non-ASCII 1-char search -> pre-filter with char_mask when available, verify substring.
    let mask_clause = char_mask_for_str(&search_lc)
        .map(|mask| format!(" AND (das.char_mask & {mask}) = {mask}"))
        .unwrap_or_default();
    let status_clause_fallback = if status_lc.is_empty() {
        ""
    } else {
        " AND das.status_lc = ?1"
    };
    let sql = format!(
        "SELECT das.app_rowid, a.company, a.title, a.job_url
         FROM dashboard_app_state das
         JOIN applications a ON a.rowid = das.app_rowid
         WHERE {scope_pred}{status_clause_fallback}{mask_clause}
         ORDER BY das.updated_at DESC, das.created_at DESC;"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = if status_lc.is_empty() {
        stmt.query([])?
    } else {
        stmt.query(params![&status_lc])?
    };
    let mut total = 0usize;
    let mut page_rowids = Vec::with_capacity(query.limit);
    while let Some(row) = rows.next()? {
        let company: String = row.get(1)?;
        let title: String = row.get(2)?;
        let job_url: String = row.get(3)?;
        if app_matches_search(&company, &title, &job_url, &search_lc) {
            if total >= query.offset && page_rowids.len() < query.limit {
                page_rowids.push(row.get::<_, i64>(0)?);
            }
            total += 1;
        }
    }
    drop(rows);
    drop(stmt);
    let items = fetch_rows_by_rowids(conn, &page_rowids)?;
    Ok(ApplicationsPageResult {
        items,
        total,
        counts,
        apps_version,
    })
}

pub fn query_tracker_page_on_conn(
    conn: &Connection,
    status_filter: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<TrackerPageResult, DbError> {
    let _snapshot = ReadSnapshot::begin(conn)?;
    let dashboard_stats = read_dashboard_stats_on_conn(conn)?;
    let apps_version = read_apps_version_on_conn(conn)?;
    let status_trimmed = status_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let (total_db, rowids) = if let Some(ref status_lc) = status_trimmed {
        if status_lc == "dismissed" {
            (0usize, Vec::new())
        } else {
            let total_db: usize = conn
                .query_row(
                    "SELECT COALESCE(SUM(count), 0) FROM dashboard_counters
                 WHERE bucket = 'tracker_status' AND LOWER(key) = ?1;",
                    params![status_lc],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize;
            let mut stmt = conn.prepare(
                "SELECT app_rowid FROM dashboard_app_state
                 WHERE status_lc = ?1
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT ?2 OFFSET ?3;",
            )?;
            let rowids = stmt
                .query_map(params![status_lc, limit as i64, sql_offset(offset)], |r| {
                    r.get::<_, i64>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (total_db, rowids)
        }
    } else {
        let total_db = dashboard_stats.tracker.total_records;
        let mut stmt = conn.prepare(
            "SELECT app_rowid FROM dashboard_app_state
             WHERE (flags & 1) != 0
             ORDER BY updated_at DESC, created_at DESC
             LIMIT ?1 OFFSET ?2;",
        )?;
        let rowids = stmt
            .query_map(params![limit as i64, sql_offset(offset)], |r| {
                r.get::<_, i64>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        (total_db, rowids)
    };

    let mut revisions = HashMap::with_capacity(rowids.len());
    let mut failed_ids = HashSet::new();
    let apps = if rowids.is_empty() {
        Vec::new()
    } else {
        let placeholders = std::iter::repeat_n("?", rowids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT a.rowid, a.id, a.company, a.title, a.job_url, a.platform, a.status, a.submission_type,
                    a.folder_name, a.cv_filename, a.has_cover_letter, a.proof_screenshot, a.notes,
                    COALESCE(a.has_artifacts, 1), a.created_at, a.updated_at, das.state_revision, das.flags
             FROM applications a
             JOIN dashboard_app_state das ON das.app_rowid = a.rowid
             WHERE a.rowid IN ({placeholders});"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut by_rowid = HashMap::with_capacity(rowids.len());
        let rows = stmt.query_map(params_from_iter(rowids.iter().copied()), |row| {
            let rowid: i64 = row.get(0)?;
            let rev: i64 = row.get(16)?;
            Ok((
                rowid,
                rev,
                row.get::<_, i64>(17)? & FLAG_FAILED != 0,
                ApplicationRecord {
                    id: row.get(1)?,
                    company: row.get(2)?,
                    title: row.get(3)?,
                    job_url: row.get(4)?,
                    platform: row.get(5)?,
                    status: row.get(6)?,
                    submission_type: row.get(7)?,
                    folder_name: row.get(8)?,
                    cv_filename: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    has_cover_letter: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                    proof_screenshot: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
                    notes: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
                    has_artifacts: row.get::<_, i64>(13)? != 0,
                    created_at: row.get(14)?,
                    updated_at: row.get(15)?,
                },
            ))
        })?;
        for row in rows {
            let (rowid, rev, failed, rec) = row?;
            if failed {
                failed_ids.insert(rec.id.clone());
            }
            revisions.insert(rec.id.clone(), rev);
            by_rowid.insert(rowid, rec);
        }
        rowids
            .iter()
            .filter_map(|rowid| by_rowid.remove(rowid))
            .collect()
    };

    Ok(TrackerPageResult {
        apps,
        revisions,
        failed_ids,
        total_db,
        stats: dashboard_stats.tracker,
        apps_version,
    })
}

const STALE_CANONICAL_URLS: &str = "SELECT app_rowid, job_url FROM dashboard_app_state
     WHERE url_rules < ?1 OR url_rules > ?1 LIMIT 500;";

/// Tells whether `refresh_canonical_urls` has work to do.
pub fn canonical_urls_are_stale_on_conn(conn: &Connection) -> Result<bool, DbError> {
    Ok(conn
        .prepare_cached(STALE_CANONICAL_URLS)?
        .exists(params![canonical_url_rules()])?)
}

/// Stores the canonical URL of every new or changed row. It is only a speed-up, and it
/// waits for other writers, so do not run it in a read request. It leaves gaps between
/// its short transactions so that other writers get the lock.
pub fn refresh_canonical_urls(custom_path: Option<&Path>) -> Result<(), DbError> {
    let mut conn = get_connection(custom_path)?;
    let rules = canonical_url_rules();
    while canonical_urls_are_stale_on_conn(&conn)? {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale = tx
            .prepare_cached(STALE_CANONICAL_URLS)?
            .query_map(params![rules], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (rowid, job_url) in stale {
            tx.prepare_cached(
                "UPDATE dashboard_app_state SET url_rules = ?1, canonical_url = ?2
                 WHERE app_rowid = ?3;",
            )?
            .execute(params![rules, canonicalize_url(&job_url), rowid])?;
        }
        tx.commit()?;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

pub fn get_dashboard_stats_fast(custom_path: Option<&Path>) -> Result<DashboardStats, DbError> {
    init_db(custom_path)?;
    let conn = get_connection(custom_path)?;
    read_dashboard_stats_on_conn(&conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        delete_application, update_application_status, upsert_application,
        validate_supported_schema,
    };
    use crate::queue::{
        ack_notification, claim_next_job, enqueue_job, enqueue_notification, heartbeat_job,
        record_event, set_runtime_pause, transition_job_state,
    };
    use crate::utils::now_local_str;

    fn sample_app(
        id: &str,
        company: &str,
        title: &str,
        status: &str,
        platform: &str,
    ) -> ApplicationRecord {
        let now = now_local_str();
        ApplicationRecord {
            id: id.into(),
            company: company.into(),
            title: title.into(),
            job_url: format!("https://jobs.example.test/{id}"),
            platform: platform.into(),
            status: status.into(),
            submission_type: "manual".into(),
            folder_name: id.into(),
            cv_filename: "cv.pdf".into(),
            has_cover_letter: true,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    #[test]
    fn counters_and_search_stay_exact_across_mutations_and_cascade_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("dash.db");
        init_db(Some(&db_path)).unwrap();
        validate_supported_schema(&db_path).unwrap();

        upsert_application(
            &sample_app(
                "a1",
                "Șoim Atlas Soluții 42",
                "Senior Engineer",
                "pending",
                "LinkedIn",
            ),
            Some(&db_path),
        )
        .unwrap();
        upsert_application(
            &sample_app("a2", "Nova Cloud", "Staff DevOps", "applied", "Indeed"),
            Some(&db_path),
        )
        .unwrap();
        upsert_application(
            &sample_app(
                "a3",
                "Delta Works",
                "Lead Engineer",
                "dismissed",
                "LinkedIn",
            ),
            Some(&db_path),
        )
        .unwrap();

        let job1 = enqueue_job("a1", "generic", 0, Some(&db_path)).unwrap();
        record_event(
            Some(&job1),
            Some("a1"),
            "state_changed",
            "INFO",
            "queued",
            "queued",
            None,
            Some(&db_path),
        )
        .unwrap();
        let notif1 = enqueue_notification(
            "info",
            "t",
            "m",
            "normal",
            "info",
            Some(&job1),
            Some("a1"),
            None,
            None,
            Some(&db_path),
        )
        .unwrap();

        {
            let conn = get_connection(Some(&db_path)).unwrap();
            let stats = read_dashboard_stats_on_conn(&conn).unwrap();
            assert_eq!(stats.total, 3);
            assert_eq!(stats.pending, 1);
            assert_eq!(stats.applied, 1);
            assert_eq!(stats.tracker.total_records, 2);
            assert_eq!(stats.tracker.applied, 1);
            assert_eq!(stats.platforms.get("LinkedIn"), Some(&2));
            assert_eq!(stats.tracker.platforms.get("LinkedIn"), Some(&1));

            let funnel = read_funnel_db_summary_on_conn(&conn, false).unwrap();
            assert_eq!(funnel.manual_applied, 1);
            assert_eq!(funnel.jobs_with_attempt, 0);
            assert_eq!(funnel.runnable_jobs, 1);
            assert_eq!(funnel.job_states.get("ready"), Some(&1));

            conn.execute(
                "UPDATE automation_jobs SET attempt_count = 1 WHERE id = ?1;",
                [&job1],
            )
            .unwrap();
            let funnel = read_funnel_db_summary_on_conn(&conn, false).unwrap();
            assert_eq!(funnel.jobs_with_attempt, 1);

            let (ntot, nunread, _) = read_notification_counts_on_conn(&conn).unwrap();
            assert_eq!((ntot, nunread), (1, 1));

            // Unicode phrase search
            let unicode = query_applications_page_on_conn(
                &conn,
                &ApplicationsPageQuery {
                    scope: "all",
                    status_filter: "",
                    search: "șoim atlas soluții 42",
                    limit: 20,
                    offset: 0,
                },
                |_, f| f(),
            )
            .unwrap();
            assert_eq!(unicode.total, 1);
            assert_eq!(unicode.items[0].app.id, "a1");
            assert_eq!(unicode.counts.all, 2);
            assert_eq!(unicode.counts.queued, 1);

            // 1-char ASCII search
            let one_char = query_applications_page_on_conn(
                &conn,
                &ApplicationsPageQuery {
                    scope: "all",
                    status_filter: "",
                    search: "a",
                    limit: 20,
                    offset: 0,
                },
                |_, f| f(),
            )
            .unwrap();
            assert_eq!(one_char.total, 2);

            // Non-matching search with FTS5 operators should not error
            let none = query_applications_page_on_conn(
                &conn,
                &ApplicationsPageQuery {
                    scope: "all",
                    status_filter: "",
                    search: "zzzzzz OR \"quoted\"",
                    limit: 20,
                    offset: 0,
                },
                |_, f| f(),
            )
            .unwrap();
            assert_eq!(none.total, 0);
        }

        // Update status and ack notification, then cascade-delete a1
        update_application_status(
            "a1",
            "applied",
            Some("autonomous_browser"),
            None,
            None,
            Some(&db_path),
        )
        .unwrap();
        ack_notification(&notif1, Some(&db_path)).unwrap();
        delete_application("a1", Some(&db_path)).unwrap();

        {
            let conn = get_connection(Some(&db_path)).unwrap();
            let stats = read_dashboard_stats_on_conn(&conn).unwrap();
            assert_eq!(stats.total, 2);
            assert_eq!(stats.pending, 0);
            assert_eq!(stats.applied, 1);
            assert_eq!(stats.tracker.total_records, 1);

            let funnel = read_funnel_db_summary_on_conn(&conn, false).unwrap();
            assert_eq!(funnel.manual_applied, 1);
            assert_eq!(funnel.jobs_with_attempt, 0);
            assert_eq!(funnel.runnable_jobs, 0);
            assert!(funnel.job_states.is_empty());

            let (ntot, nunread, _) = read_notification_counts_on_conn(&conn).unwrap();
            assert_eq!((ntot, nunread), (1, 0));
        }
    }

    #[test]
    fn search_rows_and_totals_follow_rust_lowercase_matching() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("search.db");
        init_db(Some(&db_path)).unwrap();
        for (id, title) in [
            ("u1", "\u{212a} Lab"),
            ("u2", "\u{17f}enior"),
            ("u3", "\u{13a0}\u{13a0}\u{13a0}"),
        ] {
            let app = sample_app(id, "Nova", title, "pending", "Generic");
            upsert_application(&app, Some(&db_path)).unwrap();
        }
        let conn = get_connection(Some(&db_path)).unwrap();
        for (search, expected) in [
            ("k", 1),
            ("k l", 1),
            ("senior", 0),
            ("\u{ab70}\u{ab70}\u{ab70}", 1),
        ] {
            let page = query_applications_page_on_conn(
                &conn,
                &ApplicationsPageQuery {
                    scope: "all",
                    status_filter: "",
                    search,
                    limit: 20,
                    offset: 0,
                },
                |_, f| f(),
            )
            .unwrap();
            assert_eq!(
                (page.total, page.items.len()),
                (expected, expected),
                "{search:?}"
            );
        }
    }

    #[test]
    fn fts_prefilter_finds_every_case_variant_it_accepts() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE f USING fts5(t, tokenize='trigram case_sensitive 0');",
        )
        .unwrap();
        for upper in (0u32..0x11_0000).filter_map(char::from_u32) {
            let lower: String = upper.to_lowercase().collect();
            let search = format!("x{lower}z");
            if lower == upper.to_string() || !fts_can_prefilter(&search) {
                continue;
            }
            conn.execute("DELETE FROM f", []).unwrap();
            conn.execute("INSERT INTO f(t) VALUES (?1)", [format!("x{upper}z")])
                .unwrap();
            let found: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM f WHERE f MATCH ?1",
                    [escape_fts_phrase(&search)],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "U+{:04X}", u32::from(upper));
        }
    }

    #[test]
    fn pages_accept_a_null_cover_letter_flag() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("null.db");
        init_db(Some(&db_path)).unwrap();
        let app = sample_app("a1", "Nova", "Engineer", "pending", "Generic");
        upsert_application(&app, Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        conn.execute("UPDATE applications SET has_cover_letter = NULL", [])
            .unwrap();

        let page = query_applications_page_on_conn(
            &conn,
            &ApplicationsPageQuery {
                scope: "all",
                status_filter: "",
                search: "",
                limit: 20,
                offset: 0,
            },
            |_, f| f(),
        )
        .unwrap();
        assert!(!page.items[0].app.has_cover_letter);
        let tracker = query_tracker_page_on_conn(&conn, None, 20, 0).unwrap();
        assert!(!tracker.apps[0].has_cover_letter);
    }

    fn counters(conn: &Connection) -> Vec<(String, String, i64)> {
        let mut stmt = conn
            .prepare(
                "SELECT bucket, key, count FROM dashboard_counters
                 WHERE bucket != 'meta' AND count != 0 ORDER BY bucket, key",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn insert_or_replace_keeps_counters_exact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("replace.db");
        init_db(Some(&db_path)).unwrap();
        for id in ["a1", "a2"] {
            let app = sample_app(id, "Nova", "Engineer", "applied", "LinkedIn");
            upsert_application(&app, Some(&db_path)).unwrap();
        }
        enqueue_job("a1", "generic", 5, Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        for (company, status) in [
            ("Helios", "dismissed"),
            ("Orion", "applied"),
            ("Zenith", "pending"),
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO applications
                    (id, company, title, job_url, platform, status, folder_name, created_at, updated_at)
                 SELECT id, ?1, title, job_url, 'Lever', ?2, folder_name, created_at, updated_at
                 FROM applications WHERE id = 'a1'",
                params![company, status],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO apps_fts(apps_fts, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap();
        let stale_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM apps_fts WHERE apps_fts MATCH '\"helios\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale_hits, 0);
        let live_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM apps_fts WHERE apps_fts MATCH '\"zenith\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live_hits, 1);
        let after_replace = counters(&conn);
        // A rebuild from the base tables is the truth to compare with.
        migration_10_dashboard_read_indexes_and_counters(&conn).unwrap();
        assert_eq!(after_replace, counters(&conn));
    }

    #[test]
    fn insert_or_replace_rowid_conflict_keeps_counters_and_fts_exact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("replace-rowid.db");
        init_db(Some(&db_path)).unwrap();
        for (id, company) in [("a1", "AlphaOne"), ("a2", "BetaTwo")] {
            let app = sample_app(id, company, "Engineer", "applied", "LinkedIn");
            upsert_application(&app, Some(&db_path)).unwrap();
        }
        let conn = get_connection(Some(&db_path)).unwrap();
        let rowid_a1: i64 = conn
            .query_row("SELECT rowid FROM applications WHERE id = 'a1'", [], |r| {
                r.get(0)
            })
            .unwrap();

        // Replace rowid of a1 with a different id (a3).
        conn.execute(
            "INSERT OR REPLACE INTO applications
                (rowid, id, company, title, job_url, platform, status, folder_name, created_at, updated_at)
             VALUES (?1, 'a3', 'GammaThree', 'Staff', 'https://example.test/a3', 'Lever', 'pending', 'a3', 'c', 'u')",
            params![rowid_a1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO apps_fts(apps_fts, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap();
        let alpha_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM apps_fts WHERE apps_fts MATCH '\"alphaone\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alpha_hits, 0);
        let gamma_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM apps_fts WHERE apps_fts MATCH '\"gammathree\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gamma_hits, 1);
        let after_rowid_replace = counters(&conn);

        // Now collide on BOTH rowid (a3) and id (a2) in one statement.
        conn.execute(
            "INSERT OR REPLACE INTO applications
                (rowid, id, company, title, job_url, platform, status, folder_name, created_at, updated_at)
             VALUES (?1, 'a2', 'DeltaFour', 'Principal', 'https://example.test/a2b', 'Ashby', 'dismissed', 'a2', 'c', 'u')",
            params![rowid_a1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO apps_fts(apps_fts, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap();
        let after_dual_replace = counters(&conn);

        // Compare both snapshots against fresh rebuilds (dual is current DB state).
        let stats_before_rebuild = read_dashboard_stats_on_conn(&conn).unwrap();
        assert_eq!(stats_before_rebuild.total, 1);
        migration_10_dashboard_read_indexes_and_counters(&conn).unwrap();
        assert_eq!(after_dual_replace, counters(&conn));
        // Also verify rowid-only conflict kept total at 2 (a3 pending + a2 applied).
        let app_status_total: i64 = after_rowid_replace
            .iter()
            .filter(|(b, _, _)| b == "app_status")
            .map(|(_, _, c)| *c)
            .sum();
        assert_eq!(app_status_total, 2);
    }

    #[test]
    fn restoring_a_dismissed_application_restores_tracker_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("restore.db");
        init_db(Some(&db_path)).unwrap();
        let mut app = sample_app("a1", "Nova", "Engineer", "dismissed", "LinkedIn");
        upsert_application(&app, Some(&db_path)).unwrap();
        app.status = "pending".into();
        upsert_application(&app, Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        let stats = read_dashboard_stats_on_conn(&conn).unwrap();
        assert_eq!(stats.tracker.total_records, 1);
        assert_eq!(stats.tracker.platforms.get("LinkedIn"), Some(&1));
    }

    #[test]
    fn page_queries_read_version_count_and_rows_from_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("snapshot.db");
        init_db(Some(&db_path)).unwrap();
        for id in ["e1", "e2"] {
            let app = sample_app(id, "Nova", "Engineer", "pending", "Generic");
            upsert_application(&app, Some(&db_path)).unwrap();
        }
        let conn = get_connection(Some(&db_path)).unwrap();
        let initial_version = read_apps_version_on_conn(&conn).unwrap();

        // Insert a 3rd row on a second connection mid-query; snapshot must keep total == items.len() == 2.
        let page = query_applications_page_on_conn(
            &conn,
            &ApplicationsPageQuery {
                scope: "all",
                status_filter: "",
                search: "e",
                limit: 10,
                offset: 0,
            },
            |apps_version, compute| {
                assert_eq!(apps_version, initial_version);
                let extra = sample_app("e3", "Nova", "Engineer", "pending", "Generic");
                upsert_application(&extra, Some(&db_path)).unwrap();
                compute()
            },
        )
        .unwrap();
        assert_eq!(page.apps_version, initial_version);
        assert_eq!(
            page.total,
            page.items.len(),
            "concurrent write must not mix old version/rows with new total"
        );
        assert_eq!(page.total, 2);

        // Concurrent writer while reading tracker pages must always see a consistent version/count/rows tuple.
        let base_version = read_apps_version_on_conn(&conn).unwrap();
        let base_total = 3usize;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_done = done.clone();
        let writer_db = db_path.clone();
        let writer = std::thread::spawn(move || {
            for i in 1..=30 {
                let app = sample_app(&format!("w{i}"), "Nova", "Engineer", "pending", "Generic");
                upsert_application(&app, Some(&writer_db)).unwrap();
            }
            writer_done.store(true, std::sync::atomic::Ordering::Release);
        });
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            let t = query_tracker_page_on_conn(&conn, None, 100, 0).unwrap();
            assert_eq!(t.total_db, t.stats.total_records);
            assert_eq!(t.apps.len(), t.total_db);
            assert_eq!(
                t.total_db - base_total,
                (t.apps_version.seq - base_version.seq) as usize
            );
        }
        writer.join().unwrap();
    }

    #[test]
    fn worker_heartbeat_does_not_bump_apps_version() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("heartbeat.db");
        init_db(Some(&db_path)).unwrap();
        set_runtime_pause(false, Some(&db_path)).unwrap();
        let app = sample_app("hb1", "Nova", "Engineer", "pending", "Generic");
        upsert_application(&app, Some(&db_path)).unwrap();
        enqueue_job("hb1", "generic", 5, Some(&db_path)).unwrap();
        let job = claim_next_job("worker-1", 180, Some(&db_path))
            .unwrap()
            .expect("claimed job");

        let conn = get_connection(Some(&db_path)).unwrap();
        let before_hb = read_apps_version_on_conn(&conn).unwrap();
        assert!(heartbeat_job(
            &job.id,
            "worker-1",
            job.fencing_generation,
            180,
            Some(&db_path)
        )
        .unwrap());
        let after_hb = read_apps_version_on_conn(&conn).unwrap();
        assert_eq!(
            after_hb, before_hb,
            "lease heartbeat must not bump apps_version"
        );

        // Real state transitions must still bump apps_version.
        assert!(transition_job_state(
            &job.id,
            "navigating",
            Some("worker-1"),
            Some(job.fencing_generation),
            Some("nav"),
            None,
            None,
            Some(&db_path),
        )
        .unwrap());
        let after_transition = read_apps_version_on_conn(&conn).unwrap();
        assert!(after_transition.seq > after_hb.seq);
        assert_ne!(after_transition.nonce, after_hb.nonce);
    }

    fn search(conn: &Connection, term: &str) -> (usize, Vec<String>) {
        let page = query_applications_page_on_conn(
            conn,
            &ApplicationsPageQuery {
                scope: "all",
                status_filter: "",
                search: term,
                limit: 10,
                offset: 0,
            },
            |_, compute| compute(),
        )
        .unwrap();
        (
            page.total,
            page.items.into_iter().map(|row| row.app.id).collect(),
        )
    }

    #[test]
    fn fts_search_finds_every_character_that_rust_folds() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fold.db");
        init_db(Some(&db_path)).unwrap();
        let mut conn = get_connection(Some(&db_path)).unwrap();
        let folding: Vec<char> = (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .filter(|c| !c.is_ascii() && !c.to_lowercase().eq([*c]))
            .chain(['\0', 'é', 'ß', 'ș'])
            .collect();
        assert!(folding.len() > 1000);
        let tx = conn.transaction().unwrap();
        for c in &folding {
            tx.execute(
                "INSERT INTO applications (id, company, title, job_url, platform, status,
                    submission_type, folder_name, created_at, updated_at)
                 VALUES (?1, ?2, '', '', 'Generic', 'pending', 'manual', '', '1', '1');",
                params![format!("{:x}", u32::from(*c)), format!("Q{c}Zx")],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let mut missed = Vec::new();
        for c in &folding {
            let id = format!("{:x}", u32::from(*c));
            let folded: Vec<char> = format!("q{}zx", c.to_lowercase()).chars().collect();
            for window in folded.windows(3) {
                let term: String = window.iter().collect();
                // The query trims the term, as the API does.
                let expected = format!("Q{c}Zx").to_lowercase().contains(term.trim());
                let mut found = false;
                let mut offset = 0;
                while !found {
                    let page = query_applications_page_on_conn(
                        &conn,
                        &ApplicationsPageQuery {
                            scope: "all",
                            status_filter: "",
                            search: &term,
                            limit: 500,
                            offset,
                        },
                        |_, compute| compute(),
                    )
                    .unwrap();
                    found = page.items.iter().any(|row| row.app.id == id);
                    offset += 500;
                    if offset >= page.total {
                        break;
                    }
                }
                if expected && !found {
                    missed.push((id.clone(), term));
                }
            }
        }
        assert!(missed.is_empty(), "FTS misses: {missed:?}");
    }

    #[test]
    fn broad_and_selective_searches_count_rows_that_fts_misses() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("unicode.db");
        init_db(Some(&db_path)).unwrap();
        let mut row = sample_app("dotted", "AB\u{130}ra", "Engineer", "pending", "Generic");
        row.updated_at = "2099-01-01 00:00:00".into();
        upsert_application(&row, Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        assert_eq!(search(&conn, "abi"), (1, vec!["dotted".to_string()]));

        for i in 0..510 {
            let app = sample_app(&format!("a{i}"), "Abi", "Engineer", "pending", "Generic");
            upsert_application(&app, Some(&db_path)).unwrap();
        }
        let (total, ids) = search(&conn, "abi");
        assert_eq!(total, 511);
        assert!(ids.contains(&"dotted".to_string()));
    }

    #[test]
    fn huge_offsets_return_an_empty_page() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("offset.db");
        init_db(Some(&db_path)).unwrap();
        let app = sample_app("a", "Nova", "Engineer", "pending", "Generic");
        upsert_application(&app, Some(&db_path)).unwrap();
        let conn = get_connection(Some(&db_path)).unwrap();
        for offset in [1_usize << 63, usize::MAX] {
            for (status_filter, search) in [
                ("", ""),
                ("pending", ""),
                ("", "n"),
                ("pending", "n"),
                ("", "nova"),
                ("", "no"),
            ] {
                let page = query_applications_page_on_conn(
                    &conn,
                    &ApplicationsPageQuery {
                        scope: "all",
                        status_filter,
                        search,
                        limit: 10,
                        offset,
                    },
                    |_, compute| compute(),
                )
                .unwrap();
                assert_eq!((page.total, page.items.len()), (1, 0), "{search:?}");
            }
            for status in [None, Some("pending")] {
                let page = query_tracker_page_on_conn(&conn, status, 10, offset).unwrap();
                assert_eq!((page.total_db, page.apps.len()), (1, 0));
            }
        }
    }
}
