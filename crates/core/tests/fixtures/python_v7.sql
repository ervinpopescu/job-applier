BEGIN TRANSACTION;
CREATE TABLE adapter_canaries (
            id TEXT PRIMARY KEY,
            adapter_name TEXT NOT NULL,
            job_id TEXT NOT NULL,
            app_id TEXT NOT NULL,
            approved_by TEXT NOT NULL,
            confirmation_evidence TEXT NOT NULL,
            created_at TEXT NOT NULL,
            FOREIGN KEY (adapter_name) REFERENCES adapter_controls(adapter_name)
        );
CREATE TABLE adapter_controls (
            adapter_name TEXT PRIMARY KEY,
            is_enabled INTEGER NOT NULL DEFAULT 0,
            confirmed_canary_count INTEGER NOT NULL DEFAULT 0,
            min_interval_seconds INTEGER NOT NULL DEFAULT 300,
            max_daily_submissions INTEGER NOT NULL DEFAULT 5,
            last_submission_at TEXT,
            updated_at TEXT NOT NULL
        );
INSERT INTO "adapter_controls" VALUES('greenhouse',0,0,300,5,NULL,'2026-12-06 18:31:01');
INSERT INTO "adapter_controls" VALUES('lever',0,0,300,5,NULL,'2026-12-06 18:31:01');
INSERT INTO "adapter_controls" VALUES('ashby',0,0,300,5,NULL,'2026-12-06 18:31:01');
INSERT INTO "adapter_controls" VALUES('generic',0,0,300,5,NULL,'2026-12-06 18:31:01');
CREATE TABLE application_attempts (
            id TEXT PRIMARY KEY,
            job_id TEXT NOT NULL,
            app_id TEXT NOT NULL,
            attempt_number INTEGER NOT NULL DEFAULT 1,
            profile_snapshot TEXT,
            resume_snapshot TEXT,
            artifact_revisions TEXT,
            submit_intent_at TEXT,
            outcome TEXT,
            confirmation_evidence TEXT,
            error_details TEXT,
            is_ambiguous INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            completed_at TEXT, started_at TEXT, worker_id TEXT, lease_generation INTEGER, browser_job_id TEXT, last_event_id INTEGER, redacted_error_code TEXT,
            FOREIGN KEY (job_id) REFERENCES automation_jobs(id) ON DELETE CASCADE,
            FOREIGN KEY (app_id) REFERENCES applications(id) ON DELETE CASCADE
        );
CREATE TABLE applications (
            id TEXT PRIMARY KEY,
            company TEXT NOT NULL,
            title TEXT NOT NULL,
            job_url TEXT NOT NULL,
            platform TEXT NOT NULL DEFAULT 'Generic',
            status TEXT NOT NULL DEFAULT 'pending',
            submission_type TEXT NOT NULL DEFAULT 'manual',
            folder_name TEXT NOT NULL,
            cv_filename TEXT DEFAULT '',
            has_cover_letter INTEGER DEFAULT 0,
            proof_screenshot TEXT DEFAULT '',
            notes TEXT DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        , has_artifacts INTEGER DEFAULT 1);
CREATE TABLE approved_answers (
            id TEXT PRIMARY KEY,
            question_key TEXT NOT NULL,
            answer_value TEXT NOT NULL,
            provenance TEXT NOT NULL DEFAULT 'profile',
            sensitivity_class TEXT NOT NULL DEFAULT 'standard',
            scope TEXT NOT NULL DEFAULT 'global',
            approval_status TEXT NOT NULL DEFAULT 'approved',
            revision INTEGER NOT NULL DEFAULT 1,
            expires_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE automation_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id TEXT,
            app_id TEXT,
            event_type TEXT NOT NULL,
            level TEXT NOT NULL DEFAULT 'INFO',
            step TEXT NOT NULL DEFAULT '',
            message TEXT NOT NULL,
            details_json TEXT,
            created_at TEXT NOT NULL
        , attempt_id TEXT, event_key TEXT, attempt_number INTEGER, worker_id TEXT, lease_generation INTEGER, browser_job_id TEXT, from_state TEXT, to_state TEXT, outcome_code TEXT, redaction_version INTEGER NOT NULL DEFAULT 1);
CREATE TABLE automation_job_status (
            job_id TEXT PRIMARY KEY,
            app_id TEXT NOT NULL,
            attempt_id TEXT,
            attempt_number INTEGER,
            state TEXT NOT NULL DEFAULT 'ready',
            step TEXT NOT NULL DEFAULT '',
            outcome TEXT,
            last_event_id INTEGER,
            worker_id TEXT,
            lease_generation INTEGER,
            browser_job_id TEXT,
            submit_intent_at TEXT,
            started_at TEXT,
            completed_at TEXT,
            updated_at TEXT NOT NULL,
            FOREIGN KEY (job_id) REFERENCES automation_jobs(id) ON DELETE CASCADE,
            FOREIGN KEY (app_id) REFERENCES applications(id) ON DELETE CASCADE
        );
CREATE TABLE automation_jobs (
            id TEXT PRIMARY KEY,
            app_id TEXT NOT NULL,
            adapter TEXT NOT NULL DEFAULT 'generic',
            adapter_version TEXT NOT NULL DEFAULT '1.0.0',
            state TEXT NOT NULL DEFAULT 'ready',
            priority INTEGER NOT NULL DEFAULT 0,
            lease_owner TEXT,
            lease_expires_at TEXT,
            fencing_generation INTEGER NOT NULL DEFAULT 0,
            checkpoint TEXT,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            error_code TEXT,
            error_message TEXT,
            is_cancelled INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY (app_id) REFERENCES applications(id) ON DELETE CASCADE
        );
CREATE TABLE notification_outbox (
            id TEXT PRIMARY KEY,
            dedup_key TEXT UNIQUE,
            status TEXT NOT NULL DEFAULT 'pending',
            category TEXT NOT NULL,
            urgency TEXT NOT NULL DEFAULT 'normal',
            title TEXT NOT NULL,
            message TEXT NOT NULL,
            url TEXT,
            payload_json TEXT,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            created_at TEXT NOT NULL,
            sent_at TEXT,
            next_retry_at TEXT
        );
CREATE TABLE notifications (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            notification_id TEXT UNIQUE NOT NULL,
            job_id TEXT,
            app_id TEXT,
            event_id INTEGER,
            category TEXT NOT NULL,
            severity TEXT NOT NULL DEFAULT 'info',
            title TEXT NOT NULL,
            message TEXT NOT NULL,
            url TEXT,
            details_json TEXT,
            acknowledged INTEGER NOT NULL DEFAULT 0,
            acknowledged_at TEXT,
            created_at TEXT NOT NULL
        );
CREATE TABLE processed_jobs (
            job_url TEXT PRIMARY KEY,
            app_id TEXT,
            processed_at TEXT NOT NULL
        );
CREATE TABLE runtime_control (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            is_paused INTEGER NOT NULL DEFAULT 0,
            is_stopped INTEGER NOT NULL DEFAULT 0,
            manual_takeover_owner TEXT,
            manual_takeover_expires_at TEXT,
            is_waiting_for_code INTEGER NOT NULL DEFAULT 0,
            pending_verification_code TEXT,
            browser_active INTEGER NOT NULL DEFAULT 0,
            browser_url TEXT,
            browser_page_text TEXT,
            browser_is_closed INTEGER NOT NULL DEFAULT 1,
            browser_updated_at TEXT,
            browser_job_id TEXT,
            browser_session_generation INTEGER,
            browser_shutdown_generation INTEGER,
            updated_at TEXT NOT NULL
        );
INSERT INTO "runtime_control" VALUES(1,0,0,NULL,NULL,0,NULL,0,NULL,NULL,1,NULL,NULL,NULL,NULL,'2026-12-06 16:31:01');
CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
INSERT INTO "schema_migrations" VALUES(1,'baseline_applications_processed_jobs','fixture');
INSERT INTO "schema_migrations" VALUES(2,'durable_automation_queue_and_safety','fixture');
INSERT INTO "schema_migrations" VALUES(3,'durable_notifications_and_acknowledgements','fixture');
INSERT INTO "schema_migrations" VALUES(4,'adapter_safety_controls_and_canaries','fixture');
INSERT INTO "schema_migrations" VALUES(5,'automation_observability','fixture');
INSERT INTO "schema_migrations" VALUES(6,'browser_session_fencing','fixture');
INSERT INTO "schema_migrations" VALUES(7,'browser_shutdown_signal','fixture');
CREATE INDEX idx_apps_status ON applications(status);
CREATE INDEX idx_apps_url ON applications(job_url);
CREATE INDEX idx_jobs_state_prio ON automation_jobs(state, priority DESC, created_at ASC);
CREATE INDEX idx_jobs_app_id ON automation_jobs(app_id);
CREATE INDEX idx_jobs_lease ON automation_jobs(lease_owner, lease_expires_at);
CREATE INDEX idx_attempts_job ON application_attempts(job_id);
CREATE INDEX idx_attempts_app ON application_attempts(app_id);
CREATE INDEX idx_events_job_id ON automation_events(job_id);
CREATE INDEX idx_events_created ON automation_events(created_at);
CREATE UNIQUE INDEX idx_answers_key_scope ON approved_answers(question_key, scope);
CREATE INDEX idx_outbox_status ON notification_outbox(status, created_at);
CREATE INDEX idx_notifications_id ON notifications(id);
CREATE INDEX idx_notifications_ack ON notifications(acknowledged, created_at);
CREATE INDEX idx_notifications_job ON notifications(job_id);
CREATE INDEX idx_canaries_adapter ON adapter_canaries(adapter_name, created_at);
CREATE UNIQUE INDEX idx_events_attempt_key ON automation_events(attempt_id, event_key) WHERE attempt_id IS NOT NULL AND event_key IS NOT NULL;
CREATE INDEX idx_job_status_app ON automation_job_status(app_id, updated_at DESC);
CREATE INDEX idx_job_status_state ON automation_job_status(state, updated_at DESC);
CREATE INDEX idx_job_status_event ON automation_job_status(last_event_id);
DELETE FROM "sqlite_sequence";
COMMIT;
