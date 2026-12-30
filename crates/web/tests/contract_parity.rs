use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use base64::Engine;
use futures_util::StreamExt;
use ipnet::IpNet;
use job_applier_core::db::{
    get_connection, init_db, list_applications, upsert_application, ApplicationRecord,
};
use job_applier_core::queue::{ack_notification, enqueue_job, enqueue_notification};
use job_applier_core::sync::export_bundle;
use job_applier_core::utils::now_local_str;
use job_applier_web::edge_auth::{EdgeAuthConfig, EdgeAuthState, JwksCache, SessionExpiry};
use job_applier_web::routes::{build_router, AppState};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read};
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn multipart_file(boundary: &str, filename: &str, content_type: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn record(id: &str, status: &str) -> ApplicationRecord {
    let now = now_local_str();
    ApplicationRecord {
        id: id.into(),
        company: format!("Company {id}"),
        title: "Rust Engineer".into(),
        job_url: format!("https://example.test/jobs/{id}"),
        platform: "Generic".into(),
        status: status.into(),
        submission_type: "manual".into(),
        folder_name: id.into(),
        cv_filename: "resume.pdf".into(),
        has_cover_letter: false,
        proof_screenshot: String::new(),
        notes: String::new(),
        has_artifacts: true,
        created_at: now.clone(),
        updated_at: now,
    }
}

#[tokio::test]
async fn frontend_assets_serve_from_runtime_root_with_gateway_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("frontend/dist/frontend/browser");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(
        dist.join("index.html"),
        "<html><base href=\"/\">runtime frontend</html>",
    )
    .unwrap();
    std::fs::write(dist.join("main.js"), "console.log('runtime asset');").unwrap();

    let mut state = AppState::new(None);
    state.project_root = dir.path().to_path_buf();
    let app = build_router(state);
    for path in ["/", "/job-applier/"] {
        let response = app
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
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let expected = if path == "/job-applier/" {
            b"<html><base href=\"/job-applier/\">runtime frontend</html>".as_slice()
        } else {
            b"<html><base href=\"/\">runtime frontend</html>".as_slice()
        };
        assert_eq!(&body[..], expected, "{path}");
    }
    for path in ["/main.js", "/job-applier/main.js"] {
        let response = app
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
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"console.log('runtime asset');", "{path}");
    }
}

#[tokio::test]
async fn application_list_and_detail_match_frontend_contract() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("contract.db");
    init_db(Some(&db)).unwrap();
    upsert_application(&record("app_one", "filled_only"), Some(&db)).unwrap();
    upsert_application(&record("app_two", "dismissed"), Some(&db)).unwrap();
    let now = now_local_str();
    get_connection(Some(&db))
        .unwrap()
        .execute(
            "INSERT INTO automation_jobs (id, app_id, state, lease_owner, checkpoint, attempt_count, error_message, created_at, updated_at) VALUES ('job-one', 'app_one', 'MANUAL_TAKEOVER', 'worker-one', 'form', 2, 'requires review', ?1, ?1)",
            [&now],
        )
        .unwrap();
    get_connection(Some(&db))
        .unwrap()
        .execute(
            "INSERT INTO application_attempts (id, job_id, app_id, attempt_number, outcome, created_at) VALUES ('attempt-one', 'job-one', 'app_one', 2, 'unknown_question', ?1)",
            [&now],
        )
        .unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = dir.path().join("output");
    let app = build_router(state);

    let (status, list) = get_json(&app, "/api/applications?filter=all").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["total"], 1);
    assert_eq!(list["scope"], "all");
    assert_eq!(list["counts"]["queued"], 1);
    assert_eq!(list["counts"]["action_required"], 1);
    assert_eq!(list["counts"]["skipped"], 1);
    assert!(list["items"].is_array());
    let item = &list["items"][0];
    assert_eq!(item["job_id"], "job-one");
    assert_eq!(item["job_state"], "MANUAL_TAKEOVER");
    assert_eq!(item["lease_owner"], "worker-one");
    assert_eq!(item["retry_count"], 2);
    assert_eq!(item["checkpoint"], "form");
    assert_eq!(item["attempt_status"], "unknown_question");
    assert_eq!(item["error_message"], "requires review");
    for key in [
        "id",
        "company",
        "title",
        "job_url",
        "platform",
        "status",
        "submission_type",
        "cv_filename",
        "has_cover_letter",
        "cover_letter_preview",
        "pdf_url",
        "created_at",
        "automation_state",
        "job_state",
        "job_id",
        "lease_owner",
        "retry_count",
        "checkpoint",
        "attempt_status",
        "error_message",
        "folder_name",
        "has_artifacts",
    ] {
        assert!(item.get(key).is_some(), "missing item key {key}");
    }
    let (status, detail) = get_json(&app, "/api/applications/app_one").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], "app_one");
    assert_eq!(detail["has_artifacts"], false);
}

#[tokio::test]
async fn application_detail_ignores_saved_legacy_bookmarklet() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("bookmarklet.db");
    let mut application = record("legacy-bookmarklet", "pending");
    application.folder_name = "legacy-folder".into();
    upsert_application(&application, Some(&db)).unwrap();
    let output = dir.path().join("output");
    let folder = output.join("applications/legacy-folder");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("APPLY_HERE.txt"), &application.job_url).unwrap();
    std::fs::write(
        folder.join("autofill_bookmarklet.txt"),
        "javascript:LEGACY_UNSAFE_SUBMIT_MARKER",
    )
    .unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    let app = build_router(state);

    let (status, detail) = get_json(&app, "/api/applications/legacy-bookmarklet").await;

    assert_eq!(status, StatusCode::OK);
    let bookmarklet = detail["bookmarklet"].as_str().unwrap();
    assert!(bookmarklet.starts_with("javascript:"));
    assert!(!bookmarklet.contains("LEGACY_UNSAFE_SUBMIT_MARKER"));
}

#[tokio::test]
async fn applications_list_falls_back_to_legacy_artifact_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.db");
    init_db(Some(&db)).unwrap();
    let folder = dir.path().join("output/applications/Acme_Role_2026");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("APPLY_HERE.txt"), "https://example.test/legacy").unwrap();
    std::fs::write(folder.join("CV_resume.pdf"), b"pdf").unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = dir.path().join("output");
    let app = build_router(state);

    let (status, list) = get_json(&app, "/api/applications?queue_only=false&limit=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["scope"], "legacy_inventory");
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["company"], "Acme");
    assert_eq!(list["items"][0]["title"], "Role");
    assert_eq!(
        list["items"][0]["pdf_url"],
        "/files/applications/Acme_Role_2026/CV_resume.pdf"
    );
    let (status, explicit_legacy) =
        get_json(&app, "/api/applications?filter=legacy_inventory").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(explicit_legacy["total"], 0);
    assert!(explicit_legacy["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn import_route_accepts_zip_bundle_and_reports_python_shape() {
    let source = tempfile::tempdir().unwrap();
    let source_db = source.path().join("source.db");
    init_db(Some(&source_db)).unwrap();
    upsert_application(&record("imported-app", "pending"), Some(&source_db)).unwrap();
    let artifact = source
        .path()
        .join("output/applications/imported-app/resume.pdf");
    std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    std::fs::write(
        artifact.parent().unwrap().join("APPLY_HERE.txt"),
        "https://example.test/jobs/imported-app",
    )
    .unwrap();
    std::fs::write(&artifact, b"imported resume").unwrap();
    let bundle = source.path().join("backup.zip");
    export_bundle(&bundle, Some(&source_db), Some(source.path())).unwrap();

    let destination = tempfile::tempdir().unwrap();
    let destination_db = destination.path().join("destination.db");
    init_db(Some(&destination_db)).unwrap();
    let mut state = AppState::new(Some(destination_db.clone()));
    state.output_dir = destination.path().join("output");
    let app = build_router(state);
    let boundary = "contract-import-boundary";
    let body = multipart_file(
        boundary,
        "backup.zip",
        "application/zip",
        &std::fs::read(bundle).unwrap(),
    );
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/import")
                .header("host", "localhost:8000")
                .header("origin", "http://localhost:8000")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["status"], "success");
    assert_eq!(body["warning"], Value::Null);
    assert_eq!(body["report"]["imported_applications"], 2);
    assert_eq!(body["report"]["merged_db_records"], 1);
    assert_eq!(
        std::fs::read(
            destination
                .path()
                .join("output/applications/imported-app/resume.pdf")
        )
        .unwrap(),
        b"imported resume"
    );
    assert_eq!(
        list_applications(None, Some(&destination_db))
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn import_route_rejects_non_zip_filename_with_python_detail() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = AppState::new(None);
    state.output_dir = dir.path().join("output");
    let app = build_router(state);
    let boundary = "contract-import-boundary";
    let body = multipart_file(boundary, "backup.txt", "text/plain", b"nope");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/import")
                .header("host", "localhost:8000")
                .header("origin", "http://localhost:8000")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["detail"], "Only .zip backup bundles are supported.");

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/import")
                .header("host", "localhost:8000")
                .header("origin", "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["detail"], "CSRF origin mismatch");
}

#[tokio::test]
async fn import_route_returns_python_failure_report_for_invalid_zip() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = AppState::new(None);
    state.output_dir = dir.path().join("output");
    let app = build_router(state);
    let boundary = "contract-import-boundary";
    let body = multipart_file(boundary, "broken.zip", "application/zip", b"not a zip");
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/import")
                .header("host", "localhost:8000")
                .header("origin", "http://localhost:8000")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["status"], "failed");
    assert_eq!(body["report"]["status"], "failed");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .starts_with("Database merge from backup bundle failed:"));
}

#[tokio::test]
async fn files_serve_application_and_applied_roots_safely() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("files.db");
    init_db(Some(&db)).unwrap();
    let mut application = record("legacy-app", "pending");
    application.folder_name = "stored-folder".into();
    upsert_application(&application, Some(&db)).unwrap();
    let output = dir.path().join("output");
    let app_folder = output.join("applications/stored-folder");
    std::fs::create_dir_all(&app_folder).unwrap();
    std::fs::write(app_folder.join("APPLY_HERE.txt"), &application.job_url).unwrap();
    std::fs::write(app_folder.join("resume.pdf"), b"resume bytes").unwrap();
    for name in ["active.html", "active.svg", "active.xml", "active.js"] {
        std::fs::write(app_folder.join(name), b"<script>alert(1)</script>").unwrap();
    }
    let applied = output.join("applied");
    std::fs::create_dir_all(&applied).unwrap();
    std::fs::write(applied.join("tracker.csv"), b"company,title\n").unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, app_folder.join("escape")).unwrap();

    let mut state = AppState::new(Some(db));
    state.output_dir = output;
    let app = build_router(state);
    // Authenticated files must never be shared-cacheable, whatever the extension.
    for uri in [
        "/files/by-id/legacy-app/active.js",
        "/files/applications/stored-folder/active.js",
        "/files/applied/tracker.csv",
    ] {
        let request = Request::builder()
            .uri(uri)
            .header("host", "localhost:8000")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let cache = response.headers().get("cache-control");
        assert!(
            cache.is_none_or(|v| !v.to_str().unwrap().contains("public")),
            "{uri}: {cache:?}"
        );
    }
    for (uri, content_type, expected) in [
        (
            "/files/by-id/legacy-app/resume.pdf",
            "application/pdf",
            b"resume bytes".as_slice(),
        ),
        (
            "/files/applications/stored-folder/resume.pdf",
            "application/pdf",
            b"resume bytes".as_slice(),
        ),
        (
            "/files/applied/tracker.csv",
            "text/csv; charset=utf-8",
            b"company,title\n".as_slice(),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        assert_eq!(response.headers()["content-type"], content_type, "{uri}");
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            expected
        );
    }

    for uri in [
        "/files/applications/%2e%2e/secret.txt",
        "/files/applications/%2Ftmp%2Fsecret.txt",
        "/files/by-id/legacy-app/escape/secret.txt",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["detail"],
            "Not Found"
        );
    }

    let missing = get_json(&app, "/files/by-id/legacy-app/missing.pdf").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(missing.1["detail"], "Not Found");

    for extension in ["html", "svg", "xml", "js"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/files/by-id/legacy-app/active.{extension}"))
                    .header("host", "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-disposition"], "attachment");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }
    let inline = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/files/by-id/legacy-app/resume.pdf")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inline.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        inline.headers()["content-security-policy"],
        "default-src 'none'; sandbox"
    );

    #[cfg(unix)]
    {
        let symlinked_output = dir.path().join("symlinked-output");
        std::fs::create_dir_all(outside.join("stored-folder")).unwrap();
        std::fs::write(outside.join("stored-folder/secret.txt"), b"secret").unwrap();
        std::fs::create_dir_all(&symlinked_output).unwrap();
        std::os::unix::fs::symlink(&outside, symlinked_output.join("applications")).unwrap();
        let mut state = AppState::new(None);
        state.output_dir = symlinked_output;
        let symlinked_app = build_router(state);
        let response = symlinked_app
            .oneshot(
                Request::builder()
                    .uri("/files/applications/legacy-app/secret.txt")
                    .header("host", "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn tracker_synthesizes_applied_folder_records() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("contract.db");
    init_db(Some(&db)).unwrap();
    upsert_application(&record("app_one", "filled_only"), Some(&db)).unwrap();
    let applied = dir.path().join("output/applied/Example_Role_1");
    std::fs::create_dir_all(&applied).unwrap();
    std::fs::write(
        applied.join("APPLY_HERE.txt"),
        "https://example.test/jobs/applied",
    )
    .unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = dir.path().join("output");
    let app = build_router(state);

    let (status, tracker) = get_json(&app, "/api/tracker").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tracker["total"], 2);
    assert_eq!(tracker["stats"]["total_records"], 1);
    let applied = tracker["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["folder_name"] == "Example_Role_1")
        .unwrap();
    assert_eq!(applied["company"], "Example");
    assert_eq!(applied["title"], "Role");
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["submission_type"], "folder_applied");
}

#[tokio::test]
async fn stats_automation_notifications_tracker_and_files_have_contract_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("contract.db");
    init_db(Some(&db)).unwrap();
    upsert_application(&record("app_one", "filled_only"), Some(&db)).unwrap();
    get_connection(Some(&db))
        .unwrap()
        .execute(
            "INSERT INTO automation_events (event_type, level, step, message, details_json, created_at) VALUES ('fixture-event', 'INFO', 'seed', 'token=secret at https://example.test/apply person@example.test', '{\"reason\":\"safe\",\"token\":\"private\"}', '2026-12-05 13:25:49')",
            [],
        )
        .unwrap();
    let app = build_router(AppState::new(Some(db)));
    for (uri, keys) in [
        (
            "/api/stats",
            vec![
                "pending",
                "applied_folders",
                "applied",
                "tracker",
                "db",
                "queue",
                "pipeline",
            ],
        ),
        (
            "/api/automation/status",
            vec![
                "active_job",
                "browser_active",
                "browser_is_closed",
                "browser_job_id",
                "details",
                "is_active",
                "is_paused",
                "is_stopped",
                "is_waiting_for_code",
                "level",
                "message",
                "progress_pct",
                "queue",
                "started_at",
                "step",
                "updated_at",
            ],
        ),
        ("/api/automation/funnel", vec!["jobs_tracked"]),
        ("/api/notifications", vec!["notifications"]),
        ("/api/tracker", vec!["records", "total"]),
    ] {
        let (status, body) = get_json(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        for key in keys {
            assert!(body.get(key).is_some(), "{uri} missing {key}: {body}");
        }
    }
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/files/applications/missing/resume.pdf")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/automation/events?replay=true")
                .header("host", "localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-cache");
    assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    let mut body = response.into_body().into_data_stream();
    let snapshot = body.next().await.unwrap().unwrap();
    let snapshot = String::from_utf8_lossy(&snapshot);
    assert!(snapshot.contains("event: snapshot"));
    assert!(snapshot.contains("\"total_jobs\":0"));
    let event = body.next().await.unwrap().unwrap();
    let event = String::from_utf8_lossy(&event);
    assert!(event.contains("event: fixture-event"));
    assert!(event.contains("[redacted] at [url] [email]"));
    assert!(event.contains("\"details\":{\"reason\":\"safe\"}"));
    assert!(!event.contains("private"));
}

#[tokio::test]
async fn automation_event_stream_resumes_from_last_event_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("events.db");
    init_db(Some(&db)).unwrap();
    let connection = get_connection(Some(&db)).unwrap();
    upsert_application(&record("snapshot-app", "pending"), Some(&db)).unwrap();
    connection
        .execute(
            "INSERT INTO automation_jobs (id, app_id, state, created_at, updated_at) VALUES ('snapshot-job', 'snapshot-app', 'ready', '2026-12-05 13:25:49', '2026-12-05 13:25:49')",
            [],
        )
        .unwrap();
    for (notification_id, acknowledged) in [("unread", 0), ("read", 1)] {
        connection
            .execute(
                "INSERT INTO notifications (notification_id, category, title, message, acknowledged, created_at) VALUES (?1, 'info', 'Snapshot', 'Snapshot notification', ?2, '2026-12-05 13:25:49')",
                (notification_id, acknowledged),
            )
            .unwrap();
    }
    for (message, created_at) in [
        ("First", "2026-12-05 13:25:49"),
        ("Second", "2026-12-05 13:25:50"),
    ] {
        connection
            .execute(
                "INSERT INTO automation_events (event_type, level, step, message, details_json, created_at) VALUES ('fixture-event', 'INFO', 'seed', ?1, '{}', ?2)",
                [message, created_at],
            )
            .unwrap();
    }
    let app = build_router(AppState::new(Some(db)));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/automation/events")
                .header("host", "localhost:8000")
                .header("last-event-id", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let snapshot = body.next().await.unwrap().unwrap();
    let snapshot = String::from_utf8_lossy(&snapshot);
    let snapshot =
        serde_json::from_str::<Value>(snapshot.split_once("data: ").unwrap().1.trim()).unwrap();
    assert_eq!(snapshot["latest_event_id"], 2);
    assert_eq!(snapshot["queue"]["ready"], 1);
    assert_eq!(snapshot["queue"]["total_jobs"], 1);
    assert_eq!(snapshot["unread_notifications"], 1);
    assert_eq!(snapshot["notifications_latest_id"], 2);
    let event = body.next().await.unwrap().unwrap();
    let event = String::from_utf8_lossy(&event);
    assert!(event.contains("id: 2\nevent: fixture-event"));
    assert!(event.contains("Second"));
    assert!(!event.contains("First"));
}

#[tokio::test]
async fn automation_event_stream_emits_expiry_for_authenticated_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("expiry.db");
    init_db(Some(&db)).unwrap();
    let app = build_router(AppState::new(Some(db)));
    let mut request = Request::builder()
        .uri("/api/automation/events")
        .header("host", "localhost:8000")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(SessionExpiry(0));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let snapshot = body.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&snapshot).contains("event: snapshot"));
    let expired = body.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&expired).contains("event: expired"));
    assert!(body.next().await.is_none());
}

#[tokio::test]
async fn notifications_support_cursor_and_unread_filters() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("notifications.db");
    init_db(Some(&db)).unwrap();
    let first = enqueue_notification(
        "system",
        "Read",
        "Already acknowledged",
        "normal",
        "info",
        None,
        None,
        None,
        None,
        Some(&db),
    )
    .unwrap();
    let second = enqueue_notification(
        "system",
        "Unread",
        "Newest notification",
        "normal",
        "info",
        None,
        None,
        None,
        None,
        Some(&db),
    )
    .unwrap();
    ack_notification(&first, Some(&db)).unwrap();
    let first_id: i64 = get_connection(Some(&db))
        .unwrap()
        .query_row(
            "SELECT id FROM notifications WHERE notification_id = ?1",
            [&first],
            |row| row.get(0),
        )
        .unwrap();
    let app = build_router(AppState::new(Some(db)));

    let (status, page) = get_json(
        &app,
        &format!("/api/notifications?after={first_id}&unread_only=true&limit=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], 2);
    assert_eq!(page["unread_count"], 1);
    assert_eq!(page["notifications"].as_array().unwrap().len(), 1);
    assert_eq!(page["notifications"][0]["notification_id"], second);
    assert_eq!(page["notifications"][0]["details"], json!({}));
}

#[tokio::test]
async fn python_goldens_match_rust_responses() {
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../contract/fixtures/python-goldens.json"
    ))
    .unwrap();
    let divergences: Value = serde_json::from_str(include_str!(
        "../../../contract/intentional-divergences.json"
    ))
    .unwrap();
    let mut used_divergences = HashSet::new();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("contract.db");
    init_db(Some(&db)).unwrap();
    upsert_application(&record("app_one", "filled_only"), Some(&db)).unwrap();
    upsert_application(&record("app_two", "dismissed"), Some(&db)).unwrap();
    get_connection(Some(&db))
        .unwrap()
        .execute(
            "INSERT OR IGNORE INTO processed_jobs (job_url, app_id, processed_at) SELECT job_url, id, updated_at FROM applications",
            [],
        )
        .unwrap();
    get_connection(Some(&db))
        .unwrap()
        .execute(
            "INSERT INTO notifications (notification_id, category, severity, title, message, details_json, acknowledged, acknowledged_at, created_at) VALUES ('contract-read', 'system', 'info', 'Read notification', 'Already acknowledged', '{}', 1, '2026-12-05 13:25:49', '2026-12-05 13:25:49'), ('contract-unread', 'system', 'warning', 'Unread notification', 'Needs attention', '{}', 0, NULL, '2026-12-05 13:25:50')",
            [],
        )
        .unwrap();
    get_connection(Some(&db))
        .unwrap()
        .execute(
            "UPDATE applications SET updated_at = '2026-12-05 13:25:49' WHERE id = 'app_one'",
            [],
        )
        .unwrap();
    let output = dir.path().join("output");
    std::fs::create_dir_all(output.join("applications/app_one")).unwrap();
    std::fs::create_dir_all(output.join("applied")).unwrap();
    std::fs::write(
        output.join("applications/app_one/resume.pdf"),
        b"%PDF-1.4 contract fixture",
    )
    .unwrap();
    std::fs::write(
        output.join("applications/app_one/APPLY_HERE.txt"),
        "https://example.test/jobs/app_one",
    )
    .unwrap();
    std::fs::write(
        output.join("applied/contract tracker.csv"),
        "Company,Title,Status\nExample,Engineer,Applied\n",
    )
    .unwrap();
    let mut state = AppState::new(Some(db.clone()));
    state.output_dir = output;
    let app = build_router(state);
    let pending: Value =
        serde_json::from_str(include_str!("../../../contract/pending-fixtures.json")).unwrap();
    let pending: std::collections::HashMap<&str, &str> = pending["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["fixture"].as_str().unwrap(),
                entry["reason"].as_str().unwrap(),
            )
        })
        .collect();
    let mut failures = Vec::new();

    for fixture in fixtures["fixtures"].as_array().unwrap() {
        let method = fixture["method"].as_str().unwrap();
        let path = fixture["path"].as_str().unwrap();
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8000")
            .header("origin", "http://localhost:8000");
        let name = fixture["name"].as_str().unwrap();
        let injected = (name == "post_api_applications_app_one_mark-done").then(|| {
            let rev = job_applier_core::dashboard_index::read_app_revision_on_conn(
                &get_connection(Some(&db)).unwrap(),
                "app_one",
            )
            .unwrap()
            .unwrap();
            json!({"expected_revision": rev})
        });
        let body = injected
            .as_ref()
            .or_else(|| fixture.get("requestBody").filter(|v| !v.is_null()));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request_body = body.map_or_else(Vec::new, |v| serde_json::to_vec(v).unwrap());
        let response = app
            .clone()
            .oneshot(builder.body(Body::from(request_body)).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if status != fixture["status"].as_u64().unwrap() as u16 {
            failures.push((
                name.to_owned(),
                format!("status expected {}, got {status}", fixture["status"]),
            ));
            continue;
        }
        if fixture["kind"] == "binary" {
            let expected = base64::engine::general_purpose::STANDARD
                .decode(fixture["body_b64"].as_str().unwrap())
                .unwrap();
            if let Some(diff) = zip_diff(
                &expected,
                &bytes,
                fixture,
                &divergences,
                &mut used_divergences,
            ) {
                failures.push((name.to_owned(), diff));
            }
            continue;
        }
        if fixture["kind"] == "json" {
            let mut actual: Value = match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(error) => {
                    failures.push((
                        name.to_owned(),
                        format!(
                            "invalid JSON response: {error}; body={}",
                            String::from_utf8_lossy(&bytes)
                        ),
                    ));
                    continue;
                }
            };
            let mut volatile_fields = fixture["volatileFields"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut expected_override: Option<Value> = None;
            for divergence in divergences["divergences"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["fixture"].as_str() == Some(name))
            {
                let path = divergence["json_path"].as_str().unwrap();
                let key = format!("{name}:{path}");
                if !used_divergences.insert(key.clone()) {
                    failures.push((
                        name.to_owned(),
                        format!("duplicate intentional divergence {key}"),
                    ));
                    continue;
                }
                if let Some(overlay_name) = divergence["openapi_overlay"].as_str() {
                    if overlay_name != "rust-openapi-extensions.json" {
                        failures.push((
                            name.to_owned(),
                            format!("unsupported openapi_overlay {overlay_name}"),
                        ));
                        continue;
                    }
                    let overlay: Value = serde_json::from_str(include_str!(
                        "../../../contract/rust-openapi-extensions.json"
                    ))
                    .unwrap();
                    let source = include_str!("../src/routes.rs");
                    for route_path in overlay["paths"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(k, _)| k)
                    {
                        if !source.contains(&format!("\"{route_path}\"")) {
                            failures.push((
                                name.to_owned(),
                                format!("openapi overlay route missing in routes.rs: {route_path}"),
                            ));
                        }
                    }
                    let mut merged = fixture["response"].clone();
                    merge_json(&mut merged, &overlay);
                    if merged == fixture["response"] {
                        failures.push((
                            name.to_owned(),
                            "openapi overlay produced no change against Python golden".into(),
                        ));
                    }
                    expected_override = Some(merged);
                    continue;
                }
                if let Some(expected_val) = divergence["added_string_value"].as_str() {
                    let field = path.trim_start_matches("$.");
                    let removed = actual.as_object_mut().and_then(|obj| obj.remove(field));
                    if removed.as_ref().and_then(Value::as_str) != Some(expected_val) {
                        failures.push((
                            name.to_owned(),
                            format!(
                                "{path}: expected added string {expected_val:?}, got {removed:?}"
                            ),
                        ));
                    }
                    continue;
                }
                if let Some(added_key) = divergence["added_integer_key"].as_str() {
                    let items = actual
                        .get_mut(path.trim_start_matches("$."))
                        .and_then(Value::as_array_mut);
                    for obj in items.into_iter().flatten().filter_map(Value::as_object_mut) {
                        if !obj.contains_key("id") {
                            continue;
                        }
                        if obj
                            .remove(added_key)
                            .and_then(|v| v.as_i64())
                            .is_none_or(|n| n < 1)
                        {
                            failures.push((name.to_owned(), format!("{path}[*].{added_key}")));
                        }
                        let Some(key) = divergence["added_boolean_key"].as_str() else {
                            continue;
                        };
                        if !obj.remove(key).is_some_and(|v| v.is_boolean()) {
                            failures.push((name.to_owned(), format!("{path}[*].{key}")));
                        }
                    }
                    continue;
                }
                match (
                    json_path(&fixture["response"], path),
                    json_path(&actual, path),
                ) {
                    (Some(python_value), Some(rust_value)) => {
                        if let Some(diff) =
                            divergence_diff(python_value, rust_value, &divergence["expected"])
                        {
                            failures.push((name.to_owned(), format!("{path}: {diff}")));
                        }
                    }
                    _ => failures.push((
                        name.to_owned(),
                        format!("{path}: intentional divergence path missing"),
                    )),
                }
                volatile_fields.push(json!(path));
            }
            let expected_response = expected_override.as_ref().unwrap_or(&fixture["response"]);
            if let Some(diff) = json_diff(
                expected_response,
                &actual,
                "$",
                &Value::Array(volatile_fields),
            ) {
                failures.push((name.to_owned(), diff));
            }
        } else {
            let actual = String::from_utf8_lossy(&bytes);
            if actual != fixture["response"].as_str().unwrap_or_default() {
                failures.push((
                    name.to_owned(),
                    format!(
                        "text response differs (expected {} bytes, got {} bytes)",
                        fixture["response"].as_str().unwrap_or_default().len(),
                        actual.len()
                    ),
                ));
            }
        }
    }
    let expected_divergences: HashSet<String> = divergences["divergences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            format!(
                "{}:{}",
                entry["fixture"].as_str().unwrap(),
                entry["json_path"]
                    .as_str()
                    .or_else(|| entry["zip_member"].as_str())
                    .unwrap()
            )
        })
        .collect();
    assert_eq!(
        used_divergences, expected_divergences,
        "unused intentional parity divergence"
    );
    let actual_ids: HashSet<&str> = failures.iter().map(|(name, _)| name.as_str()).collect();
    let fixture_ids: HashSet<&str> = fixtures["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fixture| fixture["name"].as_str().unwrap())
        .collect();
    let untracked = actual_ids
        .difference(&pending.keys().copied().collect())
        .copied()
        .collect::<Vec<_>>();
    let resolved = pending
        .keys()
        .filter(|name| !actual_ids.contains(**name))
        .copied()
        .collect::<Vec<_>>();
    let unknown = pending
        .keys()
        .filter(|name| !fixture_ids.contains(**name))
        .copied()
        .collect::<Vec<_>>();
    assert!(untracked.is_empty() && resolved.is_empty() && unknown.is_empty(),
        "Python parity ratchet mismatch; untracked: {untracked:?}; now passing, remove pending entries: {resolved:?}; unknown pending: {unknown:?}; diffs: {}",
        failures.iter().map(|(name, diff)| format!("{name}: {diff}")).collect::<Vec<_>>().join("\n"));
}

fn apply_sqlite_migration_divergence(
    expected: &Value,
    actual: &mut Value,
    rule: &Value,
) -> Result<(), String> {
    let mut declared_migrations = vec![json!({
        "version": rule["migration_version"],
        "name": rule["migration_name"]
    })];
    let extra_migrations = rule
        .get("extra_migrations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for extra in &extra_migrations {
        declared_migrations.push(json!({
            "version": extra["version"],
            "name": extra["name"]
        }));
    }
    let expected_migrations = expected["migrations"]
        .as_array()
        .ok_or("expected migration list missing")?;
    let mut actual_migrations = actual["migrations"]
        .as_array()
        .cloned()
        .ok_or("actual migration list missing")?;
    if actual_migrations.len() != expected_migrations.len() + declared_migrations.len() {
        return Err("migration metadata count does not match declared migrations".into());
    }
    let tail = actual_migrations.split_off(expected_migrations.len());
    if tail != declared_migrations || actual_migrations != *expected_migrations {
        return Err("migration metadata does not match declared migrations".into());
    }

    let added_table = rule["added_table"]
        .as_str()
        .ok_or("added table name missing")?;
    let actual_sqlite_schema = actual["schema"]
        .as_array_mut()
        .ok_or("actual schema missing")?;
    let table_position = actual_sqlite_schema
        .iter()
        .position(|entry| entry["type"] == "table" && entry["name"] == added_table)
        .ok_or("declared migration table missing")?;
    if actual_sqlite_schema[table_position]["sql"] != rule["added_table_sql"] {
        return Err("migration table SQL differs from the declared structure".into());
    }
    actual_sqlite_schema.remove(table_position);

    let mut extra_table_names = Vec::new();
    for extra in &extra_migrations {
        for (kind, field) in [
            ("table", "added_tables"),
            ("index", "added_indexes"),
            ("trigger", "added_triggers"),
        ] {
            for item in extra
                .get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let name = item.as_str().ok_or("declared extra schema name invalid")?;
                let pos = actual_sqlite_schema
                    .iter()
                    .position(|entry| entry["type"] == kind && entry["name"] == name)
                    .ok_or_else(|| format!("declared extra {kind} {name} missing"))?;
                actual_sqlite_schema.remove(pos);
                if kind == "table" {
                    extra_table_names.push(name.to_owned());
                }
            }
        }
    }

    let runtime_schema = actual_sqlite_schema
        .iter_mut()
        .find(|entry| entry["type"] == "table" && entry["name"] == "runtime_control")
        .ok_or("runtime_control schema missing")?;
    let expected_runtime_schema = expected["schema"]
        .as_array()
        .and_then(|schema| {
            schema
                .iter()
                .find(|entry| entry["type"] == "table" && entry["name"] == "runtime_control")
        })
        .ok_or("expected runtime_control schema missing")?;
    let runtime_sql = runtime_schema["sql"]
        .as_str()
        .ok_or("runtime_control SQL missing")?;
    let suffix = rule["runtime_sql_suffix"]
        .as_str()
        .ok_or("runtime SQL suffix missing")?;
    let runtime_base = runtime_sql
        .strip_suffix(suffix)
        .map(|base| format!("{base})"));
    if runtime_base.as_deref() != expected_runtime_schema["sql"].as_str() {
        return Err("runtime_control SQL contains changes beyond the declared columns".into());
    }
    runtime_schema["sql"] = expected_runtime_schema["sql"].clone();

    let expected_runtime_info = expected["table_info"]["runtime_control"]
        .as_array()
        .ok_or("expected runtime_control table_info missing")?;
    let mut actual_runtime_info = actual["table_info"]["runtime_control"]
        .as_array()
        .cloned()
        .ok_or("actual runtime_control table_info missing")?;
    let added_columns = rule["added_runtime_columns"]
        .as_array()
        .ok_or("added runtime columns missing")?;
    if actual_runtime_info.len() != expected_runtime_info.len() + added_columns.len() {
        return Err("runtime_control has unexpected columns".into());
    }
    for column in added_columns {
        let name = column.as_str().ok_or("runtime column name invalid")?;
        let Some(index) = actual_runtime_info
            .iter()
            .position(|entry| entry["name"] == name)
        else {
            return Err(format!("runtime_control.{name} is missing"));
        };
        let entry = &actual_runtime_info[index];
        if entry["type"] != "TEXT"
            || entry["notnull"] != 0
            || !entry["default"].is_null()
            || entry["pk"] != 0
        {
            return Err(format!("runtime_control.{name} has unexpected constraints"));
        }
        actual_runtime_info.remove(index);
    }
    if actual_runtime_info != *expected_runtime_info {
        return Err("existing runtime_control column definitions changed".into());
    }
    actual["table_info"]["runtime_control"] = json!(expected_runtime_info);

    let added_table_info = json!([
        {"cid": 0, "name": "job_id", "type": "TEXT", "notnull": 1, "default": null, "pk": 1},
        {"cid": 1, "name": "generation", "type": "INTEGER", "notnull": 1, "default": null, "pk": 2},
        {"cid": 2, "name": "worker_session_id", "type": "TEXT", "notnull": 1, "default": null, "pk": 3},
        {"cid": 3, "name": "pause_request_id", "type": "TEXT", "notnull": 1, "default": null, "pk": 4},
        {"cid": 4, "name": "acknowledged_at", "type": "TEXT", "notnull": 1, "default": null, "pk": 0}
    ]);
    if actual["table_info"][added_table] != added_table_info {
        return Err("migration table column constraints or primary key differ".into());
    }
    actual["table_info"]
        .as_object_mut()
        .ok_or("actual table_info missing")?
        .remove(added_table);
    let table_rows = actual["table_row_counts"][added_table]
        .as_i64()
        .ok_or("migration table row count missing")?;
    if table_rows != 0 {
        return Err("migration acknowledgement table is unexpectedly populated".into());
    }
    actual["table_row_counts"]
        .as_object_mut()
        .ok_or("actual table counts missing")?
        .remove(added_table);

    for table in &extra_table_names {
        actual["table_info"]
            .as_object_mut()
            .ok_or("actual table_info missing")?
            .remove(table);
        actual["table_row_counts"]
            .as_object_mut()
            .ok_or("actual table counts missing")?
            .remove(table);
    }

    let expected_migration_count = expected["table_row_counts"]["schema_migrations"]
        .as_i64()
        .ok_or("expected migration count missing")?;
    if actual["table_row_counts"]["schema_migrations"].as_i64()
        != Some(expected_migration_count + declared_migrations.len() as i64)
    {
        return Err("schema_migrations row count differs by more than declared migrations".into());
    }
    actual["table_row_counts"]["schema_migrations"] = json!(expected_migration_count);
    actual["migrations"] = json!(expected_migrations);
    Ok(())
}

fn zip_diff(
    expected: &[u8],
    actual: &[u8],
    fixture: &Value,
    divergences: &Value,
    used_divergences: &mut HashSet<String>,
) -> Option<String> {
    let expected_members = match zip_members(expected) {
        Ok(members) => members,
        Err(error) => return Some(format!("invalid expected ZIP: {error}")),
    };
    let actual_members = match zip_members(actual) {
        Ok(members) => members,
        Err(error) => return Some(format!("invalid actual ZIP: {error}")),
    };
    if expected_members.keys().collect::<Vec<_>>() != actual_members.keys().collect::<Vec<_>>() {
        return Some(format!(
            "ZIP members differ: expected {:?}, got {:?}",
            expected_members.keys().collect::<Vec<_>>(),
            actual_members.keys().collect::<Vec<_>>()
        ));
    }

    let volatile_members = fixture["volatileMembers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<HashSet<_>>();
    for (name, expected_body) in expected_members {
        let actual_body = &actual_members[&name];
        if name.ends_with(".json") {
            let expected_json: Value = match serde_json::from_slice(&expected_body) {
                Ok(value) => value,
                Err(error) => return Some(format!("invalid expected JSON member {name}: {error}")),
            };
            let mut actual_json: Value = match serde_json::from_slice(actual_body) {
                Ok(value) => value,
                Err(error) => return Some(format!("invalid actual JSON member {name}: {error}")),
            };
            if name == "manifest.json"
                && expected_json["schema_version"] != actual_json["schema_version"]
            {
                let rule = divergences["divergences"].as_array().and_then(|entries| {
                    entries.iter().find(|entry| {
                        entry["fixture"].as_str() == fixture["name"].as_str()
                            && entry["zip_member"].as_str() == Some("data/job_applier.db")
                    })
                });
                let (Some(rule), Some(expected_version), Some(actual_version)) = (
                    rule,
                    expected_json["schema_version"].as_i64(),
                    actual_json["schema_version"].as_i64(),
                ) else {
                    return Some(
                        "manifest schema version differs without a declared migration".into(),
                    );
                };
                let declared_latest = rule
                    .get("latest_migration_version")
                    .and_then(Value::as_i64)
                    .or_else(|| rule["migration_version"].as_i64());
                if declared_latest != Some(actual_version) || actual_version <= expected_version {
                    return Some(
                        "manifest schema version is not the declared latest migration".into(),
                    );
                }
                actual_json["schema_version"] = json!(expected_version);
            }
            let volatile = fixture["volatileFieldsByMember"][name.as_str()]
                .as_array()
                .map(|markers| Value::Array(markers.clone()))
                .unwrap_or_else(|| json!([]));
            if let Some(diff) = json_diff(&expected_json, &actual_json, "$", &volatile) {
                return Some(format!("{name}: {diff}"));
            }
        } else if name == "data/job_applier.db" && volatile_members.contains(name.as_str()) {
            let expected_schema = match sqlite_summary(&expected_body) {
                Ok(summary) => summary,
                Err(error) => return Some(format!("invalid expected SQLite member: {error}")),
            };
            let actual_schema = match sqlite_summary(actual_body) {
                Ok(summary) => summary,
                Err(error) => return Some(format!("invalid actual SQLite member: {error}")),
            };
            let mut actual_schema = actual_schema;
            if expected_schema != actual_schema {
                let Some(rule) = divergences["divergences"].as_array().and_then(|entries| {
                    entries.iter().find(|entry| {
                        entry["fixture"].as_str() == fixture["name"].as_str()
                            && entry["zip_member"].as_str() == Some(name.as_str())
                    })
                }) else {
                    return Some(format!(
                        "{name} schema differs without an intentional divergence"
                    ));
                };
                let key = format!("{}:{name}", fixture["name"].as_str()?);
                if !used_divergences.insert(key.clone()) {
                    return Some(format!("duplicate intentional divergence {key}"));
                }
                if let Err(error) =
                    apply_sqlite_migration_divergence(&expected_schema, &mut actual_schema, rule)
                {
                    return Some(format!("{name} migration divergence invalid: {error}"));
                }
            }
            if expected_schema != actual_schema {
                return Some(format!(
                    "{name} schema/table row counts differ: expected {expected_schema}, got {actual_schema}"
                ));
            }
        } else if expected_body != *actual_body {
            return Some(format!("ZIP member {name} content differs"));
        }
    }
    None
}

fn zip_members(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| error.to_string())?;
    let mut members = BTreeMap::new();
    for index in 0..archive.len() {
        let mut member = archive.by_index(index).map_err(|error| error.to_string())?;
        let name = member.name().to_owned();
        let mut body = Vec::new();
        member
            .read_to_end(&mut body)
            .map_err(|error| error.to_string())?;
        members.insert(name, body);
    }
    Ok(members)
}

fn sqlite_summary(bytes: &[u8]) -> Result<Value, String> {
    let file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    std::fs::write(file.path(), bytes).map_err(|error| error.to_string())?;
    let connection = rusqlite::Connection::open(file.path()).map_err(|error| error.to_string())?;
    let mut statement = connection
        .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name")
        .map_err(|error| error.to_string())?;
    let schema = statement
        .query_map([], |row| {
            Ok(json!({
                "type": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "table": row.get::<_, String>(2)?,
                "sql": row.get::<_, Option<String>>(3)?.map(|sql| {
                    sql.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
                }),
            }))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let tables = schema
        .iter()
        .filter(|object| object["type"] == "table")
        .map(|table| {
            let name = table["name"].as_str().unwrap();
            let quoted = format!("\"{}\"", name.replace('"', "\"\""));
            let count: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {quoted}"), [], |row| {
                    row.get(0)
                })
                .map_err(|error| error.to_string())?;
            Ok((name.to_owned(), count))
        })
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    let table_info = tables
        .keys()
        .map(|name| {
            let quoted = format!("\"{}\"", name.replace('"', "\"\""));
            let mut statement = connection
                .prepare(&format!("PRAGMA table_info({quoted});"))
                .map_err(|error| error.to_string())?;
            let columns = statement
                .query_map([], |row| {
                    Ok(json!({
                        "cid": row.get::<_, i64>(0)?,
                        "name": row.get::<_, String>(1)?,
                        "type": row.get::<_, String>(2)?,
                        "notnull": row.get::<_, i64>(3)?,
                        "default": row.get::<_, Option<String>>(4)?,
                        "pk": row.get::<_, i64>(5)?
                    }))
                })
                .map_err(|error| error.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            Ok((name.clone(), columns))
        })
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    let migrations = {
        let mut statement = connection
            .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(json!({
                    "version": row.get::<_, i64>(0)?,
                    "name": row.get::<_, String>(1)?
                }))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        rows
    };
    Ok(json!({
        "schema": schema,
        "table_row_counts": tables,
        "table_info": table_info,
        "migrations": migrations
    }))
}

fn merge_json(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(dst), Value::Object(src)) => {
            for (key, value) in src {
                if value.is_null() {
                    dst.remove(key);
                } else {
                    merge_json(dst.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
        }
        (dst, src) => *dst = src.clone(),
    }
}

fn json_diff(expected: &Value, actual: &Value, path: &str, volatile: &Value) -> Option<String> {
    if is_volatile(path, volatile) {
        return None;
    }
    if is_volatile_type(path, volatile) {
        return (json_type(expected) != json_type(actual)).then(|| {
            format!(
                "{path}: type expected {}, got {}",
                json_type(expected),
                json_type(actual)
            )
        });
    }
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => {
            for key in left.keys().chain(right.keys()) {
                if left.contains_key(key) != right.contains_key(key) {
                    return Some(format!(
                        "{path}.{key}: key {}",
                        if left.contains_key(key) {
                            "missing"
                        } else {
                            "unexpected"
                        }
                    ));
                }
                if let Some(diff) =
                    json_diff(&left[key], &right[key], &format!("{path}.{key}"), volatile)
                {
                    return Some(diff);
                }
            }
            None
        }
        (Value::Array(left), Value::Array(right)) => {
            if left.len() != right.len() && !is_volatile_length(path, volatile) {
                return Some(format!(
                    "{path}: array length expected {}, got {}",
                    left.len(),
                    right.len()
                ));
            }
            left.iter()
                .zip(right)
                .enumerate()
                .find_map(|(i, (a, b))| json_diff(a, b, &format!("{path}[{i}]"), volatile))
        }
        _ if expected == actual => None,
        _ => Some(format!("{path}: expected {expected}, got {actual}")),
    }
}

fn json_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.strip_prefix("$")?
        .split('.')
        .filter(|part| !part.is_empty())
        .try_fold(value, |current, key| current.get(key))
}

fn divergence_diff(python_value: &Value, rust_value: &Value, rule: &Value) -> Option<String> {
    if python_value == rust_value {
        return Some("Rust still matches the captured unsafe Python value".into());
    }
    let Some(actual) = rust_value.as_str() else {
        return Some("expected a string value".into());
    };
    if let Some(prefix) = rule["starts_with"].as_str() {
        if !actual.starts_with(prefix) {
            return Some(format!("value does not start with {prefix:?}"));
        }
    }
    for forbidden in rule["does_not_contain"].as_array().into_iter().flatten() {
        if let Some(forbidden) = forbidden.as_str() {
            if actual.contains(forbidden) {
                return Some(format!("value contains forbidden text {forbidden:?}"));
            }
        }
    }
    None
}

fn is_volatile(path: &str, markers: &Value) -> bool {
    marker_matches(path, markers, "")
}

fn is_volatile_type(path: &str, markers: &Value) -> bool {
    marker_matches(path, markers, ":type")
}

fn is_volatile_length(path: &str, markers: &Value) -> bool {
    markers.as_array().is_some_and(|markers| {
        markers
            .iter()
            .any(|marker| marker.as_str() == Some(&format!("{path}:length")))
    })
}

fn marker_matches(path: &str, markers: &Value, suffix: &str) -> bool {
    markers.as_array().is_some_and(|markers| {
        markers.iter().any(|marker| {
            marker
                .as_str()
                .and_then(|marker| marker.strip_suffix(suffix))
                .is_some_and(|marker| {
                    if let Some(field) = marker.strip_prefix("$.**.") {
                        path == format!("$.{field}") || path.ends_with(&format!(".{field}"))
                    } else {
                        marker == path
                    }
                })
        })
    })
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[tokio::test]
async fn browser_asset_rejects_parent_directory_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("contract.db");
    init_db(Some(&db)).unwrap();
    let app = build_router(AppState::new(Some(db)));
    let (status, body) = get_json(&app, "/browser/%2E%2E/Cargo.toml").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "Invalid asset path");
}

#[tokio::test]
async fn checked_in_contract_routes_and_fixtures_are_exercised() {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../contract/api-routes.json")).unwrap();
    let gaps: Value =
        serde_json::from_str(include_str!("../../../contract/known-gaps.json")).unwrap();
    let source = include_str!("../src/routes.rs");
    let gap_keys: HashSet<String> = gaps["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            format!(
                "{} {}",
                g["method"].as_str().unwrap(),
                g["path"].as_str().unwrap()
            )
        })
        .collect();
    for route in manifest["routes"].as_array().unwrap() {
        let method = route["method"].as_str().unwrap();
        let path = route["path"].as_str().unwrap();
        let rust_path = path
            .replace("{asset_path:path}", "{*path}")
            .replace("/files/{path}", "/files/{*path}");
        let represented = source.contains(&format!("\"{rust_path}\""))
            || source.contains(&format!("\"{path}\""))
            || (path == "/" && source.contains("fallback_service"));
        assert!(
            represented || gap_keys.contains(&format!("{method} {path}")),
            "route not represented or listed as a gap: {method} {path}"
        );
    }

    let fixtures: Value =
        serde_json::from_str(include_str!("../../../contract/fixtures/seeded.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.db");
    init_db(Some(&db)).unwrap();
    upsert_application(&record("app_one", "filled_only"), Some(&db)).unwrap();
    upsert_application(&record("app_two", "dismissed"), Some(&db)).unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = dir.path().join("output");
    let app = build_router(state);
    for fixture in fixtures["fixtures"].as_array().unwrap() {
        let path = fixture["path"].as_str().unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(fixture["method"].as_str().unwrap())
                    .uri(path)
                    .header("host", "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            fixture["status"].as_u64().unwrap() as u16,
            "{}",
            fixture["name"]
        );
        if fixture.get("mediaType").is_some() {
            assert_eq!(
                response.headers().get("content-type").unwrap(),
                fixture["mediaType"].as_str().unwrap()
            );
            let mut chunks = response.into_body().into_data_stream();
            let first = chunks.next().await.unwrap().unwrap();
            assert!(
                String::from_utf8_lossy(&first).contains(fixture["firstEvent"].as_str().unwrap())
            );
            continue;
        }
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if fixture.get("keys").is_none()
            && fixture.get("values").is_none()
            && fixture.get("detail").is_none()
        {
            continue;
        }
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if let Some(keys) = fixture["keys"].as_array() {
            for key in keys {
                assert!(
                    body.get(key.as_str().unwrap()).is_some(),
                    "{} missing {}",
                    fixture["name"],
                    key
                );
            }
        }
        if let Some(values) = fixture.get("values").and_then(Value::as_object) {
            for (key, value) in values {
                assert_eq!(&body[key], value, "{} value {key}", fixture["name"]);
            }
        }
        if fixture.get("detail").is_some() {
            assert_eq!(body["detail"], fixture["detail"]);
        }
    }
}

#[tokio::test]
async fn vnc_credentials_allow_loopback_and_deny_remote_without_gateway_auth() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("vnc.db");
    init_db(Some(&db)).unwrap();
    let mut state = AppState::new(Some(db));
    state.auth = EdgeAuthState {
        config: Arc::new(EdgeAuthConfig {
            cf_access_enabled: false,
            cf_access_aud: String::new(),
            cf_access_team_domain: String::new(),
            cf_access_allowed_identities: HashSet::new(),
            public_origin: "https://jobs.archnet.lol".into(),
            allowed_origins: HashSet::new(),
            allowed_hosts: ["localhost".into()].into(),
            trusted_proxies: Vec::<IpNet>::new(),
            local_gateway_viewer_token: "secret".into(),
        }),
        jwks: JwksCache::new(),
    };
    let app = build_router(state);
    let loopback = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/automation/takeover/vnc-credentials")
                .header("host", "localhost")
                .extension(ConnectInfo("127.0.0.1:8000".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(loopback.status(), StatusCode::OK);
    let missing_peer = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/automation/takeover/vnc-credentials")
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_peer.status(), StatusCode::NOT_FOUND);
    let remote = app
        .oneshot(
            Request::builder()
                .uri("/api/automation/takeover/vnc-credentials")
                .header("host", "localhost")
                .extension(ConnectInfo("192.0.2.1:8000".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn internal_health_is_loopback_only() {
    let app = build_router(AppState::new(None));
    let local = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health/internal")
                .header("host", "localhost")
                .extension(ConnectInfo("127.0.0.1:8000".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local.status(), StatusCode::OK);
    let body = to_bytes(local.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"status": "ok", "internal": true})
    );

    let remote = app
        .oneshot(
            Request::builder()
                .uri("/api/health/internal")
                .header("host", "localhost")
                .extension(ConnectInfo("192.0.2.1:8000".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(remote.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["detail"],
        "Internal health endpoint is not publicly reachable"
    );
}

#[tokio::test]
async fn viewer_gate_returns_authorized_body_and_headers() {
    let app = build_router(AppState::new(None));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/auth/viewer-gate")
                .header("host", "localhost:8000")
                .header("origin", "http://localhost:8000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store, no-cache");
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["status"], "authorized");
    assert_eq!(body["is_ws_upgrade"], false);
    assert_eq!(body["expires_in"], 299);
}

#[tokio::test]
async fn pipeline_status_logs_have_python_entry_shape() {
    let app = build_router(AppState::new(None));
    let (_, body) = get_json(&app, "/api/pipeline/status").await;
    let logs = body["logs"].as_array().unwrap();
    assert!(!logs.is_empty());
    for entry in logs {
        assert!(entry["time"].is_string());
        assert!(entry["level"].is_string());
        assert!(entry["category"].is_string());
        assert!(entry["message"].is_string());
    }
}

#[tokio::test]
async fn application_filters_separate_dismissed_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("filters.db");
    init_db(Some(&db)).unwrap();
    for (id, status) in [("app_open", "pending"), ("app_dismissed", "dismissed")] {
        upsert_application(&record(id, status), Some(&db)).unwrap();
    }
    enqueue_job("app_open", "generic", 0, Some(&db)).unwrap();
    let mut state = AppState::new(Some(db));
    state.output_dir = dir.path().join("output");
    let app = build_router(state);
    let (status, body) = get_json(&app, "/api/applications?filter=all").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert!(body.get("scope").is_some());
    assert!(body.get("counts").is_some());
    let (status, default_queue) = get_json(&app, "/api/applications").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(default_queue["scope"], "queue");
    assert_eq!(default_queue["total"], 1);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_ne!(body["items"][0]["status"], "dismissed");
    let (status, dismissed) = get_json(&app, "/api/applications?filter=skipped").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dismissed["total"], 1);
    assert_eq!(dismissed["items"][0]["status"], "dismissed");
}

#[tokio::test]
async fn served_openapi_publishes_rust_extensions() {
    let app = build_router(AppState::new(None));
    let (status, doc) = get_json(&app, "/openapi.json").await;
    assert_eq!(status, StatusCode::OK);

    let status_req = &doc["components"]["schemas"]["StatusUpdateRequest"];
    assert_eq!(status_req["properties"]["app_id"]["type"], "string");
    assert_eq!(status_req["properties"]["app_id"]["minLength"], 1);
    assert_eq!(status_req["properties"]["app_id"]["pattern"], "\\S");
    assert_eq!(status_req["required"], json!(["status"]));
    assert_eq!(
        status_req["anyOf"],
        json!([{"required": ["app_id"]}, {"required": ["job_url"]}])
    );
    let update_responses = &doc["paths"]["/api/tracker/update-status"]["post"]["responses"];
    for code in ["400", "404", "409"] {
        assert!(update_responses.get(code).is_some(), "missing {code}");
    }

    let regen = &doc["paths"]["/api/applications/{app_id}/regenerate-cv"]["post"];
    assert_eq!(regen["requestBody"]["required"], false);
    assert_eq!(
        regen["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/RegenerateCvRequest"
    );
    assert_eq!(
        doc["components"]["schemas"]["RegenerateCvRequest"]["properties"]["expected_cover_letter"]
            ["type"],
        "string"
    );
    assert!(regen["responses"].get("409").is_some());
    assert!(
        doc["paths"]["/api/applications/{app_id}/update-cover-letter"]["post"]["responses"]
            .get("409")
            .is_some()
    );

    let folder_diag = &doc["paths"]["/api/folders/{root}/{folder_name}/diagnostics"]["get"];
    assert_eq!(folder_diag["parameters"][0]["name"], "root");
    assert_eq!(
        folder_diag["parameters"][0]["schema"]["enum"],
        json!(["applications", "applied"])
    );
    assert_eq!(folder_diag["parameters"][1]["name"], "folder_name");
    assert!(folder_diag["responses"].get("200").is_some());
    assert!(folder_diag["responses"].get("404").is_some());
}
