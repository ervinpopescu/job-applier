use crate::edge_auth::{
    edge_auth_middleware, extract_cf_jwt, EdgeAuthState, SessionExpiry, MAX_VIEWER_WS_LIFETIME_SECS,
};
use crate::rfb::RfbClientParser;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, Multipart, OriginalUri, Path as AxumPath, Query, State,
};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{stream, SinkExt, StreamExt};
use job_applier_automation::auth_manager::{check_auth_status, sync_chrome_cookies};
use job_applier_automation::ntfy::dispatch_outbox;
use job_applier_automation::safe_resume::{
    resume_automation, resume_takeover, TakeoverResumeOutcome,
};
use job_applier_core::db::{
    canonicalize_url, delete_application, detect_platform_from_url, get_application,
    get_connection, get_db_path, get_stats, list_applications, load_candidate_profile,
    prune_duplicate_applications, save_candidate_profile, update_application_status,
    upsert_application, ApplicationRecord,
};
use job_applier_core::queue::{
    ack_notification, ack_notifications, app_ids_with_jobs, claim_takeover, clear_notifications,
    delete_notification, dismiss_application, enqueue_or_requeue_job, get_automation_funnel,
    get_queue_stats, get_runtime_control, has_live_job, list_events, list_events_after,
    list_notifications_after, operator_transition_job_state, release_takeover, renew_takeover,
    resolve_job as resolve_automation_job, set_runtime_pause, takeover_lock, transition_job_state,
    worker_quiescence_acknowledged,
};
use job_applier_core::sync::{
    ensure_no_symlink_components, export_bundle, import_bundle_report, safe_artifact_file,
    safe_artifact_folder, validate_folder_name, MAX_IMPORT_REQUEST_BYTES,
};
use job_applier_core::tracker::{render_tracker_export_csv, sync_tracker_csv};
use job_applier_core::utils::{
    get_project_root, get_secret, parse_app_folder_info, parse_app_folder_info_with_cv,
};
use job_applier_ops::emergency_stop::{clear_emergency_stop, emergency_stop};
use job_applier_resume::pdf::generate_resume_pdf;
use job_applier_resume::tailor::{load_master_resume, tailor_and_generate};
use job_applier_scrapers::activity::check_job_active;
use job_applier_scrapers::pipeline::{run_pipeline, PipelineConfig};
use job_applier_scrapers::region::RegionScope;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::RwLock;
use tower_http::services::{ServeDir, ServeFile};
use tracing::info;

#[derive(Clone)]
pub struct AppState {
    pub db_path: Option<PathBuf>,
    pub output_dir: PathBuf,
    pub project_root: PathBuf,
    pub auth: EdgeAuthState,
    pub pipeline_status: Arc<RwLock<Value>>,
    pub logs: Arc<Mutex<VecDeque<Value>>>,
}

impl AppState {
    pub fn new(db_path: Option<PathBuf>) -> Self {
        let auth = EdgeAuthState::from_env();
        auth.config
            .validate()
            .expect("invalid Cloudflare Access configuration");
        let logs = Arc::new(Mutex::new(VecDeque::new()));
        if !auth.config.cf_access_enabled {
            append_dashboard_log(
                &logs,
                "INFO",
                "System",
                "Cloudflare Access authentication is not enabled (local/development mode).".into(),
            );
        }
        let root = get_project_root();
        let project_root = root
            .ancestors()
            .find(|candidate| candidate.join("frontend/public").is_dir())
            .map(Path::to_path_buf)
            .unwrap_or(root);
        Self {
            db_path,
            output_dir: project_root.join("output"),
            project_root,
            auth,
            pipeline_status: Arc::new(RwLock::new(json!({"running": false, "last_summary": null}))),
            logs,
        }
    }
}

fn frontend_root(project_root: &Path) -> PathBuf {
    project_root.join("frontend")
}

#[derive(Clone, Copy)]
struct JobApplierPrefix;

pub fn build_router(state: AppState) -> Router {
    let dist_dir = frontend_root(&state.project_root).join("dist/frontend/browser");
    let index_file = dist_dir.join("index.html");

    let app = Router::new()
        .route("/", get(api_dashboard))
        .route("/index.html", get(api_dashboard))
        .route("/favicon.ico", get(api_favicon_ico))
        .route("/favicon.svg", get(api_favicon_svg))
        .route(
            "/openapi.json",
            get(api_openapi_json).head(api_openapi_json),
        )
        .route("/docs", get(api_swagger_docs).head(api_swagger_docs))
        .route(
            "/docs/oauth2-redirect",
            get(api_oauth2_redirect).head(api_oauth2_redirect),
        )
        .route("/redoc", get(api_redoc).head(api_redoc))
        .route("/browser", get(api_browser_root))
        // Aliases represented here: "/browser/{asset_path}" and "/browser/{*path}".
        .route("/browser/{*asset_path}", get(api_browser_asset))
        .route("/api/health", get(health))
        .route("/api/health/internal", get(health_internal))
        .route("/api/auth/viewer-gate", get(viewer_gate))
        .route(
            "/api/automation/takeover/vnc-credentials",
            get(vnc_credentials),
        )
        .route("/api/stats", get(api_stats))
        .route("/api/applications", get(api_list_applications))
        .route(
            "/api/applications/{app_id}/prune-by-region",
            post(api_not_found),
        )
        .route("/api/applications/prune-duplicates", post(api_prune_dupes))
        .route("/api/applications/prune-inactive", post(api_prune_inactive))
        .route(
            "/api/applications/prune-by-region",
            post(api_prune_by_region),
        )
        .route("/api/applications/cleanup", post(api_cleanup))
        .route("/api/applications/clear-failed", post(api_clear_failed))
        .route(
            "/api/applications/{app_id}",
            get(api_get_application).delete(api_delete_application),
        )
        .route(
            "/api/applications/{app_id}/update-cover-letter",
            post(api_update_cover_letter),
        )
        .route(
            "/api/applications/{app_id}/regenerate-cv",
            post(api_regenerate_cv),
        )
        .route("/api/applications/{app_id}/apply", post(api_apply_one))
        .route("/api/applications/{app_id}/mark-done", post(api_mark_done))
        .route(
            "/api/applications/{app_id}/diagnostics",
            get(api_app_diagnostics),
        )
        .route("/api/batch-apply", post(api_batch_apply))
        .route("/api/automation/status", get(api_automation_status))
        .route("/api/automation/funnel", get(api_automation_funnel))
        .route("/api/automation/events", get(api_automation_events))
        .route(
            "/api/automation/applications/{app_id}/status",
            get(api_app_automation_status),
        )
        .route(
            "/api/automation/applications/{app_id}/events",
            get(api_app_automation_events),
        )
        .route("/api/automation/pause", post(api_pause))
        .route("/api/automation/resume", post(api_resume))
        .route("/api/automation/stop", post(api_stop))
        .route("/api/automation/clear-state", post(api_clear_state))
        .route("/api/automation/jobs/{job_id}/cancel", post(api_cancel_job))
        .route("/api/automation/jobs/{job_id}/skip", post(api_skip_job))
        .route(
            "/api/automation/jobs/{job_id}/resolve",
            post(api_resolve_job),
        )
        .route("/api/automation/takeover/status", get(api_takeover_status))
        .route("/api/automation/takeover/claim", post(api_takeover_claim))
        .route("/api/automation/takeover/renew", post(api_takeover_renew))
        .route(
            "/api/automation/takeover/release",
            post(api_takeover_release),
        )
        .route("/api/automation/takeover/resume", post(api_takeover_resume))
        .route(
            "/api/automation/takeover/reopen-auth",
            post(api_takeover_reopen_auth),
        )
        .route("/api/automation/submit-code", post(api_submit_code))
        .route(
            "/api/notifications",
            get(api_list_notifications).delete(api_clear_notifications),
        )
        .route("/api/notifications/clear", post(api_clear_notifications))
        .route(
            "/api/notifications/ack-all",
            post(api_ack_all_notifications),
        )
        .route(
            "/api/notifications/dispatch",
            post(api_dispatch_notifications),
        )
        .route(
            "/api/notifications/{notification_id}/ack",
            post(api_ack_notification),
        )
        .route(
            "/api/notifications/{notification_id}",
            delete(api_delete_notification),
        )
        .route("/api/auth/status", get(api_auth_status))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/sync-chrome", post(api_sync_chrome))
        .route("/api/tracker", get(api_tracker))
        .route("/api/tracker/export", get(api_tracker_export))
        .route(
            "/api/tracker/update-status",
            post(api_tracker_update_status),
        )
        .route("/api/tracker/requeue", post(api_tracker_requeue))
        .route(
            "/api/tracker/batch-requeue",
            post(api_tracker_batch_requeue),
        )
        .route("/api/export", get(api_export_zip))
        .route(
            "/api/import",
            post(api_import).layer(DefaultBodyLimit::max(MAX_IMPORT_REQUEST_BYTES)),
        )
        .route("/api/resume/main", get(api_resume_main))
        .route("/api/resume/main.pdf", get(api_resume_main_pdf))
        .route("/api/profile", get(api_get_profile).post(api_save_profile))
        .route("/api/pipeline/run", post(api_pipeline_run))
        .route("/api/pipeline/status", get(api_pipeline_status))
        .route("/api/logs/clear", post(api_logs_clear))
        .route("/files/{*path}", get(api_files))
        .route("/browser/websockify", get(ws_novnc_proxy))
        .route("/websockify", get(ws_novnc_proxy))
        .route("/api/browser/ws", get(ws_novnc_proxy))
        .fallback_service(ServeDir::new(&dist_dir).not_found_service(ServeFile::new(&index_file)))
        .layer(middleware::from_fn_with_state(
            state.auth.clone(),
            edge_auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            http_log_middleware,
        ))
        .with_state(state);
    let inner = app.clone();
    Router::new().fallback_service(tower::service_fn(
        move |mut request: axum::extract::Request| {
            let inner = inner.clone();
            async move {
                let uri = request.uri().clone();
                let path = uri.path();
                if path == "/job-applier" || path.starts_with("/job-applier/") {
                    let stripped_path = &path["/job-applier".len()..];
                    let stripped_path = if stripped_path.is_empty() {
                        "/"
                    } else {
                        stripped_path
                    };
                    let query = uri
                        .query()
                        .map(|query| format!("?{query}"))
                        .unwrap_or_default();
                    if let Ok(rewritten) = format!("{stripped_path}{query}").parse() {
                        request.extensions_mut().insert(OriginalUri(uri));
                        request.extensions_mut().insert(JobApplierPrefix);
                        *request.uri_mut() = rewritten;
                    }
                }
                tower::ServiceExt::oneshot(inner, request).await
            }
        },
    ))
}

fn html_response(body: String) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-store, no-cache, must-revalidate, max-age=0",
        )
        .body(axum::body::Body::from(body))
        .unwrap()
}

async fn api_dashboard(
    State(state): State<AppState>,
    prefix: Option<axum::Extension<JobApplierPrefix>>,
) -> Response {
    let index = frontend_root(&state.project_root).join("dist/frontend/browser/index.html");
    let mut body =
        fs::read_to_string(index).unwrap_or_else(|_| include_str!("static/index.html").to_owned());
    if prefix.is_some() {
        body = body.replace("<base href=\"/\"", "<base href=\"/job-applier/\"");
    }
    html_response(body)
}

fn api_favicon(project_root: &Path, path: &str, media_type: &'static str) -> Response {
    match fs::read(frontend_root(project_root).join("public").join(path)) {
        Ok(bytes) => Response::builder()
            .header(header::CONTENT_TYPE, media_type)
            .body(axum::body::Body::from(bytes))
            .unwrap(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Favicon not found"})),
        )
            .into_response(),
    }
}

async fn api_favicon_ico(State(state): State<AppState>) -> Response {
    api_favicon(&state.project_root, "favicon.ico", "image/x-icon")
}

async fn api_favicon_svg(State(state): State<AppState>) -> Response {
    api_favicon(&state.project_root, "favicon.svg", "image/svg+xml")
}

async fn api_openapi_json() -> Response {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../contract/api-routes.json")).unwrap();
    Json(manifest["openapi"].clone()).into_response()
}

async fn api_swagger_docs() -> Response {
    html_response(include_str!("static/docs/swagger.html").to_owned())
}

async fn api_oauth2_redirect() -> Response {
    html_response(include_str!("static/docs/oauth2-redirect.html").to_owned())
}

async fn api_redoc() -> Response {
    html_response(include_str!("static/docs/redoc.html").to_owned())
}

async fn api_browser_root(OriginalUri(uri): OriginalUri) -> Response {
    api_browser_asset(AxumPath("vnc_lite.html".to_owned()), OriginalUri(uri)).await
}

async fn api_browser_asset(
    AxumPath(asset_path): AxumPath<String>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let mut target = asset_path.trim_matches('/').to_owned();
    if target.is_empty() || target == "index.html" {
        target = "vnc_lite.html".to_owned();
    }
    if Path::new(&target)
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Invalid asset path"})),
        )
            .into_response();
    }

    let novnc_dir = std::env::var_os("NOVNC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/share/novnc"));
    if let (Ok(root), Ok(candidate)) = (
        novnc_dir.canonicalize(),
        novnc_dir.join(&target).canonicalize(),
    ) {
        if candidate.starts_with(root) && candidate.is_file() {
            let media_type = match candidate.extension().and_then(|ext| ext.to_str()) {
                Some("html") => Some("text/html"),
                Some("js") => Some("text/javascript"),
                Some("css") => Some("text/css"),
                _ => None,
            };
            if let Ok(bytes) = fs::read(candidate) {
                let mut response = Response::builder();
                if let Some(media_type) = media_type {
                    response = response.header(header::CONTENT_TYPE, media_type);
                }
                return response.body(axum::body::Body::from(bytes)).unwrap();
            }
        }
    }

    let runtime = std::env::var("RUNTIME_HTTP_URL").unwrap_or_else(|_| {
        if Path::new("/.dockerenv").exists() {
            "http://runtime:6080".to_owned()
        } else {
            "http://127.0.0.1:6080".to_owned()
        }
    });
    let query = uri
        .query()
        .map(|value| format!("?{value}"))
        .unwrap_or_default();
    let url = format!("{}/{target}{query}", runtime.trim_end_matches('/'));
    match reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(client) => match client.get(url).send().await {
            Ok(upstream) => {
                let status = StatusCode::from_u16(upstream.status().as_u16())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let headers = upstream.headers().clone();
                let bytes = match upstream.bytes().await {
                    Ok(bytes) => bytes,
                    Err(_) => return browser_asset_not_found(),
                };
                let mut response = Response::builder().status(status);
                for (name, value) in &headers {
                    if !matches!(
                        name.as_str(),
                        "content-length" | "content-encoding" | "transfer-encoding"
                    ) {
                        response = response.header(name, value);
                    }
                }
                response.body(axum::body::Body::from(bytes)).unwrap()
            }
            Err(_) => browser_asset_not_found(),
        },
        Err(_) => browser_asset_not_found(),
    }
}

fn browser_asset_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"detail": "Browser viewer asset not found"})),
    )
        .into_response()
}

pub async fn serve_web(host: &str, port: u16, db_path: Option<PathBuf>) -> anyhow::Result<()> {
    let state = AppState::new(db_path);
    let app = build_router(state);
    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    info!(%addr, "Starting job-applier Rust web server");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

fn append_dashboard_log(
    logs: &Arc<Mutex<VecDeque<Value>>>,
    level: &str,
    category: &str,
    message: String,
) {
    if let Ok(mut logs) = logs.lock() {
        if logs.len() == 300 {
            logs.pop_front();
        }
        logs.push_back(json!({
            "time": chrono::Local::now().format("%H:%M:%S").to_string(),
            "level": level,
            "category": category,
            "message": message
        }));
    }
}

async fn http_log_middleware(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let method = request.method().to_string();
    let uri = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/")
        .to_string();
    let response = next.run(request).await;
    let status = response.status();
    append_dashboard_log(
        &state.logs,
        "INFO",
        "System",
        format!(
            "HTTP Request: {method} http://testserver{uri} \"HTTP/1.1 {} {}\"",
            status.as_u16(),
            status.canonical_reason().unwrap_or("Unknown")
        ),
    );
    response
}

fn health_response(root: &Path, database_path: &Path) -> (StatusCode, Json<Value>) {
    let _database_guard = match job_applier_core::db::get_connection_with_timeout(
        Some(database_path),
        std::time::Duration::from_secs(2),
    ) {
        Ok(connection) => connection,
        Err(job_applier_core::db::DbError::Busy) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "busy, retry",
                    "service": "job-applier"
                })),
            );
        }
        Err(error) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "recovery needed",
                    "service": "job-applier",
                    "detail": error.to_string()
                })),
            );
        }
    };
    match job_applier_core::sync::ensure_publication_recovery_complete_for_database(
        root,
        database_path.parent().unwrap_or_else(|| Path::new(".")),
    ) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"status": "ok", "service": "job-applier"})),
        ),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "recovery needed",
                "service": "job-applier",
                "detail": error.to_string()
            })),
        ),
    }
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let db_path = get_db_path(state.db_path.as_deref());
    health_response(&state.project_root, &db_path)
}

async fn health_internal(State(state): State<AppState>) -> Response {
    if std::env::var("JOB_APPLIER_DISPLAY_BACKEND").as_deref() == Ok("wayland") {
        let novnc_dir = std::env::var_os("NOVNC_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/share/novnc"));
        let socket_path = std::env::var("RUNTIME_RFB_SOCKET")
            .unwrap_or_else(|_| "/run/job-applier-viewer/rfb.sock".into());
        if let Err(error) = check_wayland_viewer_assets(&novnc_dir, Some(&socket_path)) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"status": "unavailable", "detail": error.to_string()})),
            )
                .into_response();
        }
    }
    let db_path = get_db_path(state.db_path.as_deref());
    let (status, body) = health_response(&state.project_root, &db_path);
    if status != StatusCode::OK {
        return (status, body).into_response();
    }
    Json(json!({"status": "ok", "internal": true})).into_response()
}

fn check_wayland_viewer_assets(novnc_dir: &Path, socket_path: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        socket_path.is_some_and(|path| !path.trim().is_empty()),
        "Wayland viewer socket path is not configured"
    );
    for asset in ["vnc_lite.html", "app/ui.js"] {
        let bytes = fs::read(novnc_dir.join(asset))?;
        anyhow::ensure!(!bytes.is_empty(), "noVNC asset {asset} is empty");
    }
    Ok(())
}

async fn viewer_gate(State(state): State<AppState>, request: axum::extract::Request) -> Response {
    let headers = request.headers();
    let token_ttl = if state.auth.config.cf_access_enabled {
        let Some(token) = extract_cf_jwt(headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Missing Cloudflare Access assertion"})),
            )
                .into_response();
        };
        match state.auth.verify_cf_jwt(&token).await {
            Ok((_, seconds, _)) => seconds,
            Err(error) => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"detail": format!("Access JWT rejected: {error}")})),
                )
                    .into_response();
            }
        }
    } else {
        MAX_VIEWER_WS_LIFETIME_SECS.saturating_sub(1)
    };
    let is_ws_upgrade = headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if is_ws_upgrade && origin.is_none() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Missing Origin header for WebSocket upgrade"})),
        )
            .into_response();
    }
    if origin.is_some_and(|origin| !state.auth.config.origin_allowed(origin)) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Cross-origin viewer access forbidden"})),
        )
            .into_response();
    }
    let ttl = token_ttl.min(MAX_VIEWER_WS_LIFETIME_SECS);
    let mut response = Json(json!({
        "status": "authorized",
        "is_ws_upgrade": is_ws_upgrade,
        "expires_in": ttl
    }))
    .into_response();
    response
        .headers_mut()
        .insert("X-Viewer-Expires-In", ttl.to_string().parse().unwrap());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store, no-cache".parse().unwrap());
    response
}

async fn vnc_credentials(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    let headers = request.headers();
    if state.auth.config.cf_access_enabled {
        let Some(token) = extract_cf_jwt(headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Authentication required"})),
            )
                .into_response();
        };
        if state.auth.verify_cf_jwt(&token).await.is_err() {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Authentication required"})),
            )
                .into_response();
        }
    } else {
        let peer_ip = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|connect| connect.0.ip());
        let loopback = peer_ip.is_some_and(|ip| ip.is_loopback());
        let expected = &state.auth.config.local_gateway_viewer_token;
        let supplied = headers
            .get("x-local-gateway-viewer")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let trusted_gateway = peer_ip.is_some_and(|peer_ip| {
            !expected.is_empty()
                && supplied == expected
                && state.auth.config.is_trusted_proxy(peer_ip)
                && headers
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|host| {
                        matches!(host.split(':').next(), Some("localhost" | "127.0.0.1"))
                    })
        });
        if !loopback && !trusted_gateway {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "VNC credentials unavailable"})),
            )
                .into_response();
        }
    }
    let password = get_secret("VNC_PASSWORD", "");
    let mut response = Json(json!({"password": password})).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store, no-cache, must-revalidate, max-age=0"
            .parse()
            .unwrap(),
    );
    response
        .headers_mut()
        .insert(header::PRAGMA, "no-cache".parse().unwrap());
    response
        .headers_mut()
        .insert(header::EXPIRES, "0".parse().unwrap());
    response
}

async fn ws_novnc_proxy(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
    session_expiry: Option<axum::Extension<SessionExpiry>>,
) -> Response {
    let started = tokio::time::Instant::now();
    let origin = headers.get("origin").and_then(|value| value.to_str().ok());
    if !origin.is_some_and(|origin| state.auth.config.origin_allowed(origin)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (viewer_owner, token_expiry) = if state.auth.config.cf_access_enabled {
        let Some(token) = extract_cf_jwt(&headers) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let Some(session_expiry) = session_expiry else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        match state.auth.verify_cf_jwt(&token).await {
            Ok((email, _, token_expiry)) => (email, Some(token_expiry.min(session_expiry.0 .0))),
            Err(_) => return StatusCode::FORBIDDEN.into_response(),
        }
    } else {
        ("operator".to_string(), None)
    };
    let wall_clock_sample = SystemTime::now();
    let monotonic_sample = tokio::time::Instant::now();
    let deadline =
        viewer_session_deadline(started, monotonic_sample, wall_clock_sample, token_expiry);
    if deadline <= tokio::time::Instant::now() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| proxy_ws_to_runtime(socket, deadline, state, viewer_owner))
}

async fn proxy_ws_to_runtime(
    client_ws: WebSocket,
    deadline: tokio::time::Instant,
    state: AppState,
    viewer_owner: String,
) {
    let backend =
        std::env::var("JOB_APPLIER_DISPLAY_BACKEND").unwrap_or_else(|_| "wayland".to_string());
    let socket_path = std::env::var("RUNTIME_RFB_SOCKET").ok();
    let Some(ViewerUpstream::Wayland(stream)) =
        connect_viewer_upstream(&backend, socket_path.as_deref(), deadline).await
    else {
        return;
    };
    proxy_ws_to_unix(client_ws, stream, deadline, state, viewer_owner).await;
}

enum ViewerUpstream {
    Wayland(UnixStream),
}

async fn connect_viewer_upstream(
    display_backend: &str,
    socket_path: Option<&str>,
    deadline: tokio::time::Instant,
) -> Option<ViewerUpstream> {
    match display_backend {
        "wayland" => {
            let path = socket_path
                .filter(|path| !path.is_empty())
                .unwrap_or("/run/job-applier-viewer/rfb.sock");
            let stream = tokio::time::timeout_at(deadline, UnixStream::connect(path))
                .await
                .ok()?
                .ok()?;
            Some(ViewerUpstream::Wayland(stream))
        }
        _ => None,
    }
}

async fn acquire_takeover_fence() -> Option<job_applier_core::queue::TakeoverTransportGuard<'static>>
{
    loop {
        match takeover_lock().try_lock() {
            Ok(Some(guard)) => return Some(guard),
            Ok(None) => tokio::time::sleep(Duration::from_millis(10)).await,
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod resume_pdf_tests {
    use super::*;

    #[test]
    fn renders_pdf_bytes_from_private_temporary_storage() {
        let master = serde_json::json!({"contact": {"name": "Test Candidate"}});
        let bytes = render_resume_pdf_bytes(&master).unwrap();
        assert!(bytes.starts_with(b"%PDF-"));
    }
}

#[cfg(test)]
mod viewer_deadline_tests {
    use super::*;

    #[test]
    fn one_deadline_is_capped_by_jwt_expiry_and_five_minutes() {
        let started = tokio::time::Instant::now();
        let sample = started + Duration::from_secs(2);
        let wall_clock = UNIX_EPOCH + Duration::from_secs(1_000) + Duration::from_millis(750);
        assert_eq!(
            viewer_session_deadline(started, sample, wall_clock, Some(1_050)),
            sample + Duration::from_millis(49_250)
        );
        assert_eq!(
            viewer_session_deadline(started, sample, wall_clock, Some(1_600)),
            started + Duration::from_secs(MAX_VIEWER_WS_LIFETIME_SECS)
        );
        assert_eq!(
            viewer_session_deadline(started, sample, wall_clock, None),
            started + Duration::from_secs(MAX_VIEWER_WS_LIFETIME_SECS)
        );
        assert_eq!(
            viewer_session_deadline(started, sample, wall_clock, Some(1_000)),
            sample
        );
    }
}

#[cfg(test)]
mod wayland_viewer_health_tests {
    use super::*;

    #[test]
    fn health_reports_interrupted_publication_recovery() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("data/job-applier-import-interrupted/old");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("0"), b"old copy").unwrap();

        let (status, Json(body)) =
            health_response(root.path(), &root.path().join("data/job_applier.db"));

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "recovery needed");
    }

    #[test]
    fn health_checks_a_custom_database_parent() {
        let root = tempfile::tempdir().unwrap();
        let custom_parent = root.path().join("custom-db");
        let staging = custom_parent.join("job-applier-restore-interrupted/old");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("0"), b"old copy").unwrap();

        let (status, Json(body)) =
            health_response(root.path(), &custom_parent.join("job_applier.db"));

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "recovery needed");
    }

    #[test]
    fn health_reports_busy_when_live_restore_holds_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/job_applier.db");
        let staging = root.path().join("data/job-applier-restore-live");
        let operation_db = db_path.clone();
        let operation_staging = staging.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let operation = std::thread::spawn(move || {
            job_applier_core::db::exclusive_db_operation(
                Some(&operation_db),
                std::time::Duration::from_secs(3),
                || {
                    fs::create_dir_all(&operation_staging)?;
                    fs::write(
                        operation_staging.join("publication-in-progress"),
                        b"publishing",
                    )?;
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                    fs::remove_dir_all(&operation_staging)?;
                    Ok(())
                },
            )
        });
        started_rx.recv().unwrap();

        let (status, Json(body)) = health_response(root.path(), &db_path);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "busy, retry");

        finish_tx.send(()).unwrap();
        operation.join().unwrap().unwrap();
    }

    #[test]
    fn health_waits_for_live_restore_publication_to_finish() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/job_applier.db");
        let staging = root.path().join("data/job-applier-restore-live");
        let operation_db = db_path.clone();
        let operation_staging = staging.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let operation = std::thread::spawn(move || {
            job_applier_core::db::exclusive_db_operation(
                Some(&operation_db),
                std::time::Duration::from_secs(3),
                || {
                    fs::create_dir_all(&operation_staging)?;
                    fs::write(
                        operation_staging.join("publication-in-progress"),
                        b"publishing",
                    )?;
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                    fs::remove_dir_all(&operation_staging)?;
                    Ok(())
                },
            )
        });
        started_rx.recv().unwrap();

        let health_root = root.path().to_path_buf();
        let health_db = db_path.clone();
        let reader = std::thread::spawn(move || health_response(&health_root, &health_db).0);
        std::thread::sleep(std::time::Duration::from_millis(100));
        finish_tx.send(()).unwrap();
        operation.join().unwrap().unwrap();
        assert_eq!(reader.join().unwrap(), StatusCode::OK);
    }

    #[tokio::test]
    async fn viewer_upstream_allows_only_the_private_wayland_socket() {
        let socket_path = std::env::temp_dir().join(format!("rfb-{}.sock", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let unix_accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        assert!(matches!(
            connect_viewer_upstream(
                "wayland",
                Some(socket_path.to_str().unwrap()),
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await,
            Some(ViewerUpstream::Wayland(_))
        ));
        let (unix_stream, _) = unix_accept.await.unwrap();
        drop(unix_stream);
        std::fs::remove_file(socket_path).unwrap();

        assert!(connect_viewer_upstream(
            "x11",
            Some("/missing/wayland.sock"),
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .is_none());
        assert!(connect_viewer_upstream(
            "wayland",
            Some("/missing/wayland.sock"),
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .is_none());
    }

    #[test]
    fn wayland_health_requires_readable_novnc_assets_and_socket_configuration() {
        let dir = std::env::temp_dir().join(format!("novnc-health-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("app")).unwrap();
        fs::write(dir.join("vnc_lite.html"), b"viewer").unwrap();
        fs::write(dir.join("app/ui.js"), b"client").unwrap();

        assert!(check_wayland_viewer_assets(&dir, Some("/run/viewer/rfb.sock")).is_ok());
        assert!(check_wayland_viewer_assets(&dir, None).is_err());
        assert!(check_wayland_viewer_assets(&dir, Some("")).is_err());
        fs::remove_file(dir.join("app/ui.js")).unwrap();
        assert!(check_wayland_viewer_assets(&dir, Some("/run/viewer/rfb.sock")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod takeover_fence_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn release_waits_until_transport_send_finishes() {
        let send_started = Arc::new(AtomicBool::new(false));
        let release_finished = Arc::new(AtomicBool::new(false));
        let release_started = send_started.clone();
        let release_done = release_finished.clone();
        let _fence = acquire_takeover_fence().await.unwrap();
        let release = std::thread::spawn(move || {
            while !release_started.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let _guard = takeover_lock().lock().unwrap();
            release_done.store(true, Ordering::Release);
        });
        send_started.store(true, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!release_finished.load(Ordering::Acquire));
        drop(_fence);
        release.join().unwrap();
        assert!(release_finished.load(Ordering::Acquire));
    }
}

fn viewer_session_deadline(
    started: tokio::time::Instant,
    monotonic_sample: tokio::time::Instant,
    wall_clock_sample: SystemTime,
    token_expiry: Option<u64>,
) -> tokio::time::Instant {
    let max_deadline = started + Duration::from_secs(MAX_VIEWER_WS_LIFETIME_SECS);
    token_expiry.map_or(max_deadline, |expiry| {
        let now = wall_clock_sample
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let remaining = expiry
            .checked_sub(now.as_secs())
            .map(Duration::from_secs)
            .unwrap_or_default()
            .saturating_sub(Duration::from_nanos(u64::from(now.subsec_nanos())));
        max_deadline.min(monotonic_sample + remaining)
    })
}

fn viewer_input_lease_deadline(
    viewer_owner: &str,
    state: &AppState,
) -> Option<tokio::time::Instant> {
    let control = get_runtime_control(state.db_path.as_deref()).ok()?;
    let lease_expiry = control.manual_takeover_expires_at.as_deref()?;
    let expiry = chrono::NaiveDateTime::parse_from_str(lease_expiry, "%Y-%m-%d %H:%M:%S").ok()?;
    let now = chrono::Utc::now().naive_utc();
    let remaining = expiry.signed_duration_since(now).to_std().ok()?;
    if !worker_quiescence_acknowledged(state.db_path.as_deref()).unwrap_or(false)
        || !crate::rfb::viewer_input_authorized(
            viewer_owner,
            true,
            control.manual_takeover_owner.as_deref(),
        )
    {
        return None;
    }
    Some(tokio::time::Instant::now() + remaining)
}

async fn proxy_ws_to_unix(
    client_ws: WebSocket,
    upstream: UnixStream,
    deadline: tokio::time::Instant,
    state: AppState,
    viewer_owner: String,
) {
    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut upstream_rx, mut upstream_tx) = upstream.into_split();
    let parser = Arc::new(tokio::sync::Mutex::new(RfbClientParser::default()));
    let client_to_upstream = {
        let parser = parser.clone();
        async move {
            while let Some(Ok(message)) = client_rx.next().await {
                let bytes = match message {
                    Message::Binary(data) => data.to_vec(),
                    Message::Text(text) => text.as_bytes().to_vec(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Some(_fence) = acquire_takeover_fence().await else {
                    break;
                };
                let lease_deadline = viewer_input_lease_deadline(&viewer_owner, &state);
                let allow_input = lease_deadline.is_some();
                let Ok(bytes) = parser.lock().await.filter(&bytes, allow_input) else {
                    break;
                };
                if bytes.is_empty() {
                    continue;
                }
                let write_deadline = lease_deadline.map_or(deadline, |lease| lease.min(deadline));
                if !matches!(
                    tokio::time::timeout_at(write_deadline, upstream_tx.write_all(&bytes)).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        }
    };
    let upstream_to_client = {
        let parser = parser.clone();
        async move {
            let mut buffer = [0; 65536];
            while let Ok(size) = upstream_rx.read(&mut buffer).await {
                if size == 0 || parser.lock().await.observe_server(&buffer[..size]).is_err() {
                    break;
                }
                if client_tx
                    .send(Message::Binary(buffer[..size].to_vec().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    };
    tokio::select! {
        _ = tokio::time::sleep_until(deadline) => {}
        _ = client_to_upstream => {}
        _ = upstream_to_client => {}
    }
}

async fn api_stats(State(state): State<AppState>) -> impl IntoResponse {
    match get_stats(state.db_path.as_deref()) {
        Ok(stats) => {
            let pipeline = state.pipeline_status.read().await;
            let queue = get_connection(state.db_path.as_deref())
                .ok()
                .and_then(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*), SUM(LOWER(state) != 'skipped'), SUM(state = 'ready'), SUM(state = 'claimed'), SUM(state IN ('claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying')), SUM(state = 'retry_wait'), SUM(state IN ('auth_required', 'mfa_required', 'captcha_required', 'unknown_question', 'site_changed', 'ambiguous_submission')) FROM automation_jobs",
                        [],
                        |row| Ok(json!({
                            "total_jobs": row.get::<_, i64>(0)?,
                            "active_jobs": row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                            "ready": row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                            "claimed": row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                            "in_progress": row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                            "retry_wait": row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                            "exceptions": row.get::<_, Option<i64>>(6)?.unwrap_or(0)
                        })),
                    ).ok()
                })
                .unwrap_or_else(|| json!({"total_jobs": 0, "active_jobs": 0, "ready": 0, "claimed": 0, "in_progress": 0, "retry_wait": 0, "exceptions": 0}));
            let applied_folders = if stats.applied == 0 {
                std::fs::read_dir(state.output_dir.join("applied"))
                    .ok()
                    .map(|entries| {
                        entries
                            .filter_map(Result::ok)
                            .filter(|entry| entry.path().is_dir())
                            .count()
                    })
                    .unwrap_or(0)
            } else {
                stats.applied
            };
            let pending = if stats.pending == 0 {
                std::fs::read_dir(state.output_dir.join("applications"))
                    .ok()
                    .map(|entries| {
                        entries
                            .filter_map(Result::ok)
                            .filter(|entry| entry.path().is_dir())
                            .count()
                    })
                    .unwrap_or(0)
            } else {
                stats.pending
            };
            Json(json!({
                "pending": pending,
                "applied_folders": applied_folders,
                "applied": applied_folders,
                "tracker": stats.tracker,
                "db": {"total_records": stats.total, "applied": stats.applied, "auto_filled": stats.auto_filled, "pending": stats.pending, "failed": stats.failed, "validation_failed": stats.validation_failed, "skipped": stats.skipped, "platforms": stats.platforms, "queue": queue},
                "queue": queue,
                "pipeline": {"is_running": pipeline.get("running").and_then(Value::as_bool).unwrap_or(false), "status": pipeline.get("status").cloned().unwrap_or_else(|| json!("idle"))}
            })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct AppsQuery {
    status: Option<String>,
    search: Option<String>,
    filter: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    queue_only: Option<bool>,
}

struct AppAutomationMetadata {
    state: Option<String>,
    job_id: Option<String>,
    lease_owner: Option<String>,
    checkpoint: Option<String>,
    attempt_count: i64,
    attempt_status: Option<String>,
    error_message: Option<String>,
}

async fn api_list_applications(
    State(state): State<AppState>,
    Query(q): Query<AppsQuery>,
) -> Response {
    let all_apps = match list_applications(None, state.db_path.as_deref()) {
        Ok(apps) => apps,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response()
        }
    };
    let connection = match get_connection(state.db_path.as_deref()) {
        Ok(connection) => connection,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response()
        }
    };
    let mut statement = match connection.prepare(
        "SELECT a.id, j.state, j.id, j.lease_owner, j.checkpoint, COALESCE(j.attempt_count, 0), j.error_message, att.outcome FROM applications a LEFT JOIN automation_jobs j ON j.app_id = a.id AND j.id = (SELECT id FROM automation_jobs WHERE app_id = a.id ORDER BY created_at DESC, id DESC LIMIT 1) LEFT JOIN application_attempts att ON att.app_id = a.id AND att.id = (SELECT id FROM application_attempts WHERE app_id = a.id ORDER BY created_at DESC, id DESC LIMIT 1)",
    ) {
        Ok(statement) => statement,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response()
        }
    };
    let latest_metadata = match statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                AppAutomationMetadata {
                    state: row.get(1)?,
                    job_id: row.get(2)?,
                    lease_owner: row.get(3)?,
                    checkpoint: row.get(4)?,
                    attempt_count: row.get(5)?,
                    error_message: row.get(6)?,
                    attempt_status: row.get(7)?,
                },
            ))
        })
        .and_then(|rows| rows.collect::<Result<HashMap<_, _>, _>>())
    {
        Ok(metadata) => metadata,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response()
        }
    };
    let explicit_scope = q
        .filter
        .as_deref()
        .filter(|scope| !scope.is_empty())
        .map(|scope| scope.trim().to_lowercase());
    let queue_only = explicit_scope.is_none() && q.queue_only.unwrap_or(true);
    let scope = explicit_scope
        .as_deref()
        .filter(|scope| !scope.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if queue_only {
                "queue".into()
            } else {
                "legacy_inventory".into()
            }
        });
    let status = q.status.as_deref().map(str::trim).unwrap_or("");
    let is_queued = |app: &job_applier_core::db::ApplicationRecord| {
        !matches!(app.status.to_lowercase().as_str(), "dismissed" | "skipped")
            && latest_metadata
                .get(&app.id)
                .and_then(|metadata| metadata.state.as_deref())
                .is_some_and(|job_state| !job_state.eq_ignore_ascii_case("skipped"))
    };
    let action_states = [
        "auth_required",
        "mfa_required",
        "captcha_required",
        "manual_takeover",
        "site_changed",
        "unknown_question",
        "action_required",
        "ambiguous_submission",
    ];
    let has_state = |app_id: &str, expected: &str| {
        latest_metadata
            .get(app_id)
            .and_then(|metadata| metadata.state.as_deref())
            .is_some_and(|state| state.eq_ignore_ascii_case(expected))
    };
    let action_required = |state: &str| {
        action_states
            .iter()
            .any(|expected| state.eq_ignore_ascii_case(expected))
    };
    let counts = json!({
        "all": all_apps.iter().filter(|app| !app.status.eq_ignore_ascii_case("dismissed")).count(),
        "queued": all_apps.iter().filter(|app| is_queued(app)).count(),
        "action_required": all_apps.iter().filter(|app| latest_metadata.get(&app.id).and_then(|metadata| metadata.state.as_deref()).is_some_and(action_required)).count(),
        "pending": all_apps.iter().filter(|app| matches!(app.status.to_lowercase().as_str(), "pending" | "auto_filled")).count(),
        "applied": all_apps.iter().filter(|app| app.status.eq_ignore_ascii_case("applied") || has_state(&app.id, "applied")).count(),
        "skipped": all_apps.iter().filter(|app| matches!(app.status.to_lowercase().as_str(), "skipped" | "dismissed") || has_state(&app.id, "skipped")).count(),
        "failed": all_apps.iter().filter(|app| matches!(app.status.to_lowercase().as_str(), "failed" | "validation_failed") || has_state(&app.id, "failed_permanent")).count()
    });
    let search = q
        .search
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_lowercase();
    let rows = all_apps
        .into_iter()
        .filter(|app| {
            let status_matches = status.is_empty() || app.status.eq_ignore_ascii_case(status);
            let search_matches = search.is_empty()
                || app.company.to_lowercase().contains(&search)
                || app.title.to_lowercase().contains(&search)
                || app.job_url.to_lowercase().contains(&search);
            let job_state = latest_metadata
                .get(&app.id)
                .and_then(|metadata| metadata.state.as_deref());
            let scope_matches = match scope.as_str() {
                "queue" | "queued" => is_queued(app),
                "action_required" => job_state.is_some_and(action_required),
                "pending" => matches!(
                    app.status.to_lowercase().as_str(),
                    "pending" | "auto_filled"
                ),
                "applied" => {
                    app.status.eq_ignore_ascii_case("applied")
                        || job_state.is_some_and(|state| state.eq_ignore_ascii_case("applied"))
                }
                "skipped" => {
                    matches!(app.status.to_lowercase().as_str(), "skipped" | "dismissed")
                        || job_state.is_some_and(|state| state.eq_ignore_ascii_case("skipped"))
                }
                "failed" => {
                    matches!(
                        app.status.to_lowercase().as_str(),
                        "failed" | "validation_failed"
                    ) || job_state
                        .is_some_and(|state| state.eq_ignore_ascii_case("failed_permanent"))
                }
                "all" => !app.status.eq_ignore_ascii_case("dismissed"),
                "legacy_inventory" => true,
                _ => false,
            };
            status_matches && search_matches && scope_matches
        })
        .collect::<Vec<_>>();
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    if explicit_scope.is_none() && !queue_only && rows.is_empty() {
        let mut folders = fs::read_dir(state.output_dir.join("applications"))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .filter(|path| {
                search.is_empty()
                    || path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&search)
            })
            .collect::<Vec<_>>();
        folders.sort_by_key(|path| {
            std::cmp::Reverse(
                path.metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok(),
            )
        });
        let total = folders.len();
        let items = folders.into_iter().skip(offset).take(limit).map(|folder| {
            let info = parse_app_folder_info(&folder);
            let filename = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let created_at = folder.metadata().and_then(|metadata| metadata.modified()).ok().map(|time| chrono::DateTime::<chrono::Local>::from(time).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
            json!({
                "id": filename,
                "company": info.company,
                "title": info.title,
                "job_url": info.job_url,
                "cv_filename": info.cv_name,
                "has_cover_letter": info.has_cover_letter == "Yes",
                "cover_letter_preview": if info.cover_letter_text.is_empty() { String::new() } else { format!("{}...", info.cover_letter_text.chars().take(160).collect::<String>()) },
                "pdf_url": if info.cv_name == "None" { String::new() } else { format!("/files/applications/{filename}/{}", info.cv_name) },
                "created_at": created_at
            })
        }).collect::<Vec<_>>();
        return Json(json!({"items": items, "total": total, "offset": offset, "limit": limit, "scope": scope, "counts": counts})).into_response();
    }

    let total = rows.len();
    let items = rows.into_iter().skip(offset).take(limit).map(|app| {
        let folder_name = if app.folder_name.is_empty() { app.id.clone() } else { app.folder_name.clone() };
        let found = ["applications", "applied"].into_iter().find_map(|kind| {
            let folder = safe_artifact_folder(&state.output_dir.join(kind), &folder_name).ok()?;
            folder.is_dir().then_some((kind, folder))
        });
        let (cover_letter_preview, pdf_url, has_artifacts) = if let Some((kind, folder)) = found {
            let preview = safe_artifact_file(&folder, "cover_letter.txt")
                .ok()
                .and_then(|path| fs::read_to_string(path).ok())
                .map(|text| format!("{}...", text.chars().take(160).collect::<String>()))
                .unwrap_or_default();
            let pdf = if app.cv_filename.is_empty() || app.cv_filename == "None" { String::new() } else { format!("/files/{kind}/{folder_name}/{}", app.cv_filename) };
            (preview, pdf, true)
        } else { (String::new(), String::new(), false) };
        let metadata = latest_metadata.get(&app.id);
        let job_state = metadata.and_then(|metadata| metadata.state.as_deref());
        json!({
            "id": app.id, "company": app.company, "title": app.title, "job_url": app.job_url,
            "platform": app.platform, "status": app.status, "submission_type": app.submission_type,
            "cv_filename": app.cv_filename, "has_cover_letter": app.has_cover_letter,
            "cover_letter_preview": cover_letter_preview, "pdf_url": pdf_url, "created_at": app.created_at,
            "automation_state": job_state, "job_state": job_state,
            "job_id": metadata.and_then(|metadata| metadata.job_id.as_deref()),
            "lease_owner": metadata.and_then(|metadata| metadata.lease_owner.as_deref()),
            "retry_count": metadata.map(|metadata| metadata.attempt_count).unwrap_or(0),
            "checkpoint": metadata.and_then(|metadata| metadata.checkpoint.as_deref()),
            "attempt_status": metadata.and_then(|metadata| metadata.attempt_status.as_deref()),
            "error_message": metadata.and_then(|metadata| metadata.error_message.as_deref()),
            "folder_name": folder_name, "has_artifacts": has_artifacts
        })
    }).collect::<Vec<_>>();
    Json(json!({"items": items, "total": total, "offset": offset, "limit": limit, "scope": scope, "counts": counts})).into_response()
}

fn path_contains_symlink(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return true;
    };
    let mut current = root.to_path_buf();
    let mut paths = vec![current.clone()];
    for component in relative.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            paths.push(current.clone());
        } else {
            return true;
        }
    }
    paths.into_iter().any(|path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
    })
}

async fn api_files(State(state): State<AppState>, AxumPath(path): AxumPath<String>) -> Response {
    let relative = Path::new(&path);
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    }
    let mut parts = relative.components().filter_map(|part| match part {
        Component::Normal(value) => value.to_str(),
        _ => None,
    });
    let Some(root_name) = parts.next() else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    };
    let (artifact_root, file_path) = match root_name {
        "applications" => {
            let Some(folder) = parts.next() else {
                return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
                    .into_response();
            };
            let remaining = parts.collect::<Vec<_>>();
            let app_root = state.output_dir.join("applications");
            let mut folder_name = folder.to_owned();
            if !app_root.join(&folder_name).is_dir() {
                if let Ok(Some(app)) = get_application(folder, state.db_path.as_deref()) {
                    folder_name = if app.folder_name.is_empty() {
                        app.id
                    } else {
                        app.folder_name
                    };
                }
            }
            if validate_folder_name(&folder_name).is_err() {
                return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
                    .into_response();
            }
            let Ok(artifact_root) = safe_artifact_folder(&app_root, &folder_name) else {
                return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
                    .into_response();
            };
            let file_path = artifact_root.join(remaining.join("/"));
            (app_root, file_path)
        }
        "applied" => {
            let artifact_root = state.output_dir.join("applied");
            let file_path = artifact_root.join(parts.collect::<Vec<_>>().join("/"));
            (artifact_root, file_path)
        }
        _ => return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response(),
    };
    if ensure_no_symlink_components(&artifact_root).is_err()
        || path_contains_symlink(&artifact_root, &file_path)
    {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    }
    let Ok(root) = artifact_root.canonicalize() else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    };
    let Ok(canonical) = file_path.canonicalize() else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    };
    if !canonical.starts_with(&root) || !canonical.is_file() {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    }
    let body = match fs::read(&canonical) {
        Ok(bytes) => bytes,
        Err(_) => {
            return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response()
        }
    };
    let extension = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let content_type = match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "json" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "svg" => "image/svg+xml",
        "xml" => "application/xml",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        _ => "application/octet-stream",
    };
    let active_content = matches!(
        extension.as_str(),
        "html" | "htm" | "svg" | "xml" | "js" | "mjs"
    );
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if active_content {
        response = response.header(header::CONTENT_DISPOSITION, "attachment");
    } else {
        response = response.header("content-security-policy", "default-src 'none'; sandbox");
    }
    response.body(axum::body::Body::from(body)).unwrap()
}

async fn api_not_found() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
}

async fn api_get_application(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    match get_application(&app_id, state.db_path.as_deref()) {
        Ok(Some(app)) => {
            let root = state.output_dir.clone();
            let folder_name = if app.folder_name.is_empty() {
                &app.id
            } else {
                &app.folder_name
            };
            let found = ["applications", "applied"].into_iter().find_map(|kind| {
                let folder = safe_artifact_folder(&root.join(kind), folder_name).ok()?;
                folder.is_dir().then_some((kind, folder))
            });
            if let Some((kind, folder)) = found {
                let info = parse_app_folder_info_with_cv(&folder, &app.cv_filename);
                let tailored = safe_artifact_file(&folder, "tailored_resume.json")
                    .ok()
                    .and_then(|path| fs::read_to_string(path).ok())
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or_else(|| json!({}));
                let bookmarklet =
                    job_applier_automation::autofill_script::generate_autofill_bookmarklet(
                        &load_candidate_profile(None),
                        &info.cover_letter_text,
                        &info.cv_path,
                    );
                let file_url = |name: &str| {
                    if name == "None" || name.is_empty() {
                        String::new()
                    } else {
                        format!("/files/{kind}/{folder_name}/{name}")
                    }
                };
                Json(json!({
                    "id": app.id, "company": info.company, "title": info.title, "job_url": info.job_url,
                    "cv_filename": info.cv_name, "cv_pdf_url": file_url(&info.cv_name),
                    "cover_letter": info.cover_letter_text, "tailored_resume": tailored,
                    "bookmarklet": bookmarklet,
                    "proof_screenshot_url": if safe_artifact_file(&folder, "submission_proof.png").is_ok_and(|path| path.is_file()) { file_url("submission_proof.png") } else { String::new() },
                    "fail_screenshot_url": if safe_artifact_file(&folder, "submission_failed.png").is_ok_and(|path| path.is_file()) { file_url("submission_failed.png") } else { String::new() }
                })).into_response()
            } else {
                Json(json!({"id": app.id, "company": app.company, "title": app.title, "job_url": app.job_url,
                    "cv_filename": "", "cv_pdf_url": "", "cover_letter": "", "tailored_resume": {},
                    "bookmarklet": "", "proof_screenshot_url": "", "fail_screenshot_url": "", "has_artifacts": false
                })).into_response()
            }
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Application not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_delete_application(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = match get_application(&app_id, state.db_path.as_deref()) {
        Ok(Some(app)) => app,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response();
        }
    };
    let folder_name = if app.folder_name.is_empty() {
        app.id.as_str()
    } else {
        app.folder_name.as_str()
    };
    match dismiss_application(&app_id, state.db_path.as_deref()) {
        Ok(true) => {
            let folder = ["applications", "applied"].into_iter().find_map(|kind| {
                safe_artifact_folder(&state.output_dir.join(kind), folder_name)
                    .ok()
                    .filter(|path| path.is_dir())
            });
            if let Some(folder) = folder {
                if let Err(error) = fs::remove_dir_all(folder) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "detail": format!("Application dismissed but folder cleanup failed: {error}")
                        })),
                    )
                        .into_response();
                }
            }
            let _ = sync_tracker_csv(state.db_path.as_deref(), None);
            Json(json!({
                "status": "success",
                "message": "Application dismissed and removed from queue"
            }))
            .into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Application not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_update_cover_letter(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let text = body
        .get("cover_letter")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if let Ok(Some(app)) = get_application(&app_id, state.db_path.as_deref()) {
        let folder_name = if app.folder_name.is_empty() {
            &app.id
        } else {
            &app.folder_name
        };
        if validate_folder_name(folder_name).is_err() {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response();
        }
        let folder = ["applications", "applied"]
            .into_iter()
            .find_map(|kind| {
                let path = safe_artifact_folder(&state.output_dir.join(kind), folder_name).ok()?;
                path.is_dir().then_some(path)
            })
            .or_else(|| {
                safe_artifact_folder(&state.output_dir.join("applications"), folder_name).ok()
            });
        let Some(folder) = folder else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response();
        };
        let write_result = (|| -> anyhow::Result<()> {
            fs::create_dir_all(&folder)?;
            let path = safe_artifact_file(&folder, "cover_letter.txt")?;
            fs::write(path, text)?;
            Ok(())
        })();
        if let Err(error) = write_result {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": format!("Failed to update cover letter: {error}")})),
            )
                .into_response();
        }
        return Json(json!({"status": "success", "message": "Cover letter updated"}))
            .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"detail": "Application not found"})),
    )
        .into_response()
}

async fn api_regenerate_cv(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    let Ok(Some(app)) = get_application(&app_id, state.db_path.as_deref()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Application not found"})),
        )
            .into_response();
    };
    let Ok(master) = load_master_resume(None) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "Master resume missing"})),
        )
            .into_response();
    };
    let folder = match safe_artifact_folder(
        &get_project_root().join("output").join("applications"),
        if app.folder_name.is_empty() {
            &app.id
        } else {
            &app.folder_name
        },
    ) {
        Ok(folder) => folder,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response();
        }
    };
    match tailor_and_generate(&master, &app.company, &app.title, "", &app.job_url, &folder).await {
        Ok(b) => Json(json!({"status": "regenerated", "pdf_path": b.pdf_path})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

const MAX_BATCH_APPLY: u64 = 100;
/// One check can take 12 seconds, so a large batch must not check in sequence.
const ACTIVITY_CHECK_CONCURRENCY: usize = 10;

fn detail_response(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

/// The Rust worker only makes offline previews, so no other mode is accepted.
fn require_assisted_mode(body: &Value) -> Result<(), Response> {
    match body.get("mode") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(mode)) if mode == "assisted" => Ok(()),
        _ => Err(detail_response(
            StatusCode::BAD_REQUEST,
            "Only 'assisted' mode is supported: this worker makes offline previews and never submits.",
        )),
    }
}

fn queue_halt_reason(db_path: Option<&Path>) -> Option<&'static str> {
    match get_runtime_control(db_path) {
        Ok(control) if control.is_stopped => Some("Automation is stopped by the emergency stop."),
        Ok(control) if control.is_paused => Some("Automation is paused."),
        Ok(_) => None,
        Err(_) => Some("Automation state could not be read."),
    }
}

fn enqueue_unless_live(app: &ApplicationRecord, db_path: Option<&Path>) -> Result<String, String> {
    let lower = app.platform.trim().to_lowercase();
    let adapter = if lower.is_empty() { "generic" } else { &lower };
    enqueue_or_requeue_job(&app.id, adapter, 5, db_path).map_err(|e| e.to_string())
}

async fn api_apply_one(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) = require_assisted_mode(&body) {
        return response;
    }
    let Ok(Some(app)) = get_application(&app_id, state.db_path.as_deref()) else {
        return detail_response(StatusCode::NOT_FOUND, "Application not found");
    };
    match enqueue_unless_live(&app, state.db_path.as_deref()) {
        Ok(job_id) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "queued",
                "job_id": job_id,
                "app_id": app.id,
                "message": format!("Queued {} for an offline preview.", app.company)
            })),
        )
            .into_response(),
        Err(error) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn api_batch_apply(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    batch_apply_with(state, body, |url| async move {
        let result = check_job_active(&url).await;
        (result.is_active, result.reason)
    })
    .await
}

/// Batch apply with an injectable job activity check.
async fn batch_apply_with<F, Fut>(state: AppState, body: Value, is_active: F) -> Response
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = (bool, String)>,
{
    if let Err(response) = require_assisted_mode(&body) {
        return response;
    }
    let db_path = state.db_path.as_deref();
    let ids: Vec<&str> = body
        .get("app_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let count = match body.get("count") {
        None | Some(Value::Null) => Some(5),
        Some(value) => value.as_u64(),
    };
    let Some(count) = count.filter(|n| (1..=MAX_BATCH_APPLY).contains(n)) else {
        return detail_response(
            StatusCode::BAD_REQUEST,
            format!("count must be between 1 and {MAX_BATCH_APPLY}"),
        );
    };
    if ids.len() as u64 > MAX_BATCH_APPLY {
        return detail_response(
            StatusCode::BAD_REQUEST,
            format!("At most {MAX_BATCH_APPLY} applications can be queued at once"),
        );
    }
    if let Some(reason) = queue_halt_reason(db_path) {
        return detail_response(
            StatusCode::CONFLICT,
            format!("{reason} Nothing was queued."),
        );
    }

    let apps: Vec<ApplicationRecord> = if ids.is_empty() {
        let mut pending = match list_applications(Some("pending"), db_path) {
            Ok(apps) => apps,
            Err(error) => {
                return detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        };
        let tried = match app_ids_with_jobs(db_path) {
            Ok(ids) => ids,
            Err(error) => {
                return detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        };
        // Newest first, but a job that was tried before must not block new ones.
        pending.sort_by(|a, b| {
            let key = |app: &ApplicationRecord| tried.contains(&app.id);
            key(a)
                .cmp(&key(b))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        pending
            .into_iter()
            .filter(|app| !has_live_job(&app.id, db_path).unwrap_or(true))
            .take(count as usize)
            .collect()
    } else {
        ids.iter()
            .filter_map(|id| get_application(id, db_path).ok().flatten())
            .collect()
    };

    let is_active = &is_active;
    let checks: Vec<(ApplicationRecord, bool, String)> = stream::iter(apps)
        .map(|app| async move {
            if !app.job_url.starts_with("http") {
                return (app, false, "Invalid job URL".to_string());
            }
            let (active, reason) = is_active(app.job_url.clone()).await;
            (app, active, reason)
        })
        .buffered(ACTIVITY_CHECK_CONCURRENCY)
        .collect()
        .await;

    // The checks take time; the operator can stop the queue meanwhile.
    if let Some(reason) = queue_halt_reason(db_path) {
        return detail_response(
            StatusCode::CONFLICT,
            format!("{reason} Nothing was queued."),
        );
    }
    let mut job_ids = Vec::new();
    let mut skipped = Vec::new();
    for (app, active, reason) in checks {
        if !active {
            skipped.push(json!({"app_id": app.id, "reason": reason}));
            continue;
        }
        match enqueue_unless_live(&app, db_path) {
            Ok(job_id) => job_ids.push(job_id),
            Err(error) => skipped.push(json!({"app_id": app.id, "reason": error})),
        }
    }

    if job_ids.is_empty() {
        let detail = format!(
            "No applications were queued ({} skipped: not verified as active, or no eligible job).",
            skipped.len()
        );
        return (
            StatusCode::CONFLICT,
            Json(json!({"detail": detail, "skipped": skipped})),
        )
            .into_response();
    }
    let queued = job_ids.len();
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "queued",
            "queued_count": queued,
            "job_ids": job_ids,
            "skipped": skipped,
            "message": format!("Queued {queued} applications for offline preview.")
        })),
    )
        .into_response()
}

async fn api_mark_done(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = match get_application(&app_id, state.db_path.as_deref()) {
        Ok(Some(app)) => app,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response()
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response()
        }
    };
    let folder_name = if app.folder_name.is_empty() {
        &app.id
    } else {
        &app.folder_name
    };
    if validate_folder_name(folder_name).is_err() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Application not found"})),
        )
            .into_response();
    }
    let source = match safe_artifact_folder(&state.output_dir.join("applications"), folder_name) {
        Ok(path) => path,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response();
        }
    };
    let target = match safe_artifact_folder(&state.output_dir.join("applied"), folder_name) {
        Ok(path) => path,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Application not found"})),
            )
                .into_response();
        }
    };
    if !source.is_dir() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Application not found"})),
        )
            .into_response();
    }
    if target.exists() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"detail": "Application already exists in applied"})),
        )
            .into_response();
    }
    let info = parse_app_folder_info_with_cv(&source, &app.cv_filename);
    let job_url = if info.job_url.trim().is_empty() || info.job_url == "URL not found" {
        app.job_url.clone()
    } else {
        info.job_url.clone()
    };
    if let Err(error) = fs::create_dir_all(target.parent().unwrap_or(&state.output_dir))
        .and_then(|_| fs::rename(&source, &target))
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Failed to mark application done: {error}")})),
        )
            .into_response();
    }

    let update = (|| -> Result<(), String> {
        let mut connection = get_connection(state.db_path.as_deref()).map_err(|e| e.to_string())?;
        let transaction = connection.transaction().map_err(|e| e.to_string())?;
        let changed = transaction
            .execute(
                "UPDATE applications SET company = ?1, title = ?2, job_url = ?3, status = 'applied', submission_type = 'web_dashboard', notes = 'Marked as done from Web Dashboard', has_cover_letter = ?4, has_artifacts = 1, updated_at = ?5 WHERE id = ?6",
                rusqlite::params![info.company, info.title, job_url, info.has_cover_letter == "Yes", job_applier_core::utils::now_local_str(), app_id],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("Application not found".into());
        }
        transaction
            .execute(
                "UPDATE automation_jobs SET state = 'applied', is_cancelled = 0, lease_owner = NULL, lease_expires_at = NULL, fencing_generation = fencing_generation + 1, error_code = NULL, error_message = NULL, updated_at = ?1 WHERE app_id = ?2 AND state IN ('ready', 'retry_wait', 'claimed', 'navigating', 'filling', 'validating', 'auth_required', 'mfa_required', 'captcha_required', 'unknown_question', 'site_changed')",
                rusqlite::params![job_applier_core::utils::now_local_str(), app_id],
            )
            .map_err(|e| e.to_string())?;
        transaction.commit().map_err(|e| e.to_string())
    })();
    if let Err(error) = update {
        let _ = fs::rename(&target, &source);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Failed to mark application done: {error}")})),
        )
            .into_response();
    }
    Json(json!({"status": "success", "message": format!("Moved to applied: {}", target.file_name().unwrap_or_default().to_string_lossy())})).into_response()
}

async fn api_app_diagnostics(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    let Ok(folder) = safe_artifact_folder(&state.output_dir.join("applications"), &app_id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    };
    if !folder.is_dir() {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    }
    let Ok(diag) = safe_artifact_file(&folder, "diagnostics.json") else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    };
    let data: Value = fs::read_to_string(diag)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    Json(json!({
        "app_id": app_id,
        "diagnostics": data,
        "dom_url": "",
        "failed_screenshot_url": "",
        "has_dom_dump": false,
        "has_failed_screenshot": false,
        "has_proof_screenshot": false,
        "proof_screenshot_url": ""
    }))
    .into_response()
}

async fn api_prune_dupes(State(state): State<AppState>) -> impl IntoResponse {
    match prune_duplicate_applications(state.db_path.as_deref()) {
        Ok(removed) => {
            let _ = sync_tracker_csv(state.db_path.as_deref(), None);
            let pruned = removed.len();
            Json(json!({
                "status": "success",
                "pruned_count": pruned,
                "message": format!("Pruned {pruned} duplicate applications."),
                "removed": pruned,
                "ids": removed
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_prune_inactive(State(state): State<AppState>) -> impl IntoResponse {
    let apps = list_applications(Some("pending"), state.db_path.as_deref()).unwrap_or_default();
    let mut removed = Vec::new();
    for app in apps {
        let res = check_job_active(&app.job_url).await;
        if !res.is_active {
            let _ = delete_application(&app.id, state.db_path.as_deref());
            removed.push(app.id);
        }
    }
    let _ = sync_tracker_csv(state.db_path.as_deref(), None);
    let pruned = removed.len();
    Json(json!({
        "status": "success",
        "pruned_count": pruned,
        "message": format!("Pruned {pruned} inactive applications."),
        "removed": pruned,
        "ids": removed
    }))
}

/// Location of a queued package: the tailored resume, else a token in the folder name.
fn package_location(apps_dir: &Path, folder_name: &str) -> Option<String> {
    let from_resume = safe_artifact_folder(apps_dir, folder_name)
        .ok()
        .and_then(|folder| safe_artifact_file(&folder, "tailored_resume.json").ok())
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|data| Some(data.get("job_location")?.as_str()?.trim().to_string()))
        .filter(|location| !location.is_empty());
    from_resume.or_else(|| {
        const TOKENS: [&str; 13] = [
            "remote",
            "bucharest",
            "romania",
            "uk",
            "emea",
            "germany",
            "france",
            "netherlands",
            "us",
            "usa",
            "amer",
            "latam",
            "apac",
        ];
        folder_name
            .to_lowercase()
            .split('_')
            .find(|part| TOKENS.contains(part))
            .map(str::to_string)
    })
}

async fn api_prune_by_region(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let region = body.get("region").and_then(Value::as_str).unwrap_or("EMEA");
    let strict = body.get("strict").and_then(Value::as_bool).unwrap_or(true);
    let countries = string_list(&body, "countries").unwrap_or_default();
    let accept_all = region.eq_ignore_ascii_case("GLOBAL") && countries.is_empty();
    let scope = RegionScope::new(region, strict).with_countries(&countries);
    let apps_dir = state.output_dir.join("applications");
    let db_path = state.db_path.as_deref();

    let mut removed = Vec::new();
    for app in list_applications(Some("pending"), db_path).unwrap_or_default() {
        let folder_name = if app.folder_name.is_empty() {
            &app.id
        } else {
            &app.folder_name
        };
        // Unknown and unqualified remote locations are kept.
        let Some(location) = package_location(&apps_dir, folder_name) else {
            continue;
        };
        if accept_all || location.eq_ignore_ascii_case("remote") || scope.matches(&location, "") {
            continue;
        }
        let note = format!("Pruned non-matching region ({region}): {location}");
        if update_application_status(&app.id, "skipped", None, Some(&note), None, db_path)
            .unwrap_or(false)
        {
            removed.push(app.id);
        }
    }
    let _ = sync_tracker_csv(db_path, None);
    let pruned = removed.len();
    Json(json!({
        "status": "success",
        "pruned_count": pruned,
        "message": format!("Pruned {pruned} applications outside the region."),
        "removed": pruned,
        "ids": removed
    }))
}

async fn api_cleanup(State(state): State<AppState>, Json(body): Json<Value>) -> impl IntoResponse {
    let applications_dir = state.output_dir.join("applications");
    if !applications_dir.exists() {
        return Json(json!({"status": "success", "removed_count": 0, "remaining_count": 0}));
    }
    let older_than_days = body
        .get("older_than_days")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let cutoff = std::time::Duration::from_secs(older_than_days.max(0) as u64 * 86_400);
    let mut removed = 0;
    if let Ok(entries) = fs::read_dir(&applications_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let expired = older_than_days <= 0
                || path
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age > cutoff);
            if expired && fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }
    let remaining = fs::read_dir(&applications_dir)
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .count()
        })
        .unwrap_or(0);
    Json(json!({
        "status": "success",
        "message": format!("Cleaned up {removed} old applications. {remaining} remaining."),
        "removed_count": removed,
        "remaining_count": remaining
    }))
}

async fn api_clear_failed(State(state): State<AppState>) -> impl IntoResponse {
    let db_path = state.db_path.as_deref();
    let mut count = 0usize;
    for status in ["failed", "validation_failed"] {
        for app in list_applications(Some(status), db_path).unwrap_or_default() {
            if delete_application(&app.id, db_path).unwrap_or(false) {
                count += 1;
            }
        }
    }
    Json(json!({
        "status": "success",
        "message": format!("Cleared {count} failed applications."),
        "removed_count": count,
        "cleared": count
    }))
}

fn automation_status_job(db_path: Option<&std::path::Path>, selector: &str) -> Option<Value> {
    let conn = get_connection(db_path).ok()?;
    let sql = match selector {
        "browser_owner" => "SELECT j.id, j.app_id, j.adapter, j.adapter_version, j.state, j.priority, j.lease_owner, j.lease_expires_at, j.fencing_generation, j.checkpoint, j.attempt_count, j.max_retries, j.next_retry_at, j.error_code, j.error_message, j.is_cancelled, j.created_at, j.updated_at, a.company, a.title, a.job_url FROM automation_jobs j JOIN applications a ON a.id = j.app_id JOIN runtime_control rc ON rc.browser_job_id = j.id WHERE rc.id = 1 AND rc.browser_session_generation = j.fencing_generation AND rc.browser_active = 1 AND rc.browser_is_closed = 0 AND j.state IN ('claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying', 'auth_required', 'mfa_required', 'captcha_required', 'unknown_question', 'ambiguous_submission') LIMIT 1;",
        "active" => "SELECT j.id, j.app_id, j.adapter, j.adapter_version, j.state, j.priority, j.lease_owner, j.lease_expires_at, j.fencing_generation, j.checkpoint, j.attempt_count, j.max_retries, j.next_retry_at, j.error_code, j.error_message, j.is_cancelled, j.created_at, j.updated_at, a.company, a.title, a.job_url FROM automation_jobs j JOIN applications a ON a.id = j.app_id WHERE j.state IN ('claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying', 'auth_required', 'mfa_required', 'captcha_required', 'unknown_question', 'ambiguous_submission') ORDER BY j.updated_at DESC LIMIT 1;",
        _ => "SELECT j.id, j.app_id, j.adapter, j.adapter_version, j.state, j.priority, j.lease_owner, j.lease_expires_at, j.fencing_generation, j.checkpoint, j.attempt_count, j.max_retries, j.next_retry_at, j.error_code, j.error_message, j.is_cancelled, j.created_at, j.updated_at, a.company, a.title, a.job_url FROM automation_jobs j JOIN applications a ON a.id = j.app_id ORDER BY j.updated_at DESC LIMIT 1;",
    };
    conn.query_row(sql, [], |row| {
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "app_id": row.get::<_, String>(1)?,
            "adapter": row.get::<_, String>(2)?,
            "adapter_version": row.get::<_, String>(3)?,
            "state": row.get::<_, String>(4)?,
            "priority": row.get::<_, i64>(5)?,
            "lease_owner": row.get::<_, Option<String>>(6)?,
            "lease_expires_at": row.get::<_, Option<String>>(7)?,
            "fencing_generation": row.get::<_, i64>(8)?,
            "checkpoint": row.get::<_, Option<String>>(9)?,
            "attempt_count": row.get::<_, i64>(10)?,
            "max_retries": row.get::<_, i64>(11)?,
            "next_retry_at": row.get::<_, Option<String>>(12)?,
            "error_code": row.get::<_, Option<String>>(13)?,
            "error_message": row.get::<_, Option<String>>(14)?,
            "is_cancelled": row.get::<_, i64>(15)?,
            "created_at": row.get::<_, String>(16)?,
            "updated_at": row.get::<_, String>(17)?,
            "company": row.get::<_, String>(18)?,
            "title": row.get::<_, String>(19)?,
            "job_url": row.get::<_, String>(20)?
        }))
    })
    .ok()
}

async fn api_automation_status(State(state): State<AppState>) -> impl IntoResponse {
    let rc = get_runtime_control(state.db_path.as_deref()).ok();
    let counts = get_automation_funnel(state.db_path.as_deref()).unwrap_or_default();
    let count = |name: &str| *counts.get(name).unwrap_or(&0);
    let in_progress = [
        "claimed",
        "navigating",
        "filling",
        "validating",
        "submit_intent",
        "verifying",
    ]
    .iter()
    .map(|state| count(state))
    .sum::<i64>();
    let exceptions = [
        "auth_required",
        "mfa_required",
        "captcha_required",
        "unknown_question",
        "site_changed",
        "ambiguous_submission",
    ]
    .iter()
    .map(|state| count(state))
    .sum::<i64>();
    let queue = json!({
        "ready": count("ready"),
        "claimed": count("claimed"),
        "in_progress": in_progress,
        "retry_wait": count("retry_wait"),
        "applied": count("applied"),
        "exceptions": exceptions,
        "total_jobs": counts.values().sum::<i64>()
    });
    let browser_owner_job = automation_status_job(state.db_path.as_deref(), "browser_owner");
    let active_job = browser_owner_job
        .clone()
        .or_else(|| automation_status_job(state.db_path.as_deref(), "active"));
    let latest_job = automation_status_job(state.db_path.as_deref(), "latest");
    let waiting_for_code = rc
        .as_ref()
        .is_some_and(|control| control.is_waiting_for_code);
    let mut status = json!({
        "active_job": active_job.clone(),
        "app_id": "",
        "browser_active": rc.as_ref().is_some_and(|control| control.browser_active),
        "browser_is_closed": rc.as_ref().map(|control| control.browser_is_closed).unwrap_or(true),
        "browser_job_id": browser_owner_job.as_ref().and_then(|job| job.get("id")).cloned().or_else(|| rc.as_ref().and_then(|control| control.browser_job_id.clone().map(Value::String))).unwrap_or(Value::Null),
        "company": "",
        "details": {},
        "is_active": false,
        "is_paused": rc.as_ref().is_some_and(|control| control.is_paused),
        "is_stopped": rc.as_ref().is_some_and(|control| control.is_stopped),
        "is_waiting_for_code": waiting_for_code,
        "level": "INFO",
        "message": if waiting_for_code { "🔑 Security verification code required! Check your email or SMS and submit the code below." } else { "Ready" },
        "progress_pct": 0,
        "queue": queue,
        "started_at": "",
        "step": if waiting_for_code { "verification_code_required" } else { "idle" },
        "title": "",
        "updated_at": ""
    });

    if let Some(job) = active_job.as_ref().or(latest_job.as_ref()) {
        let job_state = job
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("claimed");
        let company = job
            .get("company")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| job.get("app_id").and_then(Value::as_str))
            .unwrap_or("");
        let title = job.get("title").and_then(Value::as_str).unwrap_or("");
        let error = job
            .get("error_message")
            .and_then(Value::as_str)
            .unwrap_or("");
        status["app_id"] = job.get("app_id").cloned().unwrap_or(json!(""));
        status["company"] = json!(company);
        status["title"] = json!(title);
        if active_job.is_some() {
            status["is_active"] = json!(true);
        } else if ["applied", "failed_permanent", "site_changed", "cancelled"].contains(&job_state)
        {
            status["is_active"] = json!(false);
        }
        let hud = match job_state {
            "ready" => Some((
                10,
                "enqueued",
                format!(
                    "Application for {company} queued for processing (Job ID: {}).",
                    job["id"]
                ),
            )),
            "claimed" => Some((
                20,
                "claimed",
                format!("Worker claimed application for {company}."),
            )),
            "navigating" => Some((
                40,
                "navigating",
                format!("Navigating to {company} application page..."),
            )),
            "filling" => Some((
                60,
                "filling",
                format!("Filling {company} application form fields..."),
            )),
            "validating" => Some((
                80,
                "validating",
                format!("Validating {company} fields and documents..."),
            )),
            "submit_intent" => Some((
                90,
                "submitting",
                format!("Submitting application for {company}..."),
            )),
            "verifying" => Some((
                95,
                "verifying",
                format!("Verifying {company} submission confirmation..."),
            )),
            "applied" => Some((
                100,
                "applied",
                format!("Application for {company} successfully verified and submitted!"),
            )),
            "auth_required" => Some((
                50,
                "auth_required",
                "Authentication required. Open Browser View and log in; automation remains paused."
                    .to_string(),
            )),
            "mfa_required" => Some((
                50,
                "mfa_required",
                "MFA code required - operator takeover needed.".to_string(),
            )),
            "captcha_required" => Some((
                50,
                "captcha_required",
                "CAPTCHA detected - operator takeover needed.".to_string(),
            )),
            "unknown_question" => Some((
                70,
                "unknown_question",
                "Novel screening question requires review.".to_string(),
            )),
            "ambiguous_submission" => Some((
                90,
                "ambiguous_submission",
                format!("Submission outcome uncertain for {company}. Automatic retry paused."),
            )),
            "site_changed" => Some((
                0,
                "failed",
                format!(
                    "Failed: {}",
                    if error.is_empty() {
                        "Application site or artifacts changed."
                    } else {
                        error
                    }
                ),
            )),
            "failed_permanent" => Some((
                0,
                "failed",
                format!(
                    "Failed: {}",
                    if error.is_empty() {
                        "Application submission rejected."
                    } else {
                        error
                    }
                ),
            )),
            "retry_wait" => Some((
                20,
                "retry_wait",
                format!("Waiting to retry application for {company}."),
            )),
            "cancelled" => Some((
                0,
                "cancelled",
                format!(
                    "Job cancelled: {}",
                    if error.is_empty() {
                        "User requested."
                    } else {
                        error
                    }
                ),
            )),
            _ => None,
        };
        if let Some((pct, step, message)) = hud {
            status["progress_pct"] = json!(pct);
            status["step"] = json!(step);
            status["message"] = json!(message);
        }
    }
    Json(status)
}

async fn api_automation_funnel(State(state): State<AppState>) -> Response {
    let states = get_automation_funnel(state.db_path.as_deref()).unwrap_or_default();
    let result = (|| -> Result<Value, String> {
        let connection = get_connection(state.db_path.as_deref()).map_err(|e| e.to_string())?;
        let mut outcomes = HashMap::new();
        let mut statement = connection
            .prepare("SELECT outcome, COUNT(*) FROM application_attempts GROUP BY outcome")
            .map_err(|e| e.to_string())?;
        for row in statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?
                        .unwrap_or_else(|| "unknown".into()),
                    row.get::<_, i64>(1)?,
                ))
            })
            .map_err(|e| e.to_string())?
        {
            let (outcome, count) = row.map_err(|e| e.to_string())?;
            outcomes.insert(outcome, count);
        }
        let count = |sql: &str| {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .map_err(|e| e.to_string())
        };
        let verified = count("SELECT COUNT(*) FROM application_attempts WHERE outcome = 'applied' AND confirmation_evidence IS NOT NULL AND confirmation_evidence != ''")?;
        let manual = count("SELECT COUNT(*) FROM applications WHERE status = 'applied' AND COALESCE(submission_type, 'manual') != 'autonomous_browser'")?;
        let jobs_with_attempt = count("SELECT COUNT(*) FROM automation_jobs j WHERE EXISTS (SELECT 1 FROM application_attempts a WHERE a.job_id = j.id) OR EXISTS (SELECT 1 FROM automation_events e WHERE e.job_id = j.id)")?;
        let runnable = if get_runtime_control(state.db_path.as_deref())
            .map(|control| control.is_paused || control.is_stopped)
            .unwrap_or(false)
        {
            0
        } else {
            count("SELECT COUNT(*) FROM automation_jobs WHERE is_cancelled = 0 AND (state = 'ready' OR (state = 'retry_wait' AND (next_retry_at IS NULL OR next_retry_at <= datetime('now', 'localtime'))) OR (state IN ('claimed', 'navigating', 'filling', 'validating') AND lease_expires_at IS NOT NULL AND lease_expires_at <= datetime('now', 'localtime')))")?
        };
        let total: i64 = states.values().sum();
        let attempts_total: i64 = outcomes.values().sum();
        let auth_jobs = ["auth_required", "mfa_required", "captcha_required"]
            .iter()
            .map(|name| states.get(*name).copied().unwrap_or(0))
            .sum::<i64>();
        let auth_attempts = ["auth_required", "mfa_required", "captcha_required"]
            .iter()
            .map(|name| outcomes.get(*name).copied().unwrap_or(0))
            .sum::<i64>();
        let site_jobs = states.get("site_changed").copied().unwrap_or(0);
        let site_attempts = outcomes.get("site_changed").copied().unwrap_or(0);
        let permanent = states.get("failed_permanent").copied().unwrap_or(0);
        let retries = states.get("retry_wait").copied().unwrap_or(0);
        let skipped = states.get("skipped").copied().unwrap_or(0);
        let generated = artifact_entry_count(&state.output_dir.join("applications"));
        let applied = artifact_entry_count(&state.output_dir.join("applied"));
        Ok(json!({
            "verified_autonomous_submissions": verified,
            "manual_applied": manual,
            "generated_artifacts": generated + applied,
            "applied_artifacts": applied,
            "unqueued_artifacts": (generated + applied - total).max(0),
            "jobs_tracked": total,
            "runnable_jobs": runnable,
            "jobs_queued": total,
            "jobs_with_attempt": jobs_with_attempt,
            "current_auth_blocked_jobs": auth_jobs,
            "current_site_changed_jobs": site_jobs,
            "historical_auth_blocked_attempts": auth_attempts,
            "historical_site_changed_attempts": site_attempts,
            "total_attempts": attempts_total,
            "current_permanent_failures": permanent,
            "current_retry_wait_jobs": retries,
            "current_skipped_jobs": skipped,
            "jobs_attempted": jobs_with_attempt,
            "auth_required": auth_attempts,
            "site_changed": site_attempts,
            "permanent_failures": permanent,
            "retries": retries,
            "unknown": outcomes.get("unknown").copied().unwrap_or(0),
            "jobs_total": total,
            "attempts_total": attempts_total,
            "deprecated_fields": ["jobs_attempted", "auth_required", "site_changed"],
            "job_states": states,
            "attempt_outcomes": outcomes
        }))
    })();
    match result {
        Ok(body) => Json(body).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error})),
        )
            .into_response(),
    }
}

fn artifact_entry_count(path: &Path) -> i64 {
    fs::read_dir(path)
        .ok()
        .map(|entries| entries.flatten().count() as i64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct EventsQuery {
    after: Option<i64>,
    replay: Option<bool>,
}

async fn api_automation_events(
    State(state): State<AppState>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
    session_expiry: Option<axum::Extension<SessionExpiry>>,
) -> Response {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            (!s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| s.parse::<i64>().ok())
                .flatten()
        });
    let initial_events = list_events(None, None, 1, state.db_path.as_deref()).unwrap_or_default();
    let latest = initial_events
        .first()
        .and_then(|e| e.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cursor = q.after.or(last_event_id).unwrap_or_else(|| {
        if q.replay.unwrap_or(false) {
            0
        } else {
            latest
        }
    });
    let queue = get_queue_stats(state.db_path.as_deref()).unwrap_or_else(|_| json!({}));
    let notification_stats = get_connection(state.db_path.as_deref())
        .ok()
        .and_then(|connection| {
            connection.query_row(
                "SELECT COALESCE(SUM(CASE WHEN acknowledged = 0 THEN 1 ELSE 0 END), 0), COALESCE(MAX(id), 0) FROM notifications",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            ).ok()
        })
        .unwrap_or_default();
    let snapshot = json!({
        "queue": queue,
        "latest_event_id": latest,
        "unread_notifications": notification_stats.0,
        "notifications_latest_id": notification_stats.1,
        "timestamp": job_applier_core::utils::now_local_str()
    });
    let first = format!("id: {latest}\nevent: snapshot\ndata: {snapshot}\n\n");
    let initial = stream::once(async move { Ok::<_, std::convert::Infallible>(first) });
    let session_expiry = session_expiry.map(|expiry| (expiry.0).0).or_else(|| {
        state
            .auth
            .config
            .cf_access_enabled
            .then(|| (chrono::Utc::now().timestamp() + 3600) as u64)
    });
    let db_path = state.db_path;
    let events = stream::unfold(
        (
            cursor,
            tokio::time::interval(Duration::from_secs(1)),
            db_path,
            session_expiry,
            false,
        ),
        |(mut cursor, mut interval, db_path, session_expiry, expired)| async move {
            if expired {
                return None;
            }
            interval.tick().await;
            if session_expiry
                .is_some_and(|expires_at| chrono::Utc::now().timestamp() as u64 >= expires_at)
            {
                let data = json!({"message": "Session expired, reauthentication required"});
                let output = format!("id: {cursor}\nevent: expired\ndata: {data}\n\n");
                return Some((
                    Ok::<_, std::convert::Infallible>(output),
                    (cursor, interval, db_path, session_expiry, true),
                ));
            }
            let rows = list_events_after(cursor, 50, db_path.as_deref()).unwrap_or_default();
            let mut output = String::new();
            for event in rows {
                let id = event.get("id").and_then(Value::as_i64).unwrap_or(0);
                if id > cursor {
                    let kind = event
                        .get("event_type")
                        .and_then(Value::as_str)
                        .unwrap_or("message");
                    output.push_str(&format!("id: {id}\nevent: {kind}\ndata: {event}\n\n"));
                    cursor = cursor.max(id);
                }
            }
            if output.is_empty() {
                output = ": keep-alive\n\n".to_string();
            }
            Some((
                Ok::<_, std::convert::Infallible>(output),
                (cursor, interval, db_path, session_expiry, false),
            ))
        },
    );
    let mut response = Response::new(axum::body::Body::from_stream(initial.chain(events)));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    response
        .headers_mut()
        .insert(header::CONNECTION, "keep-alive".parse().unwrap());
    response
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    response
}

#[derive(Deserialize)]
struct ApplicationAutomationStatusQuery {
    job_id: Option<String>,
}

async fn api_app_automation_status(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    Query(query): Query<ApplicationAutomationStatusQuery>,
) -> impl IntoResponse {
    let _ = get_runtime_control(state.db_path.as_deref());
    let jobs = get_connection(state.db_path.as_deref())
        .ok()
        .and_then(|conn| {
            let mut statement = conn
                .prepare("SELECT job_id, app_id, attempt_id, attempt_number, state, step, outcome, last_event_id, worker_id, lease_generation, browser_job_id, submit_intent_at, started_at, completed_at, updated_at FROM automation_job_status WHERE app_id = ?1 AND (?2 IS NULL OR job_id = ?2) ORDER BY updated_at DESC, job_id ASC LIMIT 100;")
                .ok()?;
            let rows = statement
                .query_map(rusqlite::params![app_id, query.job_id], |row| {
                    Ok(json!({
                        "job_id": row.get::<_, String>(0)?,
                        "app_id": row.get::<_, String>(1)?,
                        "attempt_id": row.get::<_, Option<String>>(2)?,
                        "attempt_number": row.get::<_, Option<i64>>(3)?,
                        "state": row.get::<_, String>(4)?,
                        "step": row.get::<_, String>(5)?,
                        "outcome": row.get::<_, Option<String>>(6)?,
                        "last_event_id": row.get::<_, Option<i64>>(7)?,
                        "worker_id": row.get::<_, Option<String>>(8)?,
                        "lease_generation": row.get::<_, Option<i64>>(9)?,
                        "browser_job_id": row.get::<_, Option<String>>(10)?,
                        "submit_intent_at": row.get::<_, Option<String>>(11)?,
                        "started_at": row.get::<_, Option<String>>(12)?,
                        "completed_at": row.get::<_, Option<String>>(13)?,
                        "updated_at": row.get::<_, String>(14)?
                    }))
                })
                .ok()?;
            rows.collect::<Result<Vec<_>, _>>().ok()
        })
        .unwrap_or_default();
    Json(json!({"app_id": app_id, "jobs": jobs}))
}

async fn api_app_automation_events(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    Json(json!({
        "app_id": app_id,
        "events": list_events(None, Some(&app_id), 50, state.db_path.as_deref()).unwrap_or_default(),
        "has_more": false,
        "next_after": 0
    }))
}

async fn api_pause(State(state): State<AppState>) -> impl IntoResponse {
    let _ = set_runtime_pause(true, state.db_path.as_deref());
    Json(json!({"is_paused": true}))
}

async fn api_resume(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let owner = match takeover_request_owner(&state, &headers, Some("operator")).await {
        Ok(owner) => owner,
        Err(status) => return status.into_response(),
    };
    match resume_automation(&owner, state.db_path.as_deref()) {
        Ok(TakeoverResumeOutcome::Resumed) => {
            Json(json!({"is_paused": false, "is_stopped": false})).into_response()
        }
        Ok(TakeoverResumeOutcome::NotOwner) => StatusCode::FORBIDDEN.into_response(),
        Ok(TakeoverResumeOutcome::Unsafe(report)) => {
            (StatusCode::CONFLICT, Json(json!(report))).into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn api_stop(State(state): State<AppState>) -> impl IntoResponse {
    match emergency_stop("API emergency stop", state.db_path.as_deref(), None) {
        Ok(res) => Json(res).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_clear_state(State(state): State<AppState>) -> impl IntoResponse {
    let _ = clear_emergency_stop("API clear-state", state.db_path.as_deref(), None);
    Json(json!({"status": "cleared"}))
}

async fn api_cancel_job(
    State(state): State<AppState>,
    AxumPath(job_id): AxumPath<String>,
) -> impl IntoResponse {
    let ok = transition_job_state(
        &job_id,
        "cancelled",
        None,
        None,
        Some("cancelled"),
        None,
        None,
        state.db_path.as_deref(),
    )
    .unwrap_or(false);
    Json(json!({"cancelled": ok}))
}

async fn api_skip_job(
    State(state): State<AppState>,
    AxumPath(job_id): AxumPath<String>,
) -> impl IntoResponse {
    let ok = operator_transition_job_state(
        &job_id,
        "skipped",
        Some("skipped"),
        Some("skipped"),
        state.db_path.as_deref(),
    )
    .unwrap_or(false);
    Json(json!({"skipped": ok}))
}

async fn api_resolve_job(
    State(state): State<AppState>,
    AxumPath(job_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let resolution_type = body
        .get("resolution_type")
        .and_then(Value::as_str)
        .unwrap_or("continue");
    if !matches!(resolution_type, "continue" | "answer") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "resolution_type must be 'continue' or 'answer'"})),
        )
            .into_response();
    }
    let answer_value = body
        .get("answer_value")
        .and_then(Value::as_str)
        .unwrap_or("");
    let question_key = body
        .get("question_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if resolution_type == "answer"
        && (answer_value.trim().is_empty() || question_key.trim().is_empty())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "answer resolution requires non-empty question_key and answer_value"})),
        )
            .into_response();
    }
    let approved_scope = body
        .get("approved_scope")
        .and_then(Value::as_str)
        .unwrap_or("global");
    match resolve_automation_job(
        &job_id,
        resolution_type,
        answer_value,
        question_key,
        approved_scope,
        state.db_path.as_deref(),
    ) {
        Ok(resolved) => {
            Json(json!({"resolved": resolved, "resolution_type": resolution_type})).into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error.to_string()})),
        )
            .into_response(),
    }
}

async fn takeover_request_owner(
    state: &AppState,
    headers: &HeaderMap,
    requested: Option<&str>,
) -> Result<String, StatusCode> {
    if state.auth.config.cf_access_enabled {
        let token = extract_cf_jwt(headers).ok_or(StatusCode::UNAUTHORIZED)?;
        return state
            .auth
            .verify_cf_jwt(&token)
            .await
            .map(|(email, _, _)| email)
            .ok()
            .filter(|email| !email.is_empty())
            .ok_or(StatusCode::FORBIDDEN);
    }
    let owner = requested.unwrap_or("operator").trim().to_lowercase();
    Ok(if owner.is_empty() {
        "operator".into()
    } else {
        owner
    })
}

async fn api_takeover_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Ok(owner) = takeover_request_owner(&state, &headers, Some("operator")).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(control) = get_runtime_control(state.db_path.as_deref()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let active = control.manual_takeover_owner.is_some()
        && control
            .manual_takeover_expires_at
            .as_deref()
            .is_some_and(|expires| expires > now.as_str());
    let current_owner = active && control.manual_takeover_owner.as_deref() == Some(owner.as_str());
    Json(json!({
        "status": "success",
        "is_takeover_active": active,
        "owner": if active { control.manual_takeover_owner } else { None },
        "expires_at": if active { control.manual_takeover_expires_at } else { None },
        "is_current_owner": current_owner,
        "is_paused": control.is_paused,
        "is_stopped": control.is_stopped,
        "read_only": !current_owner
    }))
    .into_response()
}

async fn wait_for_worker_quiescence(db_path: Option<&std::path::Path>, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async {
        loop {
            if worker_quiescence_acknowledged(db_path).unwrap_or(false) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

async fn claim_takeover_after_quiescence(
    owner: &str,
    ttl: i64,
    db_path: Option<&std::path::Path>,
    timeout: Duration,
) -> Result<bool, job_applier_core::db::DbError> {
    if !claim_takeover(owner, ttl, db_path)? {
        return Ok(false);
    }
    if !wait_for_worker_quiescence(db_path, timeout).await {
        release_takeover(Some(owner), db_path)?;
        return Err(job_applier_core::db::DbError::Coordination(
            "Worker did not acknowledge quiescence; viewer input remains disabled.".into(),
        ));
    }
    Ok(true)
}

fn takeover_lease_seconds(body: &Value) -> Result<i64, Response> {
    let lease = match body.get("lease_seconds") {
        None => Some(300),
        Some(value) => value.as_i64(),
    };
    lease.filter(|s| (1..=300).contains(s)).ok_or_else(|| {
        detail_response(
            StatusCode::BAD_REQUEST,
            "lease_seconds must be an integer from 1 through 300",
        )
    })
}

/// Stored takeover expiry is naive UTC; the API states that explicitly.
fn takeover_expiry(db_path: Option<&Path>) -> Option<String> {
    let expires = get_runtime_control(db_path)
        .ok()?
        .manual_takeover_expires_at?;
    Some(format!("{}Z", expires.replacen(' ', "T", 1)))
}

async fn api_takeover_claim(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let requested = body.get("owner").and_then(|v| v.as_str());
    let owner = match takeover_request_owner(&state, &headers, requested).await {
        Ok(owner) => owner,
        Err(status) => return status.into_response(),
    };
    let lease = match takeover_lease_seconds(&body) {
        Ok(lease) => lease,
        Err(response) => return response,
    };
    let db_path = state.db_path.as_deref();
    match claim_takeover_after_quiescence(&owner, lease, db_path, Duration::from_secs(10)).await {
        Ok(true) => Json(json!({
            "status": "success",
            "claimed": true,
            "owner": owner,
            "lease_seconds": lease,
            "expires_at": takeover_expiry(db_path),
            "is_paused": true,
            "message": "Takeover lease granted. Automation worker paused."
        }))
        .into_response(),
        Ok(false) => (
            StatusCode::CONFLICT,
            Json(json!({"claimed": false, "detail": "Takeover is currently active by another user."})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"claimed": false, "detail": error.to_string()})),
        )
            .into_response(),
    }
}

async fn api_takeover_renew(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let requested = body.get("owner").and_then(|v| v.as_str());
    let owner = match takeover_request_owner(&state, &headers, requested).await {
        Ok(owner) => owner,
        Err(status) => return status.into_response(),
    };
    let lease = match takeover_lease_seconds(&body) {
        Ok(lease) => lease,
        Err(response) => return response,
    };
    let db_path = state.db_path.as_deref();
    match renew_takeover(&owner, lease, db_path) {
        Ok(true) => Json(json!({
            "status": "success",
            "renewed": true,
            "owner": owner,
            "lease_seconds": lease,
            "expires_at": takeover_expiry(db_path),
            "message": "Takeover lease renewed."
        }))
        .into_response(),
        Ok(false) => (
            StatusCode::CONFLICT,
            Json(json!({
                "renewed": false,
                "detail": "Takeover lease is no longer owned by this viewer or has expired."
            })),
        )
            .into_response(),
        Err(error) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn api_takeover_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let requested = body.get("owner").and_then(|v| v.as_str());
    let owner = match takeover_request_owner(&state, &headers, requested).await {
        Ok(owner) => owner,
        Err(status) => return status.into_response(),
    };
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    if force && state.auth.config.cf_access_enabled {
        return detail_response(
            StatusCode::FORBIDDEN,
            "Forced takeover release is not available to Access-authenticated viewers.",
        );
    }
    let db_path = state.db_path.as_deref();
    let current = match get_runtime_control(db_path) {
        Ok(control) => control.manual_takeover_owner,
        Err(error) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    if !force && current.is_some_and(|current| current != owner) {
        return detail_response(
            StatusCode::BAD_REQUEST,
            "Cannot release takeover: it is owned by another viewer.",
        );
    }
    match release_takeover((!force).then_some(owner.as_str()), db_path) {
        Ok(released) => Json(json!({
            "status": "success",
            "released": released,
            "message": "Takeover released. Automation remains paused until a safe resume."
        }))
        .into_response(),
        Err(error) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn api_takeover_resume(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let requested = body.get("owner").and_then(|v| v.as_str());
    let owner = match takeover_request_owner(&state, &headers, requested).await {
        Ok(owner) => owner,
        Err(status) => return status.into_response(),
    };
    match resume_takeover(&owner, state.db_path.as_deref()) {
        Ok(TakeoverResumeOutcome::Resumed) => Json(json!({"resumed": true})).into_response(),
        Ok(TakeoverResumeOutcome::NotOwner) => StatusCode::FORBIDDEN.into_response(),
        Ok(TakeoverResumeOutcome::Unsafe(report)) => {
            (StatusCode::CONFLICT, Json(json!(report))).into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn browser_login_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": "Browser login is disabled because the web container cannot launch through the protected runtime."
        })),
    )
        .into_response()
}

async fn api_takeover_reopen_auth() -> Response {
    browser_login_unavailable()
}

async fn api_submit_code(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if let Ok(conn) = job_applier_core::db::get_connection(state.db_path.as_deref()) {
        let _ = conn.execute(
            "UPDATE runtime_control SET pending_verification_code = ?1, is_waiting_for_code = 0 WHERE id = 1;",
            [code],
        );
    }
    Json(json!({"status": "submitted"}))
}

#[derive(Deserialize)]
struct NotificationsQuery {
    after: Option<String>,
    unread_only: Option<bool>,
    limit: Option<i64>,
}

async fn api_list_notifications(
    State(state): State<AppState>,
    Query(query): Query<NotificationsQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let unread_only = query.unread_only.unwrap_or(false);
    let items = match list_notifications_after(
        query.after.as_deref(),
        unread_only,
        limit,
        state.db_path.as_deref(),
    ) {
        Ok(items) => items,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response()
        }
    };
    let stats = get_connection(state.db_path.as_deref())
        .ok()
        .and_then(|connection| {
            connection
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(CASE WHEN acknowledged = 0 THEN 1 ELSE 0 END), 0), COALESCE(MAX(id), 0) FROM notifications",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
                )
                .ok()
        })
        .unwrap_or_default();
    let notifications = items
        .into_iter()
        .map(|item| {
            let details = item
                .details_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .unwrap_or_else(|| json!({}));
            json!({
                "id": item.id,
                "notification_id": item.notification_id,
                "job_id": item.job_id,
                "app_id": item.app_id,
                "event_id": item.event_id,
                "category": item.category,
                "severity": item.severity,
                "title": item.title,
                "message": item.message,
                "url": item.url,
                "details_json": item.details_json,
                "acknowledged": item.acknowledged,
                "acknowledged_at": item.acknowledged_at,
                "created_at": item.created_at,
                "details": details
            })
        })
        .collect::<Vec<_>>();
    Json(json!({
        "status": "success",
        "notifications": notifications,
        "total": stats.0,
        "unread_count": stats.1,
        "latest_id": stats.2
    }))
    .into_response()
}

async fn api_ack_notification(
    State(state): State<AppState>,
    AxumPath(nid): AxumPath<String>,
) -> impl IntoResponse {
    let ok = ack_notification(&nid, state.db_path.as_deref()).unwrap_or(false);
    if !ok {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Notification {nid} not found.")})),
        )
            .into_response();
    }
    Json(json!({"status": "success", "acknowledged": true})).into_response()
}

async fn api_ack_all_notifications(
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    let up_to_id = body.as_ref().and_then(|Json(b)| b.get("up_to_id"));
    let up_to_id = match up_to_id {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(id) => Some(id),
            None => return detail_response(StatusCode::BAD_REQUEST, "up_to_id must be an integer"),
        },
    };
    match ack_notifications(up_to_id, state.db_path.as_deref()) {
        Ok(n) => Json(json!({
            "status": "success",
            "acknowledged_count": n,
            "acknowledged": n,
            "message": format!("Acknowledged {n} notifications.")
        }))
        .into_response(),
        Err(error) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn api_delete_notification(
    State(state): State<AppState>,
    AxumPath(nid): AxumPath<String>,
) -> impl IntoResponse {
    let ok = delete_notification(&nid, state.db_path.as_deref()).unwrap_or(false);
    Json(json!({"deleted": ok}))
}

async fn api_clear_notifications(State(state): State<AppState>) -> impl IntoResponse {
    let n = clear_notifications(state.db_path.as_deref()).unwrap_or(0);
    Json(json!({"cleared": n}))
}

async fn api_dispatch_notifications(State(state): State<AppState>) -> impl IntoResponse {
    let sent = dispatch_outbox(state.db_path.as_deref()).await.unwrap_or(0);
    Json(json!({"sent": sent}))
}

async fn api_auth_status() -> impl IntoResponse {
    let auth = check_auth_status(None);
    let platform = |name: &str, login_url: &str| {
        let configured = auth.platforms.get(name).copied().unwrap_or(false);
        json!({
            "configured": configured,
            "login_url": login_url,
            "status": if configured { "logged_in" } else { "not_logged_in" }
        })
    };
    Json(json!({
        "browser": "chromium",
        "profile_dir": auth.profile_dir,
        "platforms": {
            "linkedin": platform("linkedin", "https://www.linkedin.com/login"),
            "bestjobs": platform("bestjobs", "https://www.bestjobs.eu/login"),
            "ejobs": platform("ejobs", "https://www.ejobs.ro/login"),
            "google": platform("google", "https://accounts.google.com")
        }
    }))
}

async fn api_auth_login() -> Response {
    browser_login_unavailable()
}

#[cfg(test)]
mod browser_login_route_tests {
    use super::*;

    #[tokio::test]
    async fn diagnostics_rejects_unsafe_application_folder_components() {
        let response = api_app_diagnostics(
            State(AppState::new(None)),
            AxumPath("../outside".to_string()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn diagnostics_returns_404_for_missing_or_symlinked_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::new(None);
        state.output_dir = dir.path().to_path_buf();
        let apps_dir = dir.path().join("applications");
        fs::create_dir_all(&apps_dir).unwrap();

        let missing =
            api_app_diagnostics(State(state.clone()), AxumPath("missing-app".to_string()))
                .await
                .into_response();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let app_dir = apps_dir.join("valid-app");
        fs::create_dir_all(&app_dir).unwrap();
        let secret = dir.path().join("secret.json");
        fs::write(&secret, r#"{"secret": true}"#).unwrap();
        std::os::unix::fs::symlink(&secret, app_dir.join("diagnostics.json")).unwrap();

        let symlinked =
            api_app_diagnostics(State(state.clone()), AxumPath("valid-app".to_string()))
                .await
                .into_response();
        assert_eq!(symlinked.status(), StatusCode::NOT_FOUND);

        fs::remove_file(app_dir.join("diagnostics.json")).unwrap();
        let empty = api_app_diagnostics(State(state.clone()), AxumPath("valid-app".to_string()))
            .await
            .into_response();
        assert_eq!(empty.status(), StatusCode::OK);

        fs::write(app_dir.join("diagnostics.json"), r#"{"step": "ok"}"#).unwrap();
        let ok = api_app_diagnostics(State(state), AxumPath("valid-app".to_string()))
            .await
            .into_response();
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn local_chromium_launch_routes_are_disabled_with_clear_error() {
        let responses = [api_auth_login().await, api_takeover_reopen_auth().await];
        for response in responses {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            let detail = String::from_utf8(body.to_vec()).unwrap();
            assert!(detail.contains("protected runtime"));
        }
    }

    #[tokio::test]
    async fn resolve_rejects_unsupported_resolution_type() {
        let response = api_resolve_job(
            State(AppState::new(None)),
            AxumPath("job".to_string()),
            Json(json!({"resolution_type": "applied"})),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert!(String::from_utf8(body.to_vec())
            .unwrap()
            .contains("resolution_type must be 'continue' or 'answer'"));
    }
}

async fn api_sync_chrome() -> impl IntoResponse {
    match sync_chrome_cookies(None) {
        Ok(msg) => Json(json!({"status": "ok", "message": msg})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct TrackerQuery {
    status: Option<String>,
}

async fn api_tracker(
    State(state): State<AppState>,
    Query(q): Query<TrackerQuery>,
) -> impl IntoResponse {
    let mut apps: Vec<_> = list_applications(None, state.db_path.as_deref())
        .unwrap_or_default()
        .into_iter()
        .filter(|app| !app.status.eq_ignore_ascii_case("dismissed"))
        .collect();
    if let Some(status) = q.status {
        apps.retain(|app| app.status.eq_ignore_ascii_case(status.trim()));
    }
    let mut records: Vec<Value> = apps
        .iter()
        .map(|app| {
            json!({
                "timestamp": app.updated_at,
                "company": app.company,
                "title": app.title,
                "job_url": app.job_url,
                "platform": app.platform,
                "status": app.status,
                "submission_type": app.submission_type,
                "cv_path": app.cv_filename,
                "proof_path": app.proof_screenshot,
                "notes": app.notes,
                "folder_name": app.folder_name,
                "id": app.id
            })
        })
        .collect();
    let mut applied_urls: HashSet<String> = records
        .iter()
        .filter_map(|record| record["job_url"].as_str())
        .filter(|url| !url.is_empty())
        .map(canonicalize_url)
        .collect();
    let applied_dir = state.output_dir.join("applied");
    if let Ok(entries) = fs::read_dir(&applied_dir) {
        for entry in entries.flatten().filter(|entry| entry.path().is_dir()) {
            let info = parse_app_folder_info(&entry.path());
            let canonical_url = canonicalize_url(info.job_url.trim());
            if !canonical_url.is_empty() && applied_urls.insert(canonical_url) {
                let timestamp = entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .map(|time| {
                        chrono::DateTime::<chrono::Local>::from(time)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_default();
                records.push(json!({
                    "timestamp": timestamp,
                    "company": info.company,
                    "title": info.title,
                    "job_url": info.job_url.trim(),
                    "platform": "Generic",
                    "status": "applied",
                    "submission_type": "folder_applied",
                    "cv_path": info.cv_path,
                    "proof_path": "",
                    "notes": "Application package in applied folder",
                    "folder_name": entry.file_name().to_string_lossy()
                }));
            }
        }
    }
    for record in &mut records {
        if record["folder_name"].as_str().is_none_or(str::is_empty) {
            let url = record["job_url"].as_str().unwrap_or_default();
            let canonical_url = canonicalize_url(url.trim());
            if let Ok(entries) = fs::read_dir(&applied_dir) {
                for entry in entries.flatten().filter(|entry| entry.path().is_dir()) {
                    let apply_url =
                        fs::read_to_string(entry.path().join("APPLY_HERE.txt")).unwrap_or_default();
                    if canonicalize_url(apply_url.trim()) == canonical_url {
                        record["folder_name"] = json!(entry.file_name().to_string_lossy());
                        break;
                    }
                }
            }
        }
    }
    let stats = get_stats(state.db_path.as_deref())
        .map(|stats| stats.tracker)
        .unwrap_or_default();
    let total = records.len();
    Json(json!({"records": records, "total": total, "stats": stats}))
}

async fn api_tracker_export(State(state): State<AppState>) -> impl IntoResponse {
    let apps = list_applications(None, state.db_path.as_deref()).unwrap_or_default();
    let csv = render_tracker_export_csv(&apps).unwrap_or_default();
    ([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], csv)
}

async fn api_tracker_update_status(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    };
    let (app_id, job_url, status) = (text("app_id"), text("job_url"), text("status"));
    if status.is_empty() || (app_id.is_empty() && job_url.is_empty()) {
        return detail_response(StatusCode::BAD_REQUEST, "Must provide job_url and status");
    }
    let notes = Some(text("notes")).filter(|notes| !notes.is_empty());
    let db_path = state.db_path.as_deref();
    let ids: Vec<String> = if app_id.is_empty() {
        let canonical = canonicalize_url(job_url);
        match list_applications(None, db_path) {
            Ok(apps) => apps
                .into_iter()
                .filter(|app| {
                    !app.job_url.trim().is_empty() && canonicalize_url(&app.job_url) == canonical
                })
                .map(|app| app.id)
                .collect(),
            Err(error) => {
                return detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        }
    } else {
        vec![app_id.to_string()]
    };

    let mut updated = 0usize;
    for id in ids {
        match update_application_status(&id, status, None, notes, None, db_path) {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(error) => {
                return detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        }
    }
    if updated == 0 {
        return detail_response(
            StatusCode::NOT_FOUND,
            "No tracked application matches that job",
        );
    }
    let _ = sync_tracker_csv(db_path, None);
    Json(json!({
        "status": "success",
        "updated": true,
        "message": format!("Updated {updated} application(s) to {status}")
    }))
    .into_response()
}

#[derive(Debug, Default)]
struct RequeueTarget {
    app_id: String,
    job_url: String,
    folder_name: String,
}

impl RequeueTarget {
    fn from_value(value: &Value) -> Option<Self> {
        let target = Self {
            app_id: value
                .get("app_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            job_url: value
                .get("job_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            folder_name: value
                .get("folder_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
        };
        if target.app_id.is_empty() && target.job_url.is_empty() && target.folder_name.is_empty() {
            None
        } else {
            Some(target)
        }
    }
}

#[derive(Debug)]
struct RequeuedItem {
    app_id: String,
    job_id: String,
    job_url: String,
    folder_name: String,
}

fn find_application_for_requeue(
    target: &RequeueTarget,
    db_path: Option<&Path>,
) -> Option<ApplicationRecord> {
    if !target.app_id.is_empty() {
        if let Ok(Some(app)) = get_application(&target.app_id, db_path) {
            return Some(app);
        }
    }
    let apps = list_applications(None, db_path).ok()?;
    if !target.job_url.is_empty() {
        if let Some(app) = apps.iter().find(|a| a.job_url.trim() == target.job_url) {
            return Some(app.clone());
        }
        let target_canonical = canonicalize_url(&target.job_url);
        if !target_canonical.is_empty() {
            if let Some(app) = apps
                .iter()
                .find(|a| canonicalize_url(a.job_url.trim()) == target_canonical)
            {
                return Some(app.clone());
            }
        }
    }
    if !target.folder_name.is_empty() {
        if let Some(app) = apps
            .iter()
            .find(|a| a.folder_name == target.folder_name || a.id == target.folder_name)
        {
            return Some(app.clone());
        }
    }
    None
}

fn find_applied_folder_for_requeue(
    applied_dir: &Path,
    candidate_folder_name: &str,
    job_url: &str,
) -> Option<PathBuf> {
    if !candidate_folder_name.is_empty() {
        if let Ok(path) = safe_artifact_folder(applied_dir, candidate_folder_name) {
            if path.is_dir() {
                return Some(path);
            }
        }
    }
    if !job_url.is_empty() && applied_dir.is_dir() {
        let target_canonical = canonicalize_url(job_url);
        if let Ok(entries) = fs::read_dir(applied_dir) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let Ok(folder_path) = safe_artifact_folder(applied_dir, &name) else {
                    continue;
                };
                if !folder_path.is_dir() {
                    continue;
                }
                let Ok(apply_file) = safe_artifact_file(&folder_path, "APPLY_HERE.txt") else {
                    continue;
                };
                if let Ok(contents) = fs::read_to_string(apply_file) {
                    let trimmed = contents.trim();
                    if trimmed == job_url
                        || (!target_canonical.is_empty()
                            && canonicalize_url(trimmed) == target_canonical)
                    {
                        return Some(folder_path);
                    }
                }
            }
        }
    }
    None
}

fn move_applied_folder_to_applications(
    found_applied_folder: &Path,
    apps_dir: &Path,
) -> Result<(String, PathBuf, Option<PathBuf>), String> {
    let folder_name = found_applied_folder
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid applied folder name".to_string())?
        .to_string();
    fs::create_dir_all(apps_dir)
        .map_err(|e| format!("Failed to create applications directory: {e}"))?;
    let target_dir = safe_artifact_folder(apps_dir, &folder_name)
        .map_err(|e| format!("Unsafe target folder: {e}"))?;
    // Keep the old queue folder until the whole requeue succeeds.
    let replaced = if target_dir.exists() {
        let aside = apps_dir.join(format!(".replaced-{}", uuid::Uuid::new_v4()));
        fs::rename(&target_dir, &aside)
            .map_err(|e| format!("Failed to set aside existing queue folder: {e}"))?;
        Some(aside)
    } else {
        None
    };
    if let Err(error) = fs::rename(found_applied_folder, &target_dir) {
        if let Some(aside) = &replaced {
            let _ = fs::rename(aside, &target_dir);
        }
        return Err(format!("Failed to move folder back to queue: {error}"));
    }
    Ok((folder_name, target_dir, replaced))
}

fn requeue_single_item(
    state: &AppState,
    target: &RequeueTarget,
    seen_app_ids: &mut HashSet<String>,
) -> Result<Option<RequeuedItem>, String> {
    let db_path = state.db_path.as_deref();
    let existing = find_application_for_requeue(target, db_path);
    if let Some(ref app) = existing {
        if seen_app_ids.contains(&app.id) {
            return Ok(None);
        }
    }

    let applied_dir = state.output_dir.join("applied");
    let apps_dir = state.output_dir.join("applications");
    let candidate_folder = if !target.folder_name.is_empty() {
        target.folder_name.as_str()
    } else {
        existing
            .as_ref()
            .map(|a| a.folder_name.as_str())
            .unwrap_or("")
    };
    let lookup_url = if !target.job_url.is_empty() {
        target.job_url.as_str()
    } else {
        existing.as_ref().map(|a| a.job_url.as_str()).unwrap_or("")
    };
    let found_applied_folder =
        find_applied_folder_for_requeue(&applied_dir, candidate_folder, lookup_url);

    if existing.is_none() && found_applied_folder.is_none() {
        return Ok(None);
    }

    if existing.is_none() {
        if let Some(ref folder_path) = found_applied_folder {
            if let Some(name) = folder_path.file_name().and_then(|n| n.to_str()) {
                if seen_app_ids.contains(name) {
                    return Ok(None);
                }
            }
        }
    }

    let mut moved_record: Option<(PathBuf, PathBuf, Option<PathBuf>)> = None;
    let moved_folder_name = if let Some(ref src_folder) = found_applied_folder {
        let (name, dest_dir, replaced) =
            move_applied_folder_to_applications(src_folder, &apps_dir)?;
        moved_record = Some((src_folder.clone(), dest_dir, replaced));
        name
    } else {
        String::new()
    };

    let now = job_applier_core::utils::now_local_str();
    let result: Result<(ApplicationRecord, String), String> = (|| {
        let updated_app = if let Some(mut app) = existing {
            app.status = "pending".to_string();
            if app.folder_name.is_empty() && !moved_folder_name.is_empty() {
                app.folder_name = moved_folder_name.clone();
            }
            if app.platform.trim().is_empty() && !app.job_url.trim().is_empty() {
                app.platform = detect_platform_from_url(app.job_url.trim());
            }
            app.updated_at = now.clone();
            app
        } else {
            let folder_path = moved_record
                .as_ref()
                .map(|(_, dest, _)| dest.as_path())
                .ok_or_else(|| "Applied folder disappeared during requeue".to_string())?;
            let info = parse_app_folder_info(folder_path);
            let final_job_url = if !target.job_url.is_empty() {
                target.job_url.clone()
            } else if !info.job_url.trim().is_empty() && info.job_url != "URL not found" {
                info.job_url.trim().to_string()
            } else {
                String::new()
            };
            let platform = if final_job_url.is_empty() {
                "Generic".to_string()
            } else {
                detect_platform_from_url(&final_job_url)
            };
            let cv_filename = Path::new(&info.cv_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            ApplicationRecord {
                id: moved_folder_name.clone(),
                company: info.company,
                title: info.title,
                job_url: final_job_url,
                platform,
                status: "pending".to_string(),
                submission_type: "manual".to_string(),
                folder_name: moved_folder_name.clone(),
                cv_filename,
                has_cover_letter: info.has_cover_letter == "Yes",
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: true,
                created_at: now.clone(),
                updated_at: now,
            }
        };

        upsert_application(&updated_app, db_path)
            .map_err(|e| format!("Failed to update application record: {e}"))?;
        let adapter = {
            let lower = updated_app.platform.trim().to_lowercase();
            if lower.is_empty() {
                "generic".to_string()
            } else {
                lower
            }
        };
        let job_id = enqueue_or_requeue_job(&updated_app.id, &adapter, 5, db_path)
            .map_err(|e| format!("Failed to enqueue automation job: {e}"))?;
        Ok((updated_app, job_id))
    })();

    match result {
        Ok((updated_app, job_id)) => {
            if let Some((_, _, Some(aside))) = &moved_record {
                let _ = fs::remove_dir_all(aside);
            }
            seen_app_ids.insert(updated_app.id.clone());
            let folder_name = if !moved_folder_name.is_empty() {
                moved_folder_name
            } else if !updated_app.folder_name.is_empty() {
                updated_app.folder_name
            } else {
                updated_app.id.clone()
            };
            Ok(Some(RequeuedItem {
                app_id: updated_app.id,
                job_id,
                job_url: updated_app.job_url,
                folder_name,
            }))
        }
        Err(error) => {
            if let Some((src_folder, dest_dir, replaced)) = moved_record {
                if fs::rename(&dest_dir, &src_folder).is_ok() {
                    if let Some(aside) = replaced {
                        let _ = fs::rename(aside, &dest_dir);
                    }
                }
            }
            Err(error)
        }
    }
}

async fn api_tracker_requeue(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(target) = RequeueTarget::from_value(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "detail": "Must provide job_url, folder_name, or app_id",
                "error": "Must provide job_url, folder_name, or app_id"
            })),
        )
            .into_response();
    };
    let mut seen = HashSet::new();
    match requeue_single_item(&state, &target, &mut seen) {
        Ok(Some(item)) => {
            let _ = sync_tracker_csv(state.db_path.as_deref(), None);
            let label = if !item.app_id.is_empty() {
                item.app_id.as_str()
            } else {
                item.job_url.as_str()
            };
            Json(json!({
                "status": "success",
                "requeued": true,
                "count": 1,
                "app_id": item.app_id,
                "job_id": item.job_id,
                "folder_name": item.folder_name,
                "message": format!("Successfully queued {label} for processing!")
            }))
            .into_response()
        }
        Ok(None) => Json(json!({
            "status": "not_found",
            "requeued": false,
            "count": 0,
            "message": "No matching application found to requeue"
        }))
        .into_response(),
        Err(detail) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": detail, "error": detail})),
        )
            .into_response(),
    }
}

async fn api_tracker_batch_requeue(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let requeue_all = body
        .get("requeue_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status_filter = body
        .get("status_filter")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));

    let mut targets: Vec<RequeueTarget> = Vec::new();
    if requeue_all {
        let mut seen_urls = HashSet::new();
        let mut seen_folders = HashSet::new();
        for app in list_applications(None, state.db_path.as_deref()).unwrap_or_default() {
            if status_filter.is_some_and(|filter| !app.status.eq_ignore_ascii_case(filter)) {
                continue;
            }
            if !app.job_url.trim().is_empty() {
                seen_urls.insert(canonicalize_url(app.job_url.trim()));
            }
            if !app.folder_name.is_empty() {
                seen_folders.insert(app.folder_name.clone());
            }
            seen_folders.insert(app.id.clone());
            targets.push(RequeueTarget {
                app_id: app.id,
                job_url: app.job_url,
                folder_name: app.folder_name,
            });
        }
        if status_filter.is_none_or(|filter| filter.eq_ignore_ascii_case("applied")) {
            let applied_dir = state.output_dir.join("applied");
            if let Ok(entries) = fs::read_dir(&applied_dir) {
                for entry in entries.flatten() {
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    let Ok(folder_path) = safe_artifact_folder(&applied_dir, &name) else {
                        continue;
                    };
                    if !folder_path.is_dir() || seen_folders.contains(&name) {
                        continue;
                    }
                    let info = parse_app_folder_info(&folder_path);
                    let job_url = if info.job_url == "URL not found" {
                        String::new()
                    } else {
                        info.job_url.trim().to_string()
                    };
                    let canon = canonicalize_url(&job_url);
                    if !canon.is_empty() && !seen_urls.insert(canon) {
                        continue;
                    }
                    seen_folders.insert(name.clone());
                    targets.push(RequeueTarget {
                        app_id: String::new(),
                        job_url,
                        folder_name: name,
                    });
                }
            }
        }
    } else {
        if let Some(items) = body.get("items").and_then(Value::as_array) {
            for item in items {
                if let Some(target) = RequeueTarget::from_value(item) {
                    targets.push(target);
                }
            }
        }
        if let Some(ids) = body.get("app_ids").and_then(Value::as_array) {
            for id in ids.iter().filter_map(Value::as_str).map(str::trim) {
                if !id.is_empty() {
                    targets.push(RequeueTarget {
                        app_id: id.to_string(),
                        ..Default::default()
                    });
                }
            }
        }
    }

    let mut seen_app_ids = HashSet::new();
    let mut enqueued = Vec::new();
    let mut failed = 0usize;
    for target in &targets {
        match requeue_single_item(&state, target, &mut seen_app_ids) {
            Ok(Some(item)) => enqueued.push(json!({
                "app_id": item.app_id,
                "job_id": item.job_id,
                "job_url": item.job_url,
                "folder_name": item.folder_name
            })),
            Ok(None) => {}
            Err(error) => {
                failed += 1;
                tracing::warn!(app_id = %target.app_id, %error, "Batch requeue item failed");
            }
        }
    }

    let _ = sync_tracker_csv(state.db_path.as_deref(), None);
    let count = enqueued.len();
    Json(json!({
        "success": true,
        "count": count,
        "requeued": count,
        "requeued_count": count,
        "failed": failed,
        "enqueued": enqueued
    }))
}

async fn api_export_zip(State(state): State<AppState>) -> impl IntoResponse {
    let staging = match tempfile::Builder::new()
        .prefix("job-applier-web-export-")
        .tempdir()
    {
        Ok(staging) => staging,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response();
        }
    };
    let tmp = staging.path().join("export.zip");
    match export_bundle(&tmp, state.db_path.as_deref(), state.output_dir.parent()) {
        Ok(_) => match fs::read(&tmp) {
            Ok(bytes) => (
                [
                    (header::CONTENT_TYPE, "application/zip"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"job_applier_backup.zip\"",
                    ),
                ],
                bytes,
            )
                .into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": error.to_string()})),
            )
                .into_response(),
        },
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string()})),
        )
            .into_response(),
    }
}

fn main_resume_available() -> bool {
    get_project_root()
        .join("data")
        .join("master_resume.json")
        .is_file()
}

async fn api_import(State(state): State<AppState>, mut multipart: Multipart) -> Response {
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) if field.name() == Some("file") => {
                return import_uploaded_bundle(state, field).await;
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(error) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": error.to_string()})),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [{"type": "missing", "loc": ["body", "file"], "msg": "Field required", "input": null}]})),
    )
        .into_response()
}

async fn import_uploaded_bundle(
    state: AppState,
    mut field: axum::extract::multipart::Field<'_>,
) -> Response {
    let filename = field.file_name().unwrap_or_default().to_owned();
    if filename.is_empty() || !filename.ends_with(".zip") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Only .zip backup bundles are supported."})),
        )
            .into_response();
    }

    let export_dir = state.output_dir.join("exports");
    if let Err(error) = fs::create_dir_all(&export_dir) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Import failed: {error}")})),
        )
            .into_response();
    }
    let mut temp = match tempfile::Builder::new()
        .prefix("_temp_import_")
        .suffix(".zip")
        .tempfile_in(export_dir)
    {
        Ok(temp) => temp,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": format!("Import failed: {error}")})),
            )
                .into_response()
        }
    };
    let mut uploaded_bytes = 0usize;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                uploaded_bytes = match uploaded_bytes.checked_add(chunk.len()) {
                    Some(size) if size <= MAX_IMPORT_REQUEST_BYTES => size,
                    _ => {
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({"detail": "Import exceeds the compressed size limit"})),
                        )
                            .into_response();
                    }
                };
                if let Err(error) = temp.write_all(&chunk) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"detail": format!("Import failed: {error}")})),
                    )
                        .into_response();
                }
            }
            Ok(None) => break,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"detail": format!("Import failed: {error}")})),
                )
                    .into_response();
            }
        }
    }

    let root = state.output_dir.parent().map(Path::to_path_buf);
    match import_bundle_report(temp.path(), state.db_path.as_deref(), root.as_deref()) {
        Ok(report) => {
            let message = format!(
                "Successfully imported {} applications and merged {} records.",
                report.imported_applications, report.merged_db_records
            );
            let body = json!({
                "status": report.status,
                "message": message,
                "warning": null,
                "report": report
            });
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(error) => {
            let detail = format!("Database merge from backup bundle failed: {error}");
            let report = json!({
                "status": "failed",
                "imported_applications": 0,
                "imported_applied": 0,
                "merged_db_records": 0,
                "manifest": {},
                "error": detail
            });
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"status": "failed", "message": detail, "report": report})),
            )
                .into_response()
        }
    }
}

async fn api_resume_main() -> impl IntoResponse {
    if !main_resume_available() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Main resume is not available"})),
        )
            .into_response();
    }
    match load_master_resume(None) {
        Ok(val) => Json(val).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

fn render_resume_pdf_bytes(master: &Value) -> anyhow::Result<Vec<u8>> {
    let private_dir = tempfile::Builder::new()
        .prefix("job-applier-resume-")
        .tempdir()?;
    let path = private_dir.path().join("resume.pdf");
    generate_resume_pdf(master, &path)?;
    Ok(fs::read(path)?)
}

async fn api_resume_main_pdf() -> impl IntoResponse {
    if !main_resume_available() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Main resume is not available"})),
        )
            .into_response();
    }
    let Ok(master) = load_master_resume(None) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Master resume not found"})),
        )
            .into_response();
    };
    match render_resume_pdf_bytes(&master) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/pdf")], bytes).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string()})),
        )
            .into_response(),
    }
}

async fn api_get_profile() -> impl IntoResponse {
    let mut profile: Value =
        serde_json::from_str(include_str!("../../../data/candidate_profile.example.json"))
            .expect("candidate profile defaults are valid JSON");
    let saved = load_candidate_profile(None);
    if let (Some(defaults), Some(saved)) = (profile.as_object_mut(), saved.as_object()) {
        for (key, value) in saved {
            defaults.insert(key.clone(), value.clone());
        }
    }
    Json(profile)
}

async fn api_save_profile(Json(body): Json<Value>) -> impl IntoResponse {
    match save_candidate_profile(&body, None) {
        Ok(()) => Json(json!({"status": "saved"})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

const PIPELINE_SITES: [&str; 11] = [
    "linkedin",
    "indeed",
    "google",
    "jooble",
    "greenhouse",
    "lever",
    "remote",
    "ejobs",
    "bestjobs",
    "hipo",
    "undelucram",
];

fn string_list(body: &Value, key: &str) -> Option<Vec<String>> {
    Some(
        body.get(key)?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// Maps the dashboard request to one scraper run per search term, and names the
/// settings the Rust scraper cannot use.
fn pipeline_request(body: &Value) -> Result<(Vec<PipelineConfig>, Vec<String>), &'static str> {
    let mut base = PipelineConfig::default();
    let mut unused = Vec::new();
    if body.get("auto_apply").and_then(Value::as_bool) == Some(true) {
        unused.push("auto_apply".to_string());
    }
    if let Some(sites) = string_list(body, "sites") {
        let (known, unknown): (Vec<_>, Vec<_>) = sites
            .into_iter()
            .map(|site| site.to_lowercase())
            .partition(|site| PIPELINE_SITES.contains(&site.as_str()));
        unused.extend(unknown.into_iter().map(|site| format!("site: {site}")));
        if known.is_empty() {
            return Err("None of the selected sites is supported");
        }
        base.sites = known;
    }
    if let Some(locations) = string_list(body, "locations") {
        base.locations = locations;
    }
    if let Some(limit) = body.get("limit").and_then(Value::as_u64) {
        base.results_wanted = limit as usize;
    }
    if let Some(remote) = body.get("is_remote").and_then(Value::as_bool) {
        base.remote_only = remote;
    }
    if let Some(region) = body.get("region").and_then(Value::as_str) {
        base.region = region.to_string();
    }
    if let Some(strict) = body.get("strict_region").and_then(Value::as_bool) {
        base.strict_region = strict;
    }
    base.countries = string_list(body, "countries").unwrap_or_default();

    let terms = string_list(body, "terms")
        .unwrap_or_else(|| vec!["Cloud Architect".into(), "DevOps Engineer".into()]);
    if terms.is_empty() {
        return Err("At least one search term is required");
    }
    let configs = terms
        .into_iter()
        .map(|search_term| PipelineConfig {
            search_term,
            ..base.clone()
        })
        .collect();
    Ok((configs, unused))
}

async fn api_pipeline_run(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let (configs, unused) = match pipeline_request(&body) {
        Ok(request) => request,
        Err(detail) => return detail_response(StatusCode::BAD_REQUEST, detail),
    };

    let status_lock = state.pipeline_status.clone();
    let db_path = state.db_path.clone();
    let logs = state.logs.clone();
    {
        let mut s = status_lock.write().await;
        if s["running"] == json!(true) {
            return detail_response(
                StatusCode::CONFLICT,
                "A pipeline run is already in progress.",
            );
        }
        *s = json!({"running": true, "is_running": true, "last_summary": null, "started_at": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(), "status": "running", "error": ""});
    }
    if let Ok(mut logs) = logs.lock() {
        logs.clear();
    }
    let terms = configs.len();
    tokio::spawn(async move {
        let mut summaries = Vec::new();
        let mut failure = None;
        for cfg in &configs {
            match run_pipeline(cfg, db_path.as_deref()).await {
                Ok(summary) => summaries.push(summary),
                Err(e) => {
                    failure = Some(e.to_string());
                    break;
                }
            }
        }
        let mut s = status_lock.write().await;
        match failure {
            None => {
                let summary = summaries.into_iter().reduce(|mut total, next| {
                    total.scraped += next.scraped;
                    total.created += next.created;
                    total.skipped_processed += next.skipped_processed;
                    total.skipped_region += next.skipped_region;
                    total
                });
                *s = json!({"running": false, "is_running": false, "last_summary": summary, "status": "completed", "error": ""});
                append_dashboard_log(
                    &logs,
                    "SUCCESS",
                    "Pipeline",
                    "Pipeline run completed successfully!".into(),
                );
            }
            Some(error) => {
                *s = json!({"running": false, "is_running": false, "error": error, "status": "failed"});
                append_dashboard_log(
                    &logs,
                    "ERROR",
                    "Pipeline",
                    format!("Pipeline error: {error}"),
                );
            }
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "started",
            "message": format!("Pipeline started for {terms} search terms."),
            "unused_settings": unused
        })),
    )
        .into_response()
}

async fn api_pipeline_status(State(state): State<AppState>) -> impl IntoResponse {
    let status = state.pipeline_status.read().await;
    let is_running = status
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error = status.get("error").cloned().unwrap_or(json!(""));
    let pipeline_status = status.get("status").cloned().unwrap_or_else(|| {
        if is_running {
            json!("running")
        } else if error.as_str().is_some_and(|error| !error.is_empty()) {
            json!("failed")
        } else if status
            .get("last_summary")
            .is_some_and(|summary| !summary.is_null())
        {
            json!("completed")
        } else {
            json!("idle")
        }
    });
    let logs = state
        .logs
        .lock()
        .map(|logs| {
            logs.iter()
                .skip(logs.len().saturating_sub(150))
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Json(json!({
        "is_running": is_running,
        "status": pipeline_status,
        "started_at": status.get("started_at").cloned().unwrap_or(json!("")),
        "logs": logs,
        "error": error
    }))
}

async fn api_logs_clear(State(state): State<AppState>) -> impl IntoResponse {
    if let Ok(mut logs) = state.logs.lock() {
        logs.clear();
    }
    Json(json!({"status": "cleared"}))
}

#[cfg(test)]
mod takeover_quiescence_tests {
    use super::*;
    use job_applier_core::db::{get_connection, init_db, upsert_application, ApplicationRecord};
    use job_applier_core::queue::{
        claim_next_job, claim_takeover, enqueue_job, get_runtime_control,
        publish_worker_browser_snapshot, worker_quiescence_acknowledged,
    };
    use job_applier_core::utils::now_local_str;
    use tempfile::tempdir;

    fn active_job(db: &std::path::Path) -> job_applier_core::queue::AutomationJob {
        init_db(Some(db)).unwrap();
        let now = now_local_str();
        upsert_application(
            &ApplicationRecord {
                id: "takeover-app".into(),
                company: "Example".into(),
                title: "Engineer".into(),
                job_url: "https://example.test/jobs/1".into(),
                platform: "Generic".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "takeover-app".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(db),
        )
        .unwrap();
        enqueue_job("takeover-app", "generic", 0, Some(db)).unwrap();
        claim_next_job("worker", 120, Some(db)).unwrap().unwrap()
    }

    #[tokio::test]
    async fn takeover_grant_waits_for_generation_bound_worker_ack() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("wait.db");
        let job = active_job(&db);
        let task_db = db.clone();
        let claim = tokio::spawn(async move {
            claim_takeover_after_quiescence("operator", 60, Some(&task_db), Duration::from_secs(2))
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!worker_quiescence_acknowledged(Some(&db)).unwrap());
        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://example.test/jobs/1",
            "Engineer",
            true,
            Some(&db),
        )
        .unwrap());
        assert!(claim.await.unwrap().unwrap());
        assert!(worker_quiescence_acknowledged(Some(&db)).unwrap());
    }

    #[test]
    fn page_title_cannot_forge_quiescence_ack_and_revoked_job_still_acks() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("trusted-ack.db");
        let job = active_job(&db);
        let forged_title = format!("worker-quiesced:{}|forged by page", job.fencing_generation);
        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://example.test/jobs/1",
            &forged_title,
            false,
            Some(&db),
        )
        .unwrap());
        assert!(claim_takeover("operator", 60, Some(&db)).unwrap());
        assert!(!worker_quiescence_acknowledged(Some(&db)).unwrap());

        let conn = get_connection(Some(&db)).unwrap();
        conn.execute(
            "UPDATE automation_jobs SET state = 'skipped', is_cancelled = 1,
                lease_owner = NULL, lease_expires_at = NULL,
                fencing_generation = fencing_generation + 1 WHERE id = ?1;",
            [&job.id],
        )
        .unwrap();
        drop(conn);
        assert!(publish_worker_browser_snapshot(
            &job.id,
            "worker",
            job.fencing_generation,
            "https://example.test/jobs/1",
            "Forged page title",
            true,
            Some(&db),
        )
        .unwrap());
        assert!(worker_quiescence_acknowledged(Some(&db)).unwrap());
    }

    #[tokio::test]
    async fn takeover_timeout_releases_lease_and_keeps_queue_paused() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("timeout.db");
        let _job = active_job(&db);
        assert!(claim_takeover_after_quiescence(
            "operator",
            60,
            Some(&db),
            Duration::from_millis(1),
        )
        .await
        .is_err());
        let control = get_runtime_control(Some(&db)).unwrap();
        assert!(control.manual_takeover_owner.is_none());
        assert!(control.is_paused);
        assert!(!worker_quiescence_acknowledged(Some(&db)).unwrap());
    }
}

#[cfg(test)]
mod region_prune_tests {
    use super::*;
    use job_applier_core::db::get_connection;
    use job_applier_core::db::{init_db, list_applications, upsert_application, ApplicationRecord};
    use job_applier_core::queue::{enqueue_job, get_queue_stats, set_runtime_pause};
    use job_applier_core::utils::now_local_str;
    use std::ffi::OsString;
    use tempfile::tempdir;

    static TRACKER_PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct TrackerPathGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Option<OsString>,
    }

    impl TrackerPathGuard {
        fn set(path: &Path) -> Self {
            let lock = TRACKER_PATH_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::var_os("JOB_APPLIER_TRACKER_PATH");
            std::env::set_var("JOB_APPLIER_TRACKER_PATH", path);
            Self {
                _lock: lock,
                previous,
            }
        }
    }

    impl Drop for TrackerPathGuard {
        fn drop(&mut self) {
            if let Some(path) = self.previous.take() {
                std::env::set_var("JOB_APPLIER_TRACKER_PATH", path);
            } else {
                std::env::remove_var("JOB_APPLIER_TRACKER_PATH");
            }
        }
    }

    fn test_app_state(dir: &Path, db: &Path) -> AppState {
        AppState {
            db_path: Some(db.to_path_buf()),
            output_dir: dir.join("output"),
            project_root: dir.to_path_buf(),
            auth: EdgeAuthState {
                config: Arc::new(crate::edge_auth::EdgeAuthConfig {
                    cf_access_enabled: false,
                    cf_access_aud: String::new(),
                    cf_access_team_domain: String::new(),
                    cf_access_allowed_identities: HashSet::new(),
                    public_origin: "http://localhost:8000".into(),
                    allowed_origins: HashSet::new(),
                    allowed_hosts: HashSet::from(["localhost".to_string()]),
                    trusted_proxies: Vec::new(),
                    local_gateway_viewer_token: String::new(),
                }),
                jwks: crate::edge_auth::JwksCache::new(),
            },
            pipeline_status: Arc::new(RwLock::new(json!({"running": false}))),
            logs: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    #[tokio::test]
    async fn region_prune_preserves_pending_record_without_location() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        let tracker = dir.path().join("tracker.csv");
        let _tracker_path = TrackerPathGuard::set(&tracker);
        init_db(Some(&db)).unwrap();
        let now = now_local_str();
        upsert_application(
            &ApplicationRecord {
                id: "unknown-region-job".into(),
                company: "Example Corp".into(),
                title: "Austin, Texas Engineer".into(),
                job_url: "https://example.test/jobs/1".into(),
                platform: "Generic".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "unknown-region-job".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: "Must reside in the US".into(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&db),
        )
        .unwrap();

        let state = test_app_state(dir.path(), &db);

        let response = api_prune_by_region(
            State(state),
            Json(json!({"region": "EMEA", "strict": true})),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "status": "success",
                "pruned_count": 0,
                "message": "Pruned 0 applications outside the region.",
                "removed": 0,
                "ids": []
            })
        );
        let pending = list_applications(Some("pending"), Some(&db)).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "unknown-region-job");
        assert!(tracker.is_file());
    }

    async fn post_json(router: Router, uri: &str, payload: Value) -> (StatusCode, Value) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("host", "localhost:8000")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn tracker_requeue_accepts_frontend_payload_moves_folder_and_resets_job() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        let tracker = dir.path().join("tracker.csv");
        let _tracker_path = TrackerPathGuard::set(&tracker);
        init_db(Some(&db)).unwrap();

        let applied_folder = dir.path().join("output/applied/Acme_Role");
        fs::create_dir_all(&applied_folder).unwrap();
        fs::write(
            applied_folder.join("APPLY_HERE.txt"),
            "https://boards.greenhouse.io/acme/jobs/123",
        )
        .unwrap();

        let now = now_local_str();
        upsert_application(
            &ApplicationRecord {
                id: "acme-app".into(),
                company: "Acme".into(),
                title: "Platform Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/123".into(),
                platform: "Greenhouse".into(),
                status: "applied".into(),
                submission_type: "manual".into(),
                folder_name: "Acme_Role".into(),
                cv_filename: String::new(),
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
        let old_job_id = enqueue_job("acme-app", "greenhouse", 0, Some(&db)).unwrap();
        {
            let conn = get_connection(Some(&db)).unwrap();
            conn.execute(
                "UPDATE automation_jobs
                 SET state = 'failed_permanent', attempt_count = 3, error_code = 'ERR', error_message = 'old'
                 WHERE id = ?1;",
                [&old_job_id],
            )
            .unwrap();
        }

        let router = build_router(test_app_state(dir.path(), &db));
        let (status, body) = post_json(
            router.clone(),
            "/api/tracker/requeue",
            json!({
                "job_url": "https://boards.greenhouse.io/acme/jobs/123",
                "folder_name": "Acme_Role"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["requeued"], json!(true));
        assert_eq!(body["count"], json!(1));
        assert_eq!(body["app_id"], json!("acme-app"));
        assert_eq!(body["job_id"], json!(old_job_id));

        assert!(!applied_folder.exists());
        assert!(dir.path().join("output/applications/Acme_Role").is_dir());

        let app = get_application("acme-app", Some(&db)).unwrap().unwrap();
        assert_eq!(app.status, "pending");

        let conn = get_connection(Some(&db)).unwrap();
        let (job_state, attempts, err_code): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT state, attempt_count, error_code FROM automation_jobs WHERE id = ?1;",
                [&old_job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(job_state, "ready");
        assert_eq!(attempts, 0);
        assert!(err_code.is_none());

        let (missing_status, missing_body) = post_json(
            router,
            "/api/tracker/requeue",
            json!({
                "job_url": "https://boards.greenhouse.io/acme/jobs/999",
                "folder_name": ""
            }),
        )
        .await;
        assert_eq!(missing_status, StatusCode::OK);
        assert_eq!(missing_body["requeued"], json!(false));
        assert_eq!(missing_body["count"], json!(0));
        assert_eq!(list_applications(None, Some(&db)).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn tracker_requeue_handles_folder_only_package_without_db_row() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        let tracker = dir.path().join("tracker.csv");
        let _tracker_path = TrackerPathGuard::set(&tracker);
        init_db(Some(&db)).unwrap();

        let applied_folder = dir.path().join("output/applied/FolderOnly_Co");
        fs::create_dir_all(&applied_folder).unwrap();
        fs::write(
            applied_folder.join("APPLY_HERE.txt"),
            "https://jobs.lever.co/example/abc",
        )
        .unwrap();

        let router = build_router(test_app_state(dir.path(), &db));
        let (status, body) = post_json(
            router,
            "/api/tracker/requeue",
            json!({
                "job_url": "https://jobs.lever.co/example/abc",
                "folder_name": ""
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["requeued"], json!(true));
        assert_eq!(body["app_id"], json!("FolderOnly_Co"));
        assert!(!applied_folder.exists());
        assert!(dir
            .path()
            .join("output/applications/FolderOnly_Co")
            .is_dir());

        let app = get_application("FolderOnly_Co", Some(&db))
            .unwrap()
            .unwrap();
        assert_eq!(app.status, "pending");
        assert_eq!(app.platform, "Lever");
    }

    #[tokio::test]
    async fn tracker_batch_requeue_supports_frontend_requeue_all_and_items_payloads() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        let tracker = dir.path().join("tracker.csv");
        let _tracker_path = TrackerPathGuard::set(&tracker);
        init_db(Some(&db)).unwrap();

        let now = now_local_str();
        for (id, status, url, folder) in [
            (
                "pending-app",
                "pending",
                "https://example.test/jobs/pending",
                "pending-app",
            ),
            (
                "applied-app",
                "applied",
                "https://example.test/jobs/applied",
                "applied-app",
            ),
            (
                "rejected-app",
                "rejected",
                "https://example.test/jobs/rejected",
                "rejected-app",
            ),
        ] {
            upsert_application(
                &ApplicationRecord {
                    id: id.into(),
                    company: "Example".into(),
                    title: id.into(),
                    job_url: url.into(),
                    platform: "Generic".into(),
                    status: status.into(),
                    submission_type: "manual".into(),
                    folder_name: folder.into(),
                    cv_filename: String::new(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: true,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                },
                Some(&db),
            )
            .unwrap();
        }
        fs::create_dir_all(dir.path().join("output/applied/applied-app")).unwrap();

        let router = build_router(test_app_state(dir.path(), &db));

        let (status, body) = post_json(
            router.clone(),
            "/api/tracker/batch-requeue",
            json!({
                "requeue_all": true,
                "status_filter": "pending"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], json!(1));
        assert_eq!(body["enqueued"][0]["app_id"], json!("pending-app"));
        assert_eq!(
            get_application("applied-app", Some(&db))
                .unwrap()
                .unwrap()
                .status,
            "applied"
        );

        let (status, body) = post_json(
            router,
            "/api/tracker/batch-requeue",
            json!({
                "items": [
                    {
                        "job_url": "https://example.test/jobs/applied",
                        "folder_name": "applied-app"
                    },
                    {
                        "job_url": "https://example.test/jobs/does-not-exist",
                        "folder_name": ""
                    }
                ],
                "requeue_all": false,
                "status_filter": "applied"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["count"], json!(1));
        assert_eq!(body["requeued"], json!(1));
        assert_eq!(body["enqueued"][0]["app_id"], json!("applied-app"));
        assert!(!dir.path().join("output/applied/applied-app").exists());
        assert!(dir.path().join("output/applications/applied-app").is_dir());
        assert_eq!(
            get_application("applied-app", Some(&db))
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
    }

    fn contract_app(id: &str, url: &str, status: &str) -> ApplicationRecord {
        ApplicationRecord {
            id: id.into(),
            company: "Example".into(),
            title: id.into(),
            job_url: url.into(),
            platform: "Greenhouse".into(),
            status: status.into(),
            submission_type: "manual".into(),
            folder_name: id.into(),
            cv_filename: String::new(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: "keep".into(),
            has_artifacts: true,
            created_at: now_local_str(),
            updated_at: now_local_str(),
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        db: PathBuf,
        router: Router,
        _tracker: TrackerPathGuard,
    }

    fn fixture(apps: &[(&str, &str)]) -> Fixture {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        let tracker = TrackerPathGuard::set(&dir.path().join("tracker.csv"));
        init_db(Some(&db)).unwrap();
        for (id, status) in apps {
            let url = format!("https://boards.greenhouse.io/acme/jobs/{id}");
            upsert_application(&contract_app(id, &url, status), Some(&db)).unwrap();
        }
        let router = build_router(test_app_state(dir.path(), &db));
        Fixture {
            dir,
            db,
            router,
            _tracker: tracker,
        }
    }

    fn app_status(f: &Fixture, id: &str) -> String {
        get_application(id, Some(&f.db)).unwrap().unwrap().status
    }

    #[tokio::test]
    async fn update_status_matches_the_frontend_job_url() {
        let f = fixture(&[("one", "pending")]);
        let (status, body) = post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"job_url": "https://boards.greenhouse.io/acme/jobs/one", "status": "interviewing", "notes": ""}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "success");
        assert_eq!(app_status(&f, "one"), "interviewing");
        let app = get_application("one", Some(&f.db)).unwrap().unwrap();
        assert_eq!(app.notes, "keep");

        let (status, _) = post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"job_url": "https://example.test/none", "status": "rejected", "notes": ""}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn batch_apply_rejects_unsupported_mode_count_and_paused_queue() {
        let f = fixture(&[("one", "pending")]);
        for (uri, payload) in [
            (
                "/api/batch-apply",
                json!({"count": 5, "mode": "autonomous"}),
            ),
            (
                "/api/batch-apply",
                json!({"count": 101, "mode": "assisted"}),
            ),
            ("/api/batch-apply", json!({"count": 0, "mode": "assisted"})),
            ("/api/applications/one/apply", json!({"mode": "autonomous"})),
        ] {
            let (status, body) = post_json(f.router.clone(), uri, payload.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {payload}");
            assert!(body["detail"].is_string());
        }

        set_runtime_pause(true, Some(&f.db)).unwrap();
        let (status, body) = post_json(
            f.router.clone(),
            "/api/batch-apply",
            json!({"count": 5, "mode": "assisted"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body["detail"].as_str().unwrap().contains("paused"));
        assert_eq!(get_queue_stats(Some(&f.db)).unwrap()["total_jobs"], 0);
    }

    #[tokio::test]
    async fn ack_all_honours_up_to_id() {
        let f = fixture(&[]);
        let conn = get_connection(Some(&f.db)).unwrap();
        for n in ["a", "b"] {
            conn.execute(
                "INSERT INTO notifications (notification_id, category, title, message, acknowledged, created_at)
                 VALUES (?1, 'test', 't', 'm', 0, ?2);",
                [n, &now_local_str()],
            )
            .unwrap();
        }
        let first: i64 = conn
            .query_row("SELECT MIN(id) FROM notifications;", [], |r| r.get(0))
            .unwrap();
        let (status, body) = post_json(
            f.router.clone(),
            "/api/notifications/ack-all",
            json!({"up_to_id": first}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["acknowledged_count"], 1);
        let (_, body) = post_json(f.router.clone(), "/api/notifications/ack-all", json!({})).await;
        assert_eq!(body["acknowledged_count"], 1);
    }

    #[tokio::test]
    async fn takeover_uses_lease_seconds_and_returns_expiry() {
        let f = fixture(&[]);
        let (status, body) = post_json(
            f.router.clone(),
            "/api/automation/takeover/claim",
            json!({"owner": "operator", "lease_seconds": 60}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["lease_seconds"], 60);
        assert!(body["expires_at"].as_str().unwrap().ends_with('Z'));

        let (status, body) = post_json(
            f.router.clone(),
            "/api/automation/takeover/renew",
            json!({"lease_seconds": 120}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["lease_seconds"], 120);
        assert_eq!(body["owner"], "operator");
        assert!(body["expires_at"].is_string());

        let (status, _) = post_json(
            f.router.clone(),
            "/api/automation/takeover/renew",
            json!({"lease_seconds": 301}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = post_json(
            f.router.clone(),
            "/api/automation/takeover/release",
            json!({"owner": "someone-else", "force": false}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = post_json(
            f.router.clone(),
            "/api/automation/takeover/release",
            json!({"owner": "someone-else", "force": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "success");
    }

    #[tokio::test]
    async fn prune_by_region_uses_known_locations_and_countries() {
        let f = fixture(&[
            ("berlin", "pending"),
            ("austin", "pending"),
            ("unknown", "pending"),
        ]);
        for (id, location) in [("berlin", "Berlin, Germany"), ("austin", "Austin, TX")] {
            let folder = f.dir.path().join("output/applications").join(id);
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join("tailored_resume.json"),
                json!({"job_location": location}).to_string(),
            )
            .unwrap();
        }
        let (status, body) = post_json(
            f.router.clone(),
            "/api/applications/prune-by-region",
            json!({"region": "ROMANIA", "countries": ["Germany"], "strict": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["pruned_count"], 1);
        assert!(body["message"].is_string());
        assert_eq!(app_status(&f, "austin"), "skipped");
        assert_eq!(app_status(&f, "berlin"), "pending");
        assert_eq!(app_status(&f, "unknown"), "pending");
        assert!(f.dir.path().join("output/applications/austin").is_dir());
    }

    #[tokio::test]
    async fn maintenance_routes_return_the_fields_the_dashboard_reads() {
        let f = fixture(&[("bad", "failed"), ("invalid", "validation_failed")]);
        let (_, body) = post_json(
            f.router.clone(),
            "/api/applications/clear-failed",
            json!({}),
        )
        .await;
        assert_eq!(body["removed_count"], 2);
        assert!(body["message"].is_string());
        for uri in [
            "/api/applications/prune-duplicates",
            "/api/applications/prune-inactive",
        ] {
            let (_, body) = post_json(f.router.clone(), uri, json!({})).await;
            assert_eq!(body["pruned_count"], 0, "{uri}");
            assert!(body["message"].is_string(), "{uri}");
        }
    }

    #[tokio::test]
    async fn pipeline_run_reports_the_settings_it_cannot_use() {
        let f = fixture(&[]);
        let (status, body) = post_json(
            f.router.clone(),
            "/api/pipeline/run",
            json!({
                "terms": ["SRE", "Platform Engineer"], "locations": ["Cluj"], "limit": 7,
                "sites": ["linkedin", "glassdoor"], "is_remote": true, "region": "EMEA",
                "countries": ["Germany"], "auto_apply": true
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            body["unused_settings"],
            json!(["auto_apply", "site: glassdoor"])
        );
    }

    #[tokio::test]
    async fn batch_apply_by_count_prefers_jobs_that_were_never_tried() {
        let f = fixture(&[("untried", "pending"), ("failed-before", "pending")]);
        let job = enqueue_job("failed-before", "greenhouse", 1, Some(&f.db)).unwrap();
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE automation_jobs SET state = 'failed_permanent' WHERE id = ?1",
            [&job],
        )
        .unwrap();
        // The failed job is also the most recently updated one.
        conn.execute(
            "UPDATE applications SET updated_at = '2099-01-01 00:00:00' WHERE id = 'failed-before'",
            [],
        )
        .unwrap();
        drop(conn);
        set_runtime_pause(false, Some(&f.db)).unwrap();

        let state = test_app_state(f.dir.path(), &f.db);
        let response = batch_apply_with(state, json!({"count": 1}), |_| async {
            (true, String::new())
        })
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(has_live_job("untried", Some(&f.db)).unwrap());
        assert!(!has_live_job("failed-before", Some(&f.db)).unwrap());
    }

    #[tokio::test]
    async fn batch_apply_checks_several_jobs_at_the_same_time() {
        let f = fixture(&[("a", "pending"), ("b", "pending"), ("c", "pending")]);
        set_runtime_pause(false, Some(&f.db)).unwrap();
        let state = test_app_state(f.dir.path(), &f.db);
        // Each check waits for the other two, so checks in sequence never finish.
        let all_started = Arc::new(tokio::sync::Barrier::new(3));
        let checks = batch_apply_with(state, json!({"count": 3}), move |_| {
            let all_started = all_started.clone();
            async move {
                all_started.wait().await;
                (true, String::new())
            }
        });
        let response = tokio::time::timeout(Duration::from_secs(5), checks)
            .await
            .expect("the activity checks must run at the same time");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn batch_apply_by_count_queues_the_next_unqueued_active_jobs() {
        let f = fixture(&[
            ("one", "pending"),
            ("two", "pending"),
            ("closed", "pending"),
            ("done", "applied"),
        ]);
        let state = test_app_state(f.dir.path(), &f.db);
        enqueue_job("one", "greenhouse", 0, Some(&f.db)).unwrap();
        let checker = |url: String| async move { (!url.ends_with("/closed"), "gone".to_string()) };
        // The exact payload of the dashboard "batch apply" button.
        let payload = json!({"count": 5, "mode": "assisted"});

        let response = batch_apply_with(state.clone(), payload.clone(), checker).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["queued_count"], 1);
        assert_eq!(body["skipped"][0]["app_id"], "closed");
        assert_eq!(get_queue_stats(Some(&f.db)).unwrap()["total_jobs"], 2);

        // Nothing new is left, so a second click queues nothing and says so.
        let response = batch_apply_with(state, payload, checker).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
}
