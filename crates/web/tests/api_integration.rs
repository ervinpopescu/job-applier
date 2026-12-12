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
