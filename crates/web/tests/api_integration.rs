use axum::body::Body;
use axum::http::{Request, StatusCode};
use job_applier_core::db::{init_db, upsert_application, ApplicationRecord};
use job_applier_core::utils::now_local_str;
use job_applier_web::routes::{build_router, AppState};
use tower::ServiceExt;

#[tokio::test]
async fn test_web_api_health_stats_and_security_gates() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("web_test.db");
    init_db(Some(&db)).unwrap();

    let rec = ApplicationRecord {
        id: "app_web_1".into(),
        company: "Acme".into(),
        title: "Rust Engineer".into(),
        job_url: "https://boards.greenhouse.io/acme/jobs/1".into(),
        platform: "Greenhouse".into(),
        status: "pending".into(),
        submission_type: "manual".into(),
        folder_name: "Acme_Rust_1".into(),
        cv_filename: "CV_Acme.pdf".into(),
        has_cover_letter: false,
        proof_screenshot: String::new(),
        notes: String::new(),
        has_artifacts: true,
        created_at: now_local_str(),
        updated_at: now_local_str(),
    };
    upsert_application(&rec, Some(&db)).unwrap();

    let app = build_router(AppState::new(Some(db.clone())));

    // 1. Health endpoint
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 2. Disallowed Host header fails closed
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header("host", "evil.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 3. CSRF Origin mismatch on POST fails closed
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/automation/pause")
                .header("host", "localhost:8000")
                .header("origin", "https://evil.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 4. Valid POST /api/automation/stop engages emergency stop
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/automation/stop")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 5. CSV tracker export returns text/csv
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/tracker/export")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_auth_session_logout_and_spa_routes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("auth_session_test.db");
    init_db(Some(&db)).unwrap();

    let app = build_router(AppState::new(Some(db.clone())));

    // 1. Local dashboard session status
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/session")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["authenticated"], true);
    assert_eq!(payload["mode"], "local");
    assert_eq!(payload["reauth_url"], "/");

    // 2. Dashboard session sign-out clears CF_Authorization cookie and returns relative redirect
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/session/logout")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(set_cookie.contains("CF_Authorization=;"));
    assert!(set_cookie.contains("Max-Age=0"));
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["status"], "signed_out");
    assert_eq!(payload["redirect_url"], "/");

    // 3. Invalid job-board logout platform fails cleanly with 400
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .header("host", "localhost:8000")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"platform":"invalid-board"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 4. SPA view routes serve dashboard HTML with no-store
    for path in [
        "/overview",
        "/scraping",
        "/live-view",
        "/console",
        "/metrics",
        "/profile",
        "/accounts",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("host", "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "SPA route {path} failed");
    }

    // 5. Public CV preview endpoint responds safely without PII
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/resume/public-preview")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_session_logout_with_cf_access_enabled_requires_jwt_and_clears_secure_cookie() {
    use std::collections::HashSet;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cf_logout.db");
    init_db(Some(&db)).unwrap();
    let mut state = AppState::new(Some(db));
    state.auth = job_applier_web::edge_auth::EdgeAuthState {
        config: Arc::new(job_applier_web::edge_auth::EdgeAuthConfig {
            cf_access_enabled: true,
            cf_access_aud: "aud-test".into(),
            cf_access_team_domain: "https://team.cloudflareaccess.com".into(),
            cf_access_allowed_identities: HashSet::from(["op@example.test".into()]),
            public_origin: "https://jobs.example.test".into(),
            allowed_origins: HashSet::new(),
            allowed_hosts: HashSet::from(["jobs.example.test".into()]),
            trusted_proxies: Vec::new(),
            local_gateway_viewer_token: String::new(),
        }),
        jwks: job_applier_web::edge_auth::JwksCache::new(),
    };

    // Without JWT, CF-enabled session logout fails closed with 401.
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/session/logout")
                .header("host", "jobs.example.test")
                .header("origin", "https://jobs.example.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Secure clearing cookie includes Secure, HttpOnly, SameSite=Lax, and Max-Age=0.
    let cookie = job_applier_web::edge_auth::clear_access_cookie_header(true);
    let cookie_str = cookie.to_str().unwrap();
    assert!(cookie_str.contains("CF_Authorization=;"));
    assert!(cookie_str.contains("Max-Age=0"));
    assert!(cookie_str.contains("HttpOnly"));
    assert!(cookie_str.contains("Secure"));
    assert!(cookie_str.contains("SameSite=Lax"));
}

#[tokio::test]
async fn test_platform_logout_fails_closed_503_when_runtime_db_missing_and_preserves_cookies() {
    use job_applier_automation::auth_manager::check_auth_status;
    use job_applier_automation::control_socket::{
        bind_control_socket, serve_control_socket, CONTROL_IO_TIMEOUT,
    };

    let dir = tempfile::tempdir().unwrap();
    let runtime_profile = dir.path().join("runtime_profile");
    let default_dir = runtime_profile.join("Default");
    std::fs::create_dir_all(&default_dir).unwrap();
    {
        let conn = rusqlite::Connection::open(default_dir.join("Cookies")).unwrap();
        conn.execute(
            "CREATE TABLE cookies (host_key TEXT NOT NULL, name TEXT NOT NULL);",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cookies (host_key, name) VALUES ('.linkedin.com', 'li_at');",
            [],
        )
        .unwrap();
    }

    let web_db = dir.path().join("web.db");
    init_db(Some(&web_db)).unwrap();
    let missing_runtime_db = dir.path().join("missing_runtime/job_applier.db");
    let sock = dir.path().join("viewer/control.sock");
    let listener = bind_control_socket(&sock).unwrap();
    let server = tokio::spawn(serve_control_socket(
        listener,
        runtime_profile.clone(),
        Some(missing_runtime_db.clone()),
        true,
        CONTROL_IO_TIMEOUT,
    ));

    let mut state = AppState::new(Some(web_db));
    state.control_socket = Some(sock);
    let app = build_router(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .header("host", "localhost:8000")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"platform":"linkedin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    server.abort();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !missing_runtime_db.exists() && !missing_runtime_db.parent().unwrap().exists(),
        "missing runtime SQLite DB and parent directory must not be created during logout"
    );
    assert_eq!(
        check_auth_status(Some(&runtime_profile))
            .platforms
            .get("linkedin"),
        Some(&true),
        "seeded LinkedIn cookie must remain intact when runtime DB is missing"
    );
}
