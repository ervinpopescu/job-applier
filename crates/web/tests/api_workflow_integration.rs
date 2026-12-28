use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use job_applier_core::db::{init_db, list_applications, upsert_application, ApplicationRecord};
use job_applier_core::queue::enqueue_notification;
use job_applier_core::utils::now_local_str;
use job_applier_web::routes::{build_router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "localhost:8000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn application_notification_and_takeover_routes_work_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("web_workflow.db");
    init_db(Some(&db)).unwrap();
    let folder_name = format!("route-test-{}", uuid::Uuid::new_v4());
    let now = now_local_str();
    upsert_application(
        &ApplicationRecord {
            id: "route-app".into(),
            company: "Acme".into(),
            title: "Rust Developer".into(),
            job_url: "https://example.com/job/1".into(),
            platform: "example".into(),
            status: "pending".into(),
            submission_type: "manual".into(),
            folder_name: folder_name.clone(),
            cv_filename: "cv.pdf".into(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now.clone(),
            updated_at: now,
        },
        Some(&db),
    )
    .unwrap();
    let output = dir.path().join("output");
    let app_folder = output.join("applications").join(&folder_name);
    std::fs::create_dir_all(&app_folder).unwrap();
    std::fs::write(
        app_folder.join("APPLY_HERE.txt"),
        "https://example.com/job/1",
    )
    .unwrap();
    enqueue_notification(
        "system",
        "Test notification",
        "Notification route test",
        "normal",
        "INFO",
        None,
        None,
        None,
        None,
        Some(&db),
    )
    .unwrap();
    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output.clone();
    let app = build_router(state);

    let (status, listed) = call(&app, "GET", "/api/applications?filter=all", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["items"][0]["id"], "route-app");
    let (status, fetched) = call(&app, "GET", "/api/applications/route-app", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["id"], "route-app");

    let (status, updated) = call(
        &app,
        "POST",
        "/api/applications/route-app/update-cover-letter",
        json!({"cover_letter": "A short test letter"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(updated["status"].as_str().is_some());
    let letter = output
        .join("applications")
        .join(&folder_name)
        .join("cover_letter.txt");
    assert_eq!(
        std::fs::read_to_string(&letter).unwrap(),
        "A short test letter"
    );

    let rev = listed["items"][0]["state_revision"].as_i64().unwrap();
    let (status, marked) = call(
        &app,
        "POST",
        "/api/applications/route-app/mark-done",
        json!({"expected_revision": rev}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(marked["status"], "success");
    assert_eq!(
        marked["message"],
        format!("Moved to applied: {folder_name}")
    );
    assert!(output.join("applied").join(&folder_name).is_dir());
    assert_eq!(
        list_applications(None, Some(&db)).unwrap()[0].status,
        "applied"
    );

    let (status, notifications) = call(&app, "GET", "/api/notifications", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let notification_id = notifications["notifications"][0]["notification_id"]
        .as_str()
        .unwrap();
    let (status, acked) = call(
        &app,
        "POST",
        &format!("/api/notifications/{notification_id}/ack"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(acked["acknowledged"], true);

    let (status, status_body) =
        call(&app, "GET", "/api/automation/takeover/status", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(status_body.is_object());
    let (status, claimed) = call(
        &app,
        "POST",
        "/api/automation/takeover/claim",
        json!({"owner": "route-test", "lease_seconds": 120}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(claimed["claimed"], true);
    let (status, renewed) = call(
        &app,
        "POST",
        "/api/automation/takeover/renew",
        json!({"owner": "route-test", "lease_seconds": 120}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renewed["renewed"], true);
    let (status, _) = call(
        &app,
        "POST",
        "/api/automation/takeover/resume",
        json!({"owner": "not-the-owner"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&app, "POST", "/api/automation/resume", Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, resumed) = call(
        &app,
        "POST",
        "/api/automation/takeover/resume",
        json!({"owner": "route-test", "current_url": "https://evil.example/"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed["resumed"], true);

    let (status, dismissed) =
        call(&app, "DELETE", "/api/applications/route-app", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dismissed["status"], "success");
    assert_eq!(
        dismissed["message"],
        "Application dismissed and removed from queue"
    );
    let applications = list_applications(None, Some(&db)).unwrap();
    assert_eq!(applications.len(), 1);
    assert_eq!(applications[0].status, "dismissed");
    assert!(!app_folder.exists());
}
