use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use futures_util::StreamExt;
use job_applier_core::dashboard_index::{
    migration_11_fix_dashboard_flags_and_attempts, read_app_revision_on_conn,
};
use job_applier_core::db::{
    get_application, get_connection, init_db, upsert_application, ApplicationRecord,
};
use job_applier_core::packages::stale_url_scan_count;
use job_applier_core::queue::{enqueue_job, record_event, set_runtime_pause};
use job_applier_core::sync::{export_bundle, import_bundle_report};
use job_applier_core::utils::now_local_str;
use job_applier_web::edge_auth::{EdgeAuthConfig, EdgeAuthState, JwksCache};
use job_applier_web::routes::{build_router, AppState};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tower::ServiceExt;

// Serializes tests that invoke package URL resolution so the global scan counter stays exact.
static SCAN_LOCK: Mutex<()> = Mutex::const_new(());

fn build_cold_router(state: AppState) -> axum::Router {
    // Build outside the Tokio handle so background warm_tracker does not race scan-count assertions.
    std::thread::spawn(move || build_router(state))
        .join()
        .unwrap()
}

fn sample_record(id: &str, status: &str) -> ApplicationRecord {
    let now = now_local_str();
    ApplicationRecord {
        id: id.into(),
        company: format!("DB Company {id}"),
        title: format!("DB Title {id}"),
        job_url: format!("https://example.test/jobs/{id}"),
        platform: "Greenhouse".into(),
        status: status.into(),
        submission_type: "manual".into(),
        folder_name: format!("WrongFolder_Parsed_{id}"),
        cv_filename: "CV_test.pdf".into(),
        has_cover_letter: false,
        proof_screenshot: String::new(),
        notes: format!("Initial note {id}"),
        has_artifacts: true,
        created_at: now.clone(),
        updated_at: now,
    }
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let payload = if let Some(json_body) = body {
        builder = builder.header("content-type", "application/json");
        serde_json::to_vec(&json_body).unwrap()
    } else {
        Vec::new()
    };
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(payload)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let resp_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, resp_headers, parsed)
}

#[tokio::test]
async fn application_detail_returns_db_metadata_persists_notes_and_serves_folder_only() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("detail.db");
    init_db(Some(&db)).unwrap();

    let rec = sample_record("db_app", "applied");
    upsert_application(&rec, Some(&db)).unwrap();
    let output = dir.path().join("output");
    let db_folder = output.join("applications").join(&rec.folder_name);
    fs::create_dir_all(&db_folder).unwrap();
    fs::write(
        db_folder.join("APPLY_HERE.txt"),
        "https://stale.example/old",
    )
    .unwrap();
    fs::write(db_folder.join("CV_test.pdf"), b"%PDF-1.4").unwrap();

    let folder_only_pending = output.join("applications/Acme-Corp_Backend_2026");
    fs::create_dir_all(&folder_only_pending).unwrap();
    fs::write(folder_only_pending.join("CV_acme.pdf"), b"%PDF-1.4").unwrap();

    let folder_only_applied = output.join("applied/Beta-Inc_Platform_2026");
    fs::create_dir_all(&folder_only_applied).unwrap();
    fs::write(
        folder_only_applied.join("APPLY_HERE.txt"),
        "https://example.test/jobs/beta",
    )
    .unwrap();

    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let (status, _, detail) = send(
        &app,
        "GET",
        "/api/applications/db_app",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["company"], "DB Company db_app");
    assert_eq!(detail["title"], "DB Title db_app");
    assert_eq!(detail["job_url"], "https://example.test/jobs/db_app");
    assert_eq!(detail["notes"], "Initial note db_app");
    assert_eq!(detail["status"], "applied");
    assert_eq!(detail["platform"], "Greenhouse");
    assert_eq!(detail["submission_type"], "manual");

    let (status, _, _) = send(
        &app,
        "POST",
        "/api/applications/db_app/notes",
        &[("host", "localhost:8000")],
        Some(json!({"notes": "Followed up with recruiter"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        get_application("db_app", Some(&db)).unwrap().unwrap().notes,
        "Followed up with recruiter"
    );

    let (status, _, _) = send(
        &app,
        "POST",
        "/api/applications/db_app/notes",
        &[("host", "localhost:8000")],
        Some(json!({"notes": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        get_application("db_app", Some(&db)).unwrap().unwrap().notes,
        ""
    );

    let (status, _, pending_detail) = send(
        &app,
        "GET",
        "/api/applications/Acme-Corp_Backend_2026",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        pending_detail["id"],
        "folder:pending:Acme-Corp_Backend_2026"
    );
    assert_eq!(pending_detail["company"], "Acme Corp");
    assert_eq!(pending_detail["title"], "Backend");
    assert_eq!(pending_detail["status"], "pending");
    assert_eq!(pending_detail["submission_type"], "folder_only");

    let (status, _, applied_detail) = send(
        &app,
        "GET",
        "/api/applications/Beta-Inc_Platform_2026",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        applied_detail["id"],
        "folder:applied:Beta-Inc_Platform_2026"
    );
    assert_eq!(applied_detail["company"], "Beta Inc");
    assert_eq!(applied_detail["title"], "Platform");
    assert_eq!(applied_detail["job_url"], "https://example.test/jobs/beta");
    assert_eq!(applied_detail["status"], "applied");
    assert_eq!(applied_detail["submission_type"], "folder_applied");
}

#[tokio::test]
async fn applications_scope_filters_stats_and_funnel_match_sqlite() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("counts.db");
    init_db(Some(&db)).unwrap();

    for (id, status) in [
        ("p_only", "pending"),
        ("s_only", "skipped"),
        ("d_only", "dismissed"),
        ("q_ready", "pending"),
        ("a_done", "applied"),
        ("f_retry", "failed_retryable"),
        ("f_perm", "failed_permanent"),
        ("u_q", "unknown_question"),
        ("m_req", "manual"),
        ("f_job_only", "pending"),
    ] {
        upsert_application(&sample_record(id, status), Some(&db)).unwrap();
    }

    let conn = get_connection(Some(&db)).unwrap();
    let job_ready = enqueue_job("q_ready", "greenhouse", 0, Some(&db)).unwrap();
    record_event(
        Some(&job_ready),
        Some("q_ready"),
        "state_changed",
        "INFO",
        "queued",
        "enqueued",
        None,
        Some(&db),
    )
    .unwrap();

    let job_skip = enqueue_job("s_only", "greenhouse", 0, Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'skipped' WHERE id = ?1",
        [&job_skip],
    )
    .unwrap();
    record_event(
        Some(&job_skip),
        Some("s_only"),
        "state_changed",
        "INFO",
        "skipped",
        "skipped without attempt",
        None,
        Some(&db),
    )
    .unwrap();

    let job_done = enqueue_job("a_done", "greenhouse", 0, Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'applied', attempt_count = 1 WHERE id = ?1",
        [&job_done],
    )
    .unwrap();

    let job_retry = enqueue_job("f_retry", "greenhouse", 0, Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'failed_retryable', attempt_count = 1 WHERE id = ?1",
        [&job_retry],
    )
    .unwrap();

    let job_perm = enqueue_job("f_perm", "greenhouse", 0, Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'failed_permanent', attempt_count = 2 WHERE id = ?1",
        [&job_perm],
    )
    .unwrap();

    let job_f_only = enqueue_job("f_job_only", "greenhouse", 0, Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'failed_retryable', attempt_count = 1 WHERE id = ?1",
        [&job_f_only],
    )
    .unwrap();

    let job_uq = enqueue_job("u_q", "greenhouse", 0, Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'unknown_question' WHERE id = ?1",
        [&job_uq],
    )
    .unwrap();

    let output = dir.path().join("output");
    let extra_pending = output.join("applications/Extra-Co_SRE_1");
    fs::create_dir_all(&extra_pending).unwrap();
    let extra_applied = output.join("applied/Done-Co_Infra_1");
    fs::create_dir_all(&extra_applied).unwrap();
    fs::write(
        extra_applied.join("APPLY_HERE.txt"),
        "https://example.test/jobs/done-extra",
    )
    .unwrap();
    let dup_applied = output.join("applied/Duplicate_Of_DB");
    fs::create_dir_all(&dup_applied).unwrap();
    fs::write(
        dup_applied.join("APPLY_HERE.txt"),
        "https://example.test/jobs/a_done",
    )
    .unwrap();

    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    // 9 non-dismissed DB rows + 1 distinct pending folder + 1 distinct applied folder = 11.
    let (status, _, all_scope) = send(
        &app,
        "GET",
        "/api/applications?scope=all&limit=50",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all_scope["scope"], "all");
    assert_eq!(all_scope["counts"]["all"], 11);
    assert_eq!(all_scope["total"], 11);
    let ids: HashSet<String> = all_scope["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains("p_only"));
    assert!(ids.contains("s_only"));
    assert!(ids.contains("folder:pending:Extra-Co_SRE_1"));
    assert!(ids.contains("folder:applied:Done-Co_Infra_1"));
    assert!(!ids.contains("folder:applied:Duplicate_Of_DB"));
    assert!(!ids.contains("d_only"));

    // Failed filter includes both failed_retryable and failed_permanent (status or job state).
    let (_, _, failed) = send(
        &app,
        "GET",
        "/api/applications?filter=failed",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    let failed_ids: HashSet<&str> = failed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        failed_ids,
        HashSet::from(["f_retry", "f_perm", "f_job_only"])
    );
    assert_eq!(failed["counts"]["failed"], 3);

    // Action Required includes both unknown_question and manual.
    let (_, _, action) = send(
        &app,
        "GET",
        "/api/applications?filter=action_required",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    let action_ids: HashSet<&str> = action["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(action_ids, HashSet::from(["u_q", "m_req"]));
    assert_eq!(action["counts"]["action_required"], 2);

    // Queued excludes applied, failed_permanent, failed_retryable, and skipped.
    let (_, _, queued) = send(
        &app,
        "GET",
        "/api/applications?filter=queued",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    let queued_ids: HashSet<&str> = queued["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert!(queued_ids.contains("q_ready"));
    assert!(!queued_ids.contains("a_done"));
    assert!(!queued_ids.contains("f_perm"));
    assert!(!queued_ids.contains("f_retry"));
    assert!(!queued_ids.contains("f_job_only"));
    assert!(!queued_ids.contains("s_only"));

    // Tracker failed stat matches distinct failed non-dismissed applications (f_retry, f_perm, f_job_only).
    let (_, _, stats) = send(
        &app,
        "GET",
        "/api/stats",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(stats["tracker"]["failed"], 3);

    let (_, _, tracker) = send(
        &app,
        "GET",
        "/api/tracker",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    let failed = |id: &str| {
        tracker["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()["failed"]
            .clone()
    };
    assert_eq!(failed("f_job_only"), true);
    assert_eq!(failed("a_done"), false);

    // Funnel jobs_with_attempt counts only real attempts (a_done, f_retry, f_perm, f_job_only = 4),
    // not unattempted ready/skipped jobs with automation_events.
    let (_, _, funnel) = send(
        &app,
        "GET",
        "/api/automation/funnel",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(funnel["jobs_with_attempt"], 4);
}

#[tokio::test]
async fn profile_rejects_minimum_salary_greater_than_desired() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = AppState::new(None);
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let (status, _, body) = send(
        &app,
        "POST",
        "/api/profile",
        &[("host", "localhost:8000")],
        Some(json!({
            "full_name": "Ada Lovelace",
            "salary_expectation": {
                "minimum": 120000,
                "desired": 90000,
                "currency": "EUR",
                "period": "yearly"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let detail = body["detail"].as_str().unwrap_or("").to_lowercase();
    assert!(
        detail.contains("minimum") && detail.contains("desired"),
        "{body}"
    );
    assert!(!dir.path().join("data/candidate_profile.json").exists());
}

#[tokio::test]
async fn local_mode_sign_out_persists_via_cookie_until_login_and_cf_mode_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("local_auth.db");
    init_db(Some(&db)).unwrap();
    let mut state = AppState::new(Some(db.clone()));
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let (status, headers, _) = send(
        &app,
        "POST",
        "/api/auth/session/logout",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookies: Vec<String> = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let local_cookie = cookies
        .iter()
        .find(|c| c.starts_with("job_applier_local_signed_out=1"))
        .expect("local sign-out cookie missing")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let (status, _, session) = send(
        &app,
        "GET",
        "/api/auth/session",
        &[("host", "localhost:8000"), ("cookie", &local_cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["authenticated"], false);
    assert_eq!(session["mode"], "local");

    let (status, _, _) = send(
        &app,
        "GET",
        "/api/applications?scope=all",
        &[("host", "localhost:8000"), ("cookie", &local_cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, login_headers, login_body) = send(
        &app,
        "POST",
        "/api/auth/session/login",
        &[("host", "localhost:8000"), ("cookie", &local_cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(login_body["authenticated"], true);
    let cleared = login_headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|c| c.starts_with("job_applier_local_signed_out=;") && c.contains("Max-Age=0"));
    assert!(cleared, "expected local sign-out cookie to be cleared");

    // Local sign-out cookie adds Secure only for trusted-proxy HTTPS, not loopback HTTP or untrusted peers.
    for (peer, proto, expect_secure) in [
        ("127.0.0.1:1234", None, false),
        ("192.0.2.1:1234", Some("https"), false),
        ("127.0.0.1:1234", Some("https"), true),
    ] {
        for uri in ["/api/auth/session/logout", "/api/auth/session/login"] {
            let mut req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "localhost:8000")
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            if let Some(p) = proto {
                req = req.header("x-forwarded-proto", p);
            }
            let resp = app
                .clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let cookie = resp
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find(|c| c.starts_with("job_applier_local_signed_out="))
                .unwrap();
            assert_eq!(
                cookie.contains("; Secure"),
                expect_secure,
                "{peer} {proto:?} {uri}: {cookie}"
            );
        }
    }

    // Cloudflare Access mode stays untouched and rejects local login route.
    let mut cf_state = AppState::new(Some(db));
    cf_state.auth = EdgeAuthState {
        config: Arc::new(EdgeAuthConfig {
            cf_access_enabled: true,
            cf_access_aud: "aud".into(),
            cf_access_team_domain: "https://team.cloudflareaccess.com".into(),
            cf_access_allowed_identities: HashSet::from(["op@example.test".into()]),
            public_origin: "https://jobs.example.test".into(),
            allowed_origins: HashSet::new(),
            allowed_hosts: HashSet::from(["jobs.example.test".into()]),
            trusted_proxies: Vec::new(),
            local_gateway_viewer_token: String::new(),
        }),
        jwks: JwksCache::new(),
    };
    let cf_app = build_router(cf_state);
    let (status, _, _) = send(
        &cf_app,
        "POST",
        "/api/auth/session/login",
        &[
            ("host", "jobs.example.test"),
            ("origin", "https://jobs.example.test"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn console_access_logs_record_real_host_and_path_without_testserver() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("logs.db");
    init_db(Some(&db)).unwrap();
    let mut state = AppState::new(Some(db));
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let (status, _, _) = send(
        &app,
        "GET",
        "/job-applier/api/health?check=1",
        &[("host", "127.0.0.1:8001"), ("x-forwarded-proto", "https")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, pipeline) = send(
        &app,
        "GET",
        "/api/pipeline/status",
        &[("host", "127.0.0.1:8001")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let messages: Vec<&str> = pipeline["logs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["message"].as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("GET https://127.0.0.1:8001/job-applier/api/health?check=1")),
        "{messages:?}"
    );
    assert!(
        messages.iter().all(|m| !m.contains("testserver")),
        "{messages:?}"
    );
}

#[tokio::test]
async fn folder_only_ids_do_not_collide_with_tracked_app_or_each_other_and_reject_mutations() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("collision.db");
    init_db(Some(&db)).unwrap();

    let mut rec = sample_record("shared_app", "pending");
    rec.folder_name = "Tracked_Pkg_1".into();
    upsert_application(&rec, Some(&db)).unwrap();

    let output = dir.path().join("output");
    let tracked_folder = output.join("applications/Tracked_Pkg_1");
    fs::create_dir_all(&tracked_folder).unwrap();
    fs::write(tracked_folder.join("APPLY_HERE.txt"), &rec.job_url).unwrap();
    fs::write(tracked_folder.join("CV_test.pdf"), b"%PDF-1.4").unwrap();

    let pending_folder = output.join("applications/shared_app");
    fs::create_dir_all(&pending_folder).unwrap();
    fs::write(
        pending_folder.join("APPLY_HERE.txt"),
        "https://example.test/jobs/pending-shared",
    )
    .unwrap();

    let applied_folder = output.join("applied/shared_app");
    fs::create_dir_all(&applied_folder).unwrap();
    fs::write(
        applied_folder.join("APPLY_HERE.txt"),
        "https://example.test/jobs/applied-shared",
    )
    .unwrap();

    let both_pending = output.join("applications/both_only");
    fs::create_dir_all(&both_pending).unwrap();
    let both_applied = output.join("applied/both_only");
    fs::create_dir_all(&both_applied).unwrap();
    fs::write(
        both_applied.join("APPLY_HERE.txt"),
        "https://example.test/jobs/both-applied",
    )
    .unwrap();

    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output.clone();
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let (status, _, list) = send(
        &app,
        "GET",
        "/api/applications?scope=all&limit=50",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: HashSet<String> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids,
        HashSet::from([
            "shared_app".to_string(),
            "folder:pending:shared_app".to_string(),
            "folder:applied:shared_app".to_string(),
            "folder:pending:both_only".to_string(),
            "folder:applied:both_only".to_string(),
        ])
    );

    let (status, _, tracked) = send(
        &app,
        "GET",
        "/api/applications/shared_app",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tracked["id"], "shared_app");
    assert_eq!(tracked["company"], "DB Company shared_app");
    assert_eq!(tracked["submission_type"], "manual");

    let (status, _, pending) = send(
        &app,
        "GET",
        "/api/applications/folder%3Apending%3Ashared_app",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending["id"], "folder:pending:shared_app");
    assert_eq!(
        pending["job_url"],
        "https://example.test/jobs/pending-shared"
    );
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["submission_type"], "folder_only");

    let (status, _, applied) = send(
        &app,
        "GET",
        "/api/applications/folder%3Aapplied%3Ashared_app",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(applied["id"], "folder:applied:shared_app");
    assert_eq!(
        applied["job_url"],
        "https://example.test/jobs/applied-shared"
    );
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["submission_type"], "folder_applied");

    // Bare folder name present in both roots is ambiguous and must not silently pick one.
    let (status, _, _) = send(
        &app,
        "GET",
        "/api/applications/both_only",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for encoded in [
        "folder%3Apending%3Ashared_app",
        "folder%3Aapplied%3Ashared_app",
    ] {
        for (method, suffix, body) in [
            ("DELETE", "", None),
            ("POST", "/apply", Some(json!({"mode": "assisted"}))),
            ("POST", "/mark-done", Some(json!({"expected_revision": 1}))),
            ("POST", "/notes", Some(json!({"notes": "overwrite"}))),
            (
                "POST",
                "/update-cover-letter",
                Some(json!({"cover_letter": "overwrite"})),
            ),
            ("POST", "/regenerate-cv", None),
        ] {
            let uri = format!("/api/applications/{encoded}{suffix}");
            let (status, _, resp) =
                send(&app, method, &uri, &[("host", "localhost:8000")], body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {resp}");
        }
    }

    let (status, _, resp) = send(
        &app,
        "POST",
        "/api/batch-apply",
        &[("host", "localhost:8000")],
        Some(json!({"mode": "assisted", "app_ids": ["folder:pending:shared_app"]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");

    let after = get_application("shared_app", Some(&db)).unwrap().unwrap();
    assert_eq!(after.status, "pending");
    assert_eq!(after.notes, "Initial note shared_app");
    assert!(tracked_folder.join("CV_test.pdf").is_file());
    assert!(pending_folder.is_dir());
    assert!(applied_folder.is_dir());
}

#[tokio::test]
async fn save_notes_returns_new_revision_and_mark_done_preserves_notes_and_db_metadata() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mark_done.db");
    init_db(Some(&db)).unwrap();

    let rec = sample_record("md_app", "pending");
    upsert_application(&rec, Some(&db)).unwrap();
    let mut empty_rec = sample_record("md_empty", "pending");
    empty_rec.notes = String::new();
    upsert_application(&empty_rec, Some(&db)).unwrap();

    let output = dir.path().join("output");
    for item in [&rec, &empty_rec] {
        let folder = output.join("applications").join(&item.folder_name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("APPLY_HERE.txt"), &item.job_url).unwrap();
    }

    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let (status, _, list) = send(
        &app,
        "GET",
        "/api/applications?scope=all",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rev_for = |id: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap()["state_revision"]
            .as_i64()
            .unwrap()
    };
    let initial_rev = rev_for("md_app");
    let empty_rev = rev_for("md_empty");

    let (status, _, saved) = send(
        &app,
        "POST",
        "/api/applications/md_app/notes",
        &[("host", "localhost:8000")],
        Some(json!({"notes": "Spoke with hiring manager"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let new_rev = saved["state_revision"]
        .as_i64()
        .expect("notes response must return updated state_revision");
    assert!(new_rev > initial_rev, "{new_rev} <= {initial_rev}");

    let (status, _, marked) = send(
        &app,
        "POST",
        "/api/applications/md_app/mark-done",
        &[("host", "localhost:8000")],
        Some(json!({"expected_status": "pending", "expected_revision": new_rev})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{marked}");

    let after = get_application("md_app", Some(&db)).unwrap().unwrap();
    assert_eq!(after.status, "applied");
    assert_eq!(after.notes, "Spoke with hiring manager");
    assert_eq!(after.company, "DB Company md_app");
    assert_eq!(after.title, "DB Title md_app");

    let (status, _, marked_empty) = send(
        &app,
        "POST",
        "/api/applications/md_empty/mark-done",
        &[("host", "localhost:8000")],
        Some(json!({"expected_status": "pending", "expected_revision": empty_rev})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{marked_empty}");
    let after_empty = get_application("md_empty", Some(&db)).unwrap().unwrap();
    assert_eq!(after_empty.notes, "Marked as done from Web Dashboard");
    assert_eq!(after_empty.company, "DB Company md_empty");
    assert_eq!(after_empty.title, "DB Title md_empty");
}

#[tokio::test]
async fn requeue_failed_application_updates_job_and_app_status_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("requeue.db");
    init_db(Some(&db)).unwrap();

    upsert_application(&sample_record("f_one", "failed_retryable"), Some(&db)).unwrap();
    let job_old = enqueue_job("f_one", "greenhouse", 0, Some(&db)).unwrap();
    let job_new = enqueue_job("f_one", "greenhouse", 0, Some(&db)).unwrap();
    let conn = get_connection(Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'failed_permanent', created_at = '2026-12-01 10:00:00', updated_at = '2026-12-01 10:05:00' WHERE id = ?1",
        [&job_old],
    )
    .unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'failed_retryable', created_at = '2026-12-01 11:00:00', updated_at = '2026-12-01 11:00:00' WHERE id = ?1",
        [&job_new],
    )
    .unwrap();

    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = dir.path().join("output");
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    // 1 tracked app with 2 failed jobs counts as 1 failed app while funnel keeps 2 failed jobs.
    let (_, _, stats) = send(
        &app,
        "GET",
        "/api/stats",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(stats["tracker"]["total_records"], 1);
    assert_eq!(stats["tracker"]["failed"], 1);
    let (_, _, funnel) = send(
        &app,
        "GET",
        "/api/automation/funnel",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(funnel["current_permanent_failures"], 1);
    assert_eq!(funnel["job_states"]["failed_retryable"], 1);

    // Abort the application status update to verify the job reset rolls back with it.
    conn.execute_batch(
        "CREATE TRIGGER fail_app_status_update BEFORE UPDATE OF status ON applications
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
    )
    .unwrap();
    let (status, _, _) = send(
        &app,
        "POST",
        "/api/applications/f_one/apply",
        &[("host", "localhost:8000")],
        Some(json!({"mode": "assisted"})),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let job_state_after_abort: String = conn
        .query_row(
            "SELECT state FROM automation_jobs WHERE id = ?1",
            [&job_new],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(job_state_after_abort, "failed_retryable");
    assert_eq!(
        get_application("f_one", Some(&db)).unwrap().unwrap().status,
        "failed_retryable"
    );

    conn.execute_batch("DROP TRIGGER fail_app_status_update;")
        .unwrap();
    let (status, _, queued_resp) = send(
        &app,
        "POST",
        "/api/applications/f_one/apply",
        &[("host", "localhost:8000")],
        Some(json!({"mode": "assisted"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued_resp}");
    assert_eq!(
        get_application("f_one", Some(&db)).unwrap().unwrap().status,
        "pending"
    );
    let job_state_after: String = conn
        .query_row(
            "SELECT state FROM automation_jobs WHERE id = ?1",
            [&job_new],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(job_state_after, "ready");

    let (_, _, queued) = send(
        &app,
        "GET",
        "/api/applications?filter=queued",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(queued["counts"]["queued"], 1);
    assert_eq!(queued["counts"]["failed"], 0);
    assert_eq!(queued["total"], 1);
    let (_, _, stats_after) = send(
        &app,
        "GET",
        "/api/stats",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    assert_eq!(stats_after["tracker"]["failed"], 0);
}

#[tokio::test]
async fn pending_folder_reconciliation_batches_url_lookup_in_single_scan() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("batch_scan.db");
    init_db(Some(&db)).unwrap();

    let rec = sample_record("owned_app", "pending");
    upsert_application(&rec, Some(&db)).unwrap();

    let output = dir.path().join("output");
    for i in 0..10 {
        let folder = output.join(format!("applications/Unowned-{i}_Role_1"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("APPLY_HERE.txt"),
            format!("https://example.test/jobs/unowned-{i}"),
        )
        .unwrap();
    }
    let dup_db = output.join("applications/Dup-Db_Role_1");
    fs::create_dir_all(&dup_db).unwrap();
    fs::write(dup_db.join("APPLY_HERE.txt"), &rec.job_url).unwrap();
    let dup_pending = output.join("applications/Z-Dup-Pending_Role_1");
    fs::create_dir_all(&dup_pending).unwrap();
    fs::write(
        dup_pending.join("APPLY_HERE.txt"),
        "https://example.test/jobs/unowned-0",
    )
    .unwrap();
    let markerless = output.join("applications/No-Marker_Role_1");
    fs::create_dir_all(&markerless).unwrap();
    for i in 0..5 {
        let folder = output.join(format!("applied/Applied-{i}_Role_1"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("APPLY_HERE.txt"),
            format!("https://example.test/jobs/applied-{i}"),
        )
        .unwrap();
    }
    let dup_applied_db = output.join("applied/Dup-Db_Role_1");
    fs::create_dir_all(&dup_applied_db).unwrap();
    fs::write(dup_applied_db.join("APPLY_HERE.txt"), &rec.job_url).unwrap();
    let dup_pending_applied = output.join("applications/Dup-Applied_Role_1");
    fs::create_dir_all(&dup_pending_applied).unwrap();
    fs::write(
        dup_pending_applied.join("APPLY_HERE.txt"),
        "https://example.test/jobs/applied-0",
    )
    .unwrap();

    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);

    let before = stale_url_scan_count();
    let (status, _, list) = send(
        &app,
        "GET",
        "/api/applications?scope=all&limit=50",
        &[("host", "localhost:8000")],
        None,
    )
    .await;
    let scans = stale_url_scan_count() - before;
    assert_eq!(status, StatusCode::OK);
    // 1 DB row + 10 unique pending + 1 markerless + 5 unique applied (duplicates excluded).
    assert_eq!(list["total"], 17);
    assert_eq!(list["counts"]["all"], 17);
    assert_eq!(
        scans, 1,
        "expected one batched stale URL scan across both cold roots, got {scans}"
    );
}

#[tokio::test]
async fn folder_identity_legacy_import_and_owned_artifact_resolution() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("identity.db");
    init_db(Some(&db)).unwrap();

    // 1. Legacy inventory with non-matching DB row must still prefix folder IDs.
    let mut tracked = sample_record("shared_app", "pending");
    tracked.company = "Unrelated Co".into();
    tracked.title = "Unrelated Role".into();
    tracked.job_url = "https://example.test/jobs/unrelated".into();
    tracked.folder_name = "Other_Pkg".into();
    upsert_application(&tracked, Some(&db)).unwrap();

    // 2. Pre-existing SQLite row with a reserved prefix stays disjoint from the folder record.
    let mut prefixed = sample_record("folder:pending:shared_app", "pending");
    prefixed.company = "Prefixed DB".into();
    prefixed.title = "Prefixed Role".into();
    prefixed.job_url = "https://example.test/jobs/prefixed".into();
    prefixed.folder_name = "Prefixed_Pkg".into();
    upsert_application(&prefixed, Some(&db)).unwrap();

    let output = dir.path().join("output");
    let pending_shared = output.join("applications/shared_app");
    fs::create_dir_all(&pending_shared).unwrap();
    fs::write(
        pending_shared.join("APPLY_HERE.txt"),
        "https://example.test/jobs/p-shared",
    )
    .unwrap();
    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);
    let h = &[("host", "localhost:8000")];

    let (st, _, legacy) = send(
        &app,
        "GET",
        "/api/applications?queue_only=false&search=shared_app",
        h,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(legacy["items"][0]["id"], "folder:pending:shared_app");
    assert_eq!(legacy["items"][0]["submission_type"], "folder_only");

    let (_, _, all) = send(&app, "GET", "/api/applications?scope=all&limit=50", h, None).await;
    let ids: HashSet<&str> = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains("folder:pending:shared_app"));
    assert!(ids.contains("db:folder:pending:shared_app"));
    let (st, _, p_db) = send(
        &app,
        "GET",
        "/api/applications/db%3Afolder%3Apending%3Ashared_app",
        h,
        None,
    )
    .await;
    assert_eq!(
        (st, p_db["company"].as_str()),
        (StatusCode::OK, Some("Prefixed DB"))
    );

    let src = tempfile::tempdir().unwrap();
    let src_db = src.path().join("src.db");
    init_db(Some(&src_db)).unwrap();
    let ids = ["folder:pending:x", "folder:applied:x", "db:x", " x "];
    for (index, id) in ids.iter().enumerate() {
        let mut row = sample_record(id, "pending");
        row.folder_name = format!("pkg_{index}");
        row.job_url = format!("https://example.test/jobs/{index}");
        upsert_application(&row, Some(&src_db)).unwrap();
    }
    let zip = src.path().join("export.zip");
    export_bundle(&zip, Some(&src_db), Some(src.path())).unwrap();
    let dst = tempfile::tempdir().unwrap();
    let dst_db = dst.path().join("dst.db");
    import_bundle_report(&zip, Some(&dst_db), Some(dst.path())).unwrap();
    for id in ids {
        assert!(
            get_application(id, Some(&dst_db)).unwrap().is_some(),
            "{id:?}"
        );
    }
}

#[tokio::test]
async fn writes_use_the_owned_applied_package_with_a_same_name_pending_folder() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("identity.db");
    let mut applied = sample_record("app_done", "applied");
    applied.folder_name = "same_pkg".into();
    upsert_application(&applied, Some(&db)).unwrap();
    let output = dir.path().join("output");
    let same_pending = output.join("applications/same_pkg");
    let same_applied = output.join("applied/same_pkg");
    for (folder, url, letter) in [
        (
            &same_pending,
            "https://example.test/jobs/other-pkg",
            "pending letter",
        ),
        (&same_applied, applied.job_url.as_str(), "applied letter"),
    ] {
        fs::create_dir_all(folder).unwrap();
        fs::write(folder.join("APPLY_HERE.txt"), url).unwrap();
        fs::write(folder.join("cover_letter.txt"), letter).unwrap();
    }
    fs::create_dir(dir.path().join("data")).unwrap();
    fs::write(
        dir.path().join("data/master_resume.json"),
        include_str!("../../../data/master_resume.example.json"),
    )
    .unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);
    let h = &[("host", "localhost:8000")];

    // Review reads and Dismiss deletes only the verified applied package, keeping pending intact.
    let (st, _, det) = send(&app, "GET", "/api/applications/app_done", h, None).await;
    assert_eq!(
        (st, det["cover_letter"].as_str()),
        (StatusCode::OK, Some("applied letter"))
    );
    let (status, _, body) = send(
        &app,
        "POST",
        "/api/applications/app_done/update-cover-letter",
        h,
        Some(json!({"cover_letter": "saved letter"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        fs::read_to_string(same_applied.join("cover_letter.txt")).unwrap(),
        "saved letter"
    );
    let (status, _, body) = send(
        &app,
        "POST",
        "/api/applications/app_done/regenerate-cv",
        h,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["cv_pdf_url"]
        .as_str()
        .unwrap()
        .starts_with("/files/applied/same_pkg/"));
    assert_eq!(
        fs::read_to_string(same_pending.join("cover_letter.txt")).unwrap(),
        "pending letter"
    );
    assert_eq!(
        fs::read_to_string(same_pending.join("APPLY_HERE.txt")).unwrap(),
        "https://example.test/jobs/other-pkg"
    );
    let (st, _, _) = send(&app, "DELETE", "/api/applications/app_done", h, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!same_applied.exists());
    assert!(same_pending.join("cover_letter.txt").is_file());
}

#[tokio::test]
async fn current_job_rule_applied_override_and_duplicate_url_tracker_update() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("current_job.db");
    init_db(Some(&db)).unwrap();
    let output = dir.path().join("output");
    let conn = get_connection(Some(&db)).unwrap();

    // History A: older ready job updated after newer failed job.
    // History B: older failed_permanent job updated after newer failed_retryable job.
    for id in ["h_a", "h_b"] {
        let rec = sample_record(id, "pending");
        upsert_application(&rec, Some(&db)).unwrap();
        let folder = output.join("applications").join(&rec.folder_name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("APPLY_HERE.txt"), &rec.job_url).unwrap();
    }
    let (a_old, a_new) = (
        enqueue_job("h_a", "greenhouse", 0, Some(&db)).unwrap(),
        enqueue_job("h_a", "greenhouse", 0, Some(&db)).unwrap(),
    );
    let (b_old, b_new) = (
        enqueue_job("h_b", "greenhouse", 0, Some(&db)).unwrap(),
        enqueue_job("h_b", "greenhouse", 0, Some(&db)).unwrap(),
    );
    for (id, st, c, u) in [
        (
            &a_old,
            "ready",
            "2026-12-01 10:00:00",
            "2026-12-01 12:00:00",
        ),
        (
            &a_new,
            "failed_retryable",
            "2026-12-01 11:00:00",
            "2026-12-01 11:00:00",
        ),
        (
            &b_old,
            "failed_permanent",
            "2026-12-01 10:00:00",
            "2026-12-01 12:00:00",
        ),
        (
            &b_new,
            "failed_retryable",
            "2026-12-01 11:00:00",
            "2026-12-01 11:00:00",
        ),
    ] {
        conn.execute(
            "UPDATE automation_jobs SET state = ?1, created_at = ?2, updated_at = ?3 WHERE id = ?4",
            [st, c, u, id.as_str()],
        )
        .unwrap();
    }
    // Simulate stale v10 latest_job_id and verify migration 11 selects the active older job.
    conn.execute("UPDATE dashboard_app_state SET latest_job_id = ?1, latest_job_state_lc = 'failed_retryable' WHERE app_id = 'h_a'", [&a_new]).unwrap();
    migration_11_fix_dashboard_flags_and_attempts(&conn).unwrap();

    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output;
    state.project_root = dir.path().to_path_buf();
    let app = build_cold_router(state);
    let h = &[("host", "localhost:8000")];

    let (_, _, list) = send(&app, "GET", "/api/applications?scope=all", h, None).await;
    let find = |id: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id)
            .unwrap()
            .clone()
    };
    let (row_a, row_b) = (find("h_a"), find("h_b"));
    assert_eq!(
        (row_a["job_id"].as_str(), row_a["job_state"].as_str()),
        (Some(a_old.as_str()), Some("ready"))
    );
    assert_eq!(
        (row_b["job_id"].as_str(), row_b["job_state"].as_str()),
        (Some(b_new.as_str()), Some("failed_retryable"))
    );

    // Requeue on h_a reuses a_old, matching the dashboard row.
    let (st, _, req) = send(
        &app,
        "POST",
        "/api/applications/h_a/apply",
        h,
        Some(json!({"mode": "assisted"})),
    )
    .await;
    assert_eq!(
        (st, req["job_id"].as_str()),
        (StatusCode::ACCEPTED, Some(a_old.as_str()))
    );

    // Save Notes + Mark Done succeeds for both histories using the dashboard's job_state.
    for (id, expected_js) in [("h_a", "ready"), ("h_b", "failed_retryable")] {
        let (_, _, saved) = send(
            &app,
            "POST",
            &format!("/api/applications/{id}/notes"),
            h,
            Some(json!({"notes": "note"})),
        )
        .await;
        let rev = saved["state_revision"].as_i64().unwrap();
        let (st, _, body) = send(&app, "POST", &format!("/api/applications/{id}/mark-done"), h, Some(json!({"expected_status": "pending", "expected_job_state": expected_js, "expected_revision": rev}))).await;
        assert_eq!(st, StatusCode::OK, "{id}: {body}");
    }

    // Applied status overrides old failed jobs in app counts, while funnel keeps job-level failures.
    let (_, _, after) = send(&app, "GET", "/api/applications?scope=all", h, None).await;
    assert_eq!(
        (
            after["counts"]["applied"].as_i64(),
            after["counts"]["failed"].as_i64()
        ),
        (Some(2), Some(0))
    );
    let (_, _, funnel) = send(&app, "GET", "/api/automation/funnel", h, None).await;
    assert_eq!(funnel["job_states"]["failed_retryable"], 2);
    assert_eq!(funnel["current_permanent_failures"], 1);

    // Duplicate-URL tracker updates require app_id and change only the targeted row.
    for id in ["dup_1", "dup_2"] {
        let mut rec = sample_record(id, "pending");
        rec.job_url = "https://example.test/jobs/dup".into();
        upsert_application(&rec, Some(&db)).unwrap();
    }
    let (st, _, _) = send(
        &app,
        "POST",
        "/api/tracker/update-status",
        h,
        Some(json!({"job_url": "https://example.test/jobs/dup", "status": "failed_permanent"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (st, _, _) = send(&app, "POST", "/api/tracker/update-status", h, Some(json!({"app_id": "dup_1", "job_url": "https://example.test/jobs/dup", "status": "failed_permanent"}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        get_application("dup_1", Some(&db)).unwrap().unwrap().status,
        "failed_permanent"
    );
    assert_eq!(
        get_application("dup_2", Some(&db)).unwrap().unwrap().status,
        "pending"
    );
    let (st, _, _) = send(
        &app,
        "POST",
        "/api/tracker/update-status",
        h,
        Some(json!({"app_id": "folder:applied:x", "status": "failed_permanent"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn tracker_mutations_decode_opaque_ids_once_and_reject_blank_ids() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ids.db");
    let url = "https://example.test/jobs/duplicate";
    for id in ["plain", " plain ", "db:x", "db:db:x"] {
        let mut row = sample_record(id, "pending");
        if id.starts_with("db:") {
            row.job_url = url.into();
        }
        upsert_application(&row, Some(&db)).unwrap();
    }
    let conn = get_connection(Some(&db)).unwrap();
    let revision = read_app_revision_on_conn(&conn, "db:x").unwrap().unwrap();
    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = dir.path().join("output");
    let app = build_cold_router(state);
    let h = &[("host", "localhost:8000")];
    let (status, _, body) = send(
        &app,
        "POST",
        "/api/tracker/requeue",
        h,
        Some(json!({"app_id": "db:db:x", "job_url": url, "expected_revision": revision})),
    )
    .await;
    assert_eq!(
        (status, &body["app_id"]),
        (StatusCode::OK, &json!("db:db:x")),
        "{body}"
    );
    let queued: String = conn
        .query_row("SELECT app_id FROM automation_jobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(queued, "db:x");

    for (id, expected) in [
        (" plain ", StatusCode::OK),
        ("db:db:x", StatusCode::OK),
        ("folder:applied:x", StatusCode::BAD_REQUEST),
        ("\u{feff}", StatusCode::BAD_REQUEST),
    ] {
        let (status, _, body) = send(
            &app,
            "POST",
            "/api/tracker/update-status",
            h,
            Some(json!({"app_id": id, "status": "failed"})),
        )
        .await;
        assert_eq!(status, expected, "{id:?}: {body}");
    }
    for (id, expected) in [
        ("plain", "pending"),
        (" plain ", "failed"),
        ("db:x", "failed"),
        ("db:db:x", "pending"),
    ] {
        assert_eq!(
            get_application(id, Some(&db)).unwrap().unwrap().status,
            expected,
            "{id:?}"
        );
    }
}

#[tokio::test]
async fn regenerate_cv_rejects_duplicate_url_before_loading_master() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("duplicate.db");
    let mut duplicate = sample_record("one", "pending");
    upsert_application(&duplicate, Some(&db)).unwrap();
    duplicate.id = "two".into();
    upsert_application(&duplicate, Some(&db)).unwrap();
    fs::create_dir(dir.path().join("data")).unwrap();
    fs::write(dir.path().join("data/master_resume.json"), "invalid JSON").unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = dir.path().join("output");
    state.project_root = dir.path().to_path_buf();
    let (status, _, body) = send(
        &build_cold_router(state),
        "POST",
        "/api/applications/one/regenerate-cv",
        &[("host", "localhost:8000")],
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(!dir.path().join("output").exists());
}

#[tokio::test]
async fn files_by_id_decodes_tracked_ids_once_and_rejects_folder_ids() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("files_by_id.db");
    let output = dir.path().join("output");
    for (id, folder, pdf) in [
        ("db:x", "pkg_db_x", b"%PDF-db-x".as_slice()),
        ("db:db:x", "pkg_db_db_x", b"%PDF-db-db-x".as_slice()),
        (
            "folder:pending:x",
            "pkg_folder_x",
            b"%PDF-folder-x".as_slice(),
        ),
    ] {
        let mut row = sample_record(id, "pending");
        row.folder_name = folder.into();
        row.job_url = format!("https://example.test/jobs/{folder}");
        upsert_application(&row, Some(&db)).unwrap();
        let pkg = output.join("applications").join(folder);
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("APPLY_HERE.txt"), &row.job_url).unwrap();
        fs::write(pkg.join("CV.pdf"), pdf).unwrap();
    }
    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    let app = build_cold_router(state);
    let get_bytes = |uri: &'static str| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("host", "localhost:8000")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            (status, bytes)
        }
    };

    let (st, body) = get_bytes("/files/by-id/db%3Adb%3Ax/CV.pdf").await;
    assert_eq!(
        (st, body.as_ref()),
        (StatusCode::OK, b"%PDF-db-x".as_slice())
    );
    let (st, body) = get_bytes("/files/by-id/db%3Afolder%3Apending%3Ax/CV.pdf").await;
    assert_eq!(
        (st, body.as_ref()),
        (StatusCode::OK, b"%PDF-folder-x".as_slice())
    );
    assert_eq!(
        get_bytes("/files/by-id/folder%3Apending%3Ax/CV.pdf")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_bytes("/files/by-id/%20/CV.pdf").await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn batch_apply_rejects_non_string_app_ids_without_queuing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("batch_apply.db");
    let mut row = sample_record("p1", "pending");
    row.job_url = "https://127.0.0.1/job".into();
    upsert_application(&row, Some(&db)).unwrap();
    set_runtime_pause(false, Some(&db)).unwrap();
    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = dir.path().join("output");
    let app = build_cold_router(state);

    for bad in [
        json!([123]),
        json!([null]),
        json!(["p1", true]),
        json!("p1"),
    ] {
        let (status, _, body) = send(
            &app,
            "POST",
            "/api/batch-apply",
            &[("host", "localhost:8000")],
            Some(json!({"app_ids": bad})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    let queued: i64 = get_connection(Some(&db))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM automation_jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn automation_and_prune_responses_encode_tracked_app_ids() {
    let _scan_guard = SCAN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("encoded_ids.db");
    let output = dir.path().join("output");

    let mut active = sample_record("db:x", "pending");
    active.folder_name = "active_pkg".into();
    active.job_url = "https://example.test/jobs/active".into();
    upsert_application(&active, Some(&db)).unwrap();

    let mut us = sample_record("folder:pending:us", "pending");
    us.folder_name = "us_pkg".into();
    us.job_url = "https://example.test/jobs/us".into();
    upsert_application(&us, Some(&db)).unwrap();
    let us_dir = output.join("applications/us_pkg");
    fs::create_dir_all(&us_dir).unwrap();
    fs::write(us_dir.join("APPLY_HERE.txt"), &us.job_url).unwrap();
    fs::write(
        us_dir.join("tailored_resume.json"),
        r#"{"job_location":"Austin, TX"}"#,
    )
    .unwrap();
    fs::write(us_dir.join("diagnostics.json"), r#"{"step":"ok"}"#).unwrap();

    let mut keep = sample_record("keep", "applied");
    keep.job_url = "https://example.test/jobs/dup".into();
    upsert_application(&keep, Some(&db)).unwrap();
    let mut dup = sample_record("db:dup", "pending");
    dup.job_url = "https://example.test/jobs/dup".into();
    upsert_application(&dup, Some(&db)).unwrap();

    let job_id = enqueue_job("db:x", "greenhouse", 5, Some(&db)).unwrap();
    let now = now_local_str();
    let conn = get_connection(Some(&db)).unwrap();
    conn.execute(
        "UPDATE automation_jobs SET state = 'claimed' WHERE id = ?1",
        [&job_id],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO automation_job_status (job_id, app_id, state, step, updated_at)
         VALUES (?1, 'db:x', 'claimed', 'fill', ?2)",
        [&job_id, &now],
    )
    .unwrap();
    drop(conn);
    record_event(
        Some(&job_id),
        Some("db:x"),
        "step_done",
        "INFO",
        "fill",
        "ok",
        None,
        Some(&db),
    )
    .unwrap();
    record_event(
        None,
        Some("folder:pending:us"),
        "note",
        "INFO",
        "init",
        "ok",
        None,
        Some(&db),
    )
    .unwrap();

    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    let app = build_cold_router(state);
    let h = &[("host", "localhost:8000")];

    let (st, _, status) = send(&app, "GET", "/api/automation/status", h, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(status["app_id"], "db:db:x");
    assert_eq!(status["active_job"]["app_id"], "db:db:x");

    let (st, _, app_status) = send(
        &app,
        "GET",
        "/api/automation/applications/db%3Adb%3Ax/status",
        h,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(app_status["app_id"], "db:db:x");
    assert_eq!(app_status["jobs"][0]["app_id"], "db:db:x");

    let (st, _, app_events) = send(
        &app,
        "GET",
        "/api/automation/applications/db%3Adb%3Ax/events",
        h,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(app_events["app_id"], "db:db:x");
    assert_eq!(app_events["events"][0]["app_id"], "db:db:x");

    let sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/automation/events?replay=true")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut stream = sse.into_body().into_data_stream();
    let _snapshot = stream.next().await.unwrap().unwrap();
    let chunk = String::from_utf8_lossy(&stream.next().await.unwrap().unwrap()).into_owned();
    assert!(chunk.contains(r#""app_id":"db:db:x""#), "{chunk}");
    assert!(
        chunk.contains(r#""app_id":"db:folder:pending:us""#),
        "{chunk}"
    );

    let (st, _, region) = send(
        &app,
        "POST",
        "/api/applications/prune-by-region",
        h,
        Some(json!({"region": "EMEA", "strict": true})),
    )
    .await;
    assert_eq!(
        (st, &region["ids"]),
        (StatusCode::OK, &json!(["db:folder:pending:us"]))
    );

    let (st, _, dupes) = send(&app, "POST", "/api/applications/prune-duplicates", h, None).await;
    assert_eq!((st, &dupes["ids"]), (StatusCode::OK, &json!(["db:db:dup"])));

    let (st, _, diag) = send(
        &app,
        "GET",
        "/api/applications/folder%3Apending%3Aus_pkg/diagnostics",
        h,
        None,
    )
    .await;
    assert_eq!(
        (st, &diag["app_id"]),
        (StatusCode::OK, &json!("folder:pending:us_pkg"))
    );
    let (st, _, diag) = send(
        &app,
        "GET",
        "/api/applications/db%3Afolder%3Apending%3Aus/diagnostics",
        h,
        None,
    )
    .await;
    assert_eq!(
        (st, &diag["app_id"]),
        (StatusCode::OK, &json!("db:folder:pending:us"))
    );
}
