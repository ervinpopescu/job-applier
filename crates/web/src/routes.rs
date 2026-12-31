use crate::edge_auth::{
    clear_access_cookie_header, clear_local_signed_out_cookie_header, edge_auth_middleware,
    extract_cf_jwt, has_local_signed_out_cookie, is_trusted_https_request,
    set_local_signed_out_cookie_header, EdgeAuthState, SessionExpiry, SessionIdentity,
    MAX_VIEWER_WS_LIFETIME_SECS,
};
use crate::rfb::RfbClientParser;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, Multipart, OriginalUri, Path as AxumPath, Query, State,
};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{stream, SinkExt, StreamExt};
use job_applier_automation::auth_manager::{
    check_auth_status, clear_platform_cookies, sync_chrome_cookies, CookieClearError,
    PLATFORM_COOKIE_DOMAINS,
};
use job_applier_automation::control_socket::{
    configured_control_socket_path, send_auth_status_request, send_clear_cookies_request,
    CONTROL_IO_TIMEOUT,
};
use job_applier_automation::ntfy::dispatch_outbox;
use job_applier_automation::safe_resume::{
    resume_automation, resume_takeover, TakeoverResumeOutcome,
};
use job_applier_core::dashboard_index::{
    canonical_urls_are_stale_on_conn, query_applications_page_on_conn, query_tracker_page_on_conn,
    read_app_revision_on_conn, read_apps_version_on_conn, read_dashboard_stats_on_conn,
    read_funnel_db_summary_on_conn, read_job_state_counts_on_conn,
    read_notification_counts_on_conn, refresh_canonical_urls, ApplicationsPageQuery, DataVersion,
    CURRENT_JOB_ORDER_SQL,
};
use job_applier_core::db::{
    canonicalize_url, delete_application, detect_platform_from_url, get_application,
    get_application_by_folder_name_on_conn, get_application_on_conn, get_connection, get_db_path,
    init_db, list_applications, load_candidate_profile, prune_duplicate_applications,
    save_candidate_profile, update_application_notes, ApplicationRecord,
};
use job_applier_core::packages::{
    claims_by_url_on_conn, folder_marker_revision, folder_names, lock_package_moves,
    match_url_on_conn, named_folders_on_conn, new_move_nonce, record_move_commit_nonce,
    recover_move_journal_on_conn, remove_move_journal, resolve_packages_on_conn,
    resolve_snapshot_on_conn, row_package_name, write_move_journal, DirPackageCache,
    FolderMarkerRevision, Package, PackageMoveJournal, PackageOwnership, ResolvedRowPackages,
    UrlMatch, MOVE_JOURNAL_FILE,
};
use job_applier_core::queue::{
    ack_notification, ack_notifications, app_ids_with_jobs, claim_takeover, clear_notifications,
    delete_notification, dismiss_application, enqueue_or_requeue_job, get_runtime_control,
    get_runtime_control_on_conn, has_live_job, list_events, list_events_after,
    list_notifications_after_on_conn, operator_transition_job_state, queue_lock, release_takeover,
    renew_takeover, requeue_application_on_tx, resolve_job as resolve_automation_job,
    set_runtime_pause, takeover_lock, transition_job_state, with_immediate_write_tx,
    worker_quiescence_acknowledged, RequeueEligibility,
};
use job_applier_core::sync::{
    ensure_no_symlink_components, export_bundle, import_bundle_report,
    is_reserved_folder_record_id, safe_artifact_file, safe_artifact_folder, validate_folder_name,
    APPLIED_FOLDER_ID_PREFIX, MAX_IMPORT_REQUEST_BYTES, PENDING_FOLDER_ID_PREFIX,
};
use job_applier_core::tracker::{render_tracker_export_csv, sync_tracker_csv};
use job_applier_core::utils::{
    get_project_root, get_secret, now_local_str, parse_app_folder_info,
    parse_app_folder_info_with_cv, sanitize_name,
};
use job_applier_ops::emergency_stop::{clear_emergency_stop, emergency_stop};
use job_applier_resume::pdf::generate_resume_pdf;
use job_applier_resume::public_cv::preview_public_cv;
use job_applier_resume::tailor::{load_master_resume, tailor_and_generate};
use job_applier_scrapers::activity::check_job_active;
use job_applier_scrapers::pipeline::{run_pipeline, PipelineConfig};
use job_applier_scrapers::region::RegionScope;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::RwLock;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::info;

#[derive(Default)]
struct SearchTotalCache {
    apps_version: DataVersion,
    entries: HashMap<(String, String, String), usize>,
}

/// Hashes values in display order, so a reorder changes the version too.
fn list_fingerprint<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for name in names {
        for byte in name.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Packages in `applied/` that no application owns. The key names every input: the data
/// version, the folder list, and the revision of each folder that was read. A folder
/// that a row names always has an owner and is not read.
#[derive(Default)]
struct AppliedFolders {
    apps_version: DataVersion,
    dir_fingerprint: String,
    read_folders: Vec<(PathBuf, FolderMarkerRevision)>,
    records: Vec<Value>,
    records_fingerprint: String,
}

impl AppliedFolders {
    fn is_current(&self, apps_version: DataVersion, dir_fingerprint: &str) -> bool {
        self.apps_version == apps_version
            && self.dir_fingerprint == dir_fingerprint
            && self
                .read_folders
                .iter()
                .all(|(path, revision)| folder_marker_revision(path) == *revision)
    }
}

#[derive(Default)]
pub struct DashboardReadCache {
    search_totals: Mutex<SearchTotalCache>,
    dir_counts: Mutex<HashMap<PathBuf, (SystemTime, i64, i64)>>,
    folder_applied: Mutex<Option<Arc<AppliedFolders>>>,
    dir_packages: DirPackageCache,
    url_refresh_lock: Mutex<()>,
    cover_previews: Mutex<HashMap<PathBuf, (SystemTime, u64, String)>>,
}

impl DashboardReadCache {
    fn get_or_compute_search_total<F>(
        &self,
        apps_version: DataVersion,
        scope: &str,
        status: &str,
        search: &str,
        compute: F,
    ) -> Result<usize, job_applier_core::db::DbError>
    where
        F: FnOnce() -> Result<usize, job_applier_core::db::DbError>,
    {
        let key = (scope.to_owned(), status.to_owned(), search.to_owned());
        {
            let cache = self.search_totals.lock().unwrap();
            if cache.apps_version == apps_version {
                if let Some(&total) = cache.entries.get(&key) {
                    return Ok(total);
                }
            }
        }
        let total = compute()?;
        let mut cache = self.search_totals.lock().unwrap();
        if cache.apps_version != apps_version {
            cache.apps_version = apps_version;
            cache.entries.clear();
        }
        if cache.entries.len() >= 128 {
            cache.entries.clear();
        }
        cache.entries.insert(key, total);
        Ok(total)
    }

    fn cached_dir_counts(&self, path: &Path) -> (i64, i64) {
        let Ok(mtime) = fs::metadata(path).and_then(|m| m.modified()) else {
            return (0, 0);
        };
        {
            let cache = self.dir_counts.lock().unwrap();
            if let Some(&(cached_mtime, all_count, dir_count)) = cache.get(path) {
                if cached_mtime == mtime {
                    return (all_count, dir_count);
                }
            }
        }
        let mut all_count = 0_i64;
        let mut dir_count = 0_i64;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                all_count += 1;
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    dir_count += 1;
                }
            }
        }
        self.dir_counts
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), (mtime, all_count, dir_count));
        (all_count, dir_count)
    }

    fn cached_dir_entry_count(&self, path: &Path) -> i64 {
        self.cached_dir_counts(path).0
    }

    fn cached_dir_subdir_count(&self, path: &Path) -> i64 {
        self.cached_dir_counts(path).1
    }

    fn cached_cover_preview(&self, path: &Path) -> String {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return String::new();
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return String::new();
        }
        let Ok(mtime) = meta.modified() else {
            return String::new();
        };
        let len = meta.len();
        {
            let cache = self.cover_previews.lock().unwrap();
            if let Some((cached_mtime, cached_len, preview)) = cache.get(path) {
                if *cached_mtime == mtime && *cached_len == len {
                    return preview.clone();
                }
            }
        }
        let preview = fs::File::open(path)
            .ok()
            .and_then(|mut file| {
                let mut buf = [0_u8; 1024];
                let n = file.read(&mut buf).ok()?;
                let text = String::from_utf8_lossy(&buf[..n]);
                Some(format!("{}...", text.chars().take(160).collect::<String>()))
            })
            .unwrap_or_default();
        let mut cache = self.cover_previews.lock().unwrap();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (mtime, len, preview.clone()));
        preview
    }

    /// Resolves both cached standalone applied folders and visible `rows` from
    /// one read snapshot (`conn`) in at most one database URL scan.
    fn resolve_tracker_snapshot(
        &self,
        output_dir: &Path,
        conn: &rusqlite::Connection,
        apps_version: DataVersion,
        rows: &[ApplicationRecord],
        include_unowned: bool,
    ) -> Result<
        (Arc<AppliedFolders>, HashMap<String, ResolvedRowPackages>),
        job_applier_core::db::DbError,
    > {
        let applied_dir = output_dir.join("applied");
        let apps_dir = output_dir.join("applications");
        if !include_unowned {
            let resolved = resolve_snapshot_on_conn(
                conn,
                rows,
                &applied_dir,
                &apps_dir,
                None,
                |_| None,
                Some(&self.dir_packages),
            )?;
            return Ok((Arc::default(), resolved.by_row));
        }

        let names = folder_names(&applied_dir);
        let dir_fingerprint = list_fingerprint(names.iter().map(String::as_str));
        // Keep the lock while building on a miss so concurrent requests build once.
        let mut cached = self
            .folder_applied
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(hit) = cached.as_ref() {
            if hit.is_current(apps_version, &dir_fingerprint) {
                let folders = hit.clone();
                drop(cached);
                let resolved = resolve_snapshot_on_conn(
                    conn,
                    rows,
                    &applied_dir,
                    &apps_dir,
                    None,
                    |_| None,
                    Some(&self.dir_packages),
                )?;
                return Ok((folders, resolved.by_row));
            }
        }

        let mut read_folders = Vec::new();
        let resolved = resolve_snapshot_on_conn(
            conn,
            rows,
            &applied_dir,
            &apps_dir,
            Some(names),
            |name| {
                // Take the revision first so a change during the read expires this entry.
                let path = applied_dir.join(name);
                read_folders.push((path.clone(), folder_marker_revision(&path)));
                Package::read(&applied_dir, name)
            },
            Some(&self.dir_packages),
        )?;

        let mut records = Vec::new();
        for package in resolved.unowned_applied {
            let info = parse_app_folder_info(&package.path);
            let timestamp = fs::metadata(&package.path)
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
                "job_url": package.job_url(),
                "platform": "Generic",
                "status": "applied",
                "submission_type": "folder_applied",
                "cv_path": info.cv_path,
                "proof_path": "",
                "notes": "Application package in applied folder",
                "folder_name": package.name
            }));
        }
        let contents: Vec<String> = records.iter().map(Value::to_string).collect();
        let folders = Arc::new(AppliedFolders {
            apps_version,
            dir_fingerprint,
            read_folders,
            records,
            records_fingerprint: list_fingerprint(contents.iter().map(String::as_str)),
        });
        *cached = Some(folders.clone());
        Ok((folders, resolved.by_row))
    }

    /// Runs the canonical URL refresh; waits for an in-flight run when `wait` is true.
    fn refresh_urls(&self, db_path: Option<&Path>, wait: bool) {
        let _guard = if wait {
            self.url_refresh_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        } else if let Ok(guard) = self.url_refresh_lock.try_lock() {
            guard
        } else {
            return;
        };
        if let Err(error) = refresh_canonical_urls(db_path) {
            tracing::warn!(%error, "Canonical URL refresh stopped early");
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db_path: Option<PathBuf>,
    pub output_dir: PathBuf,
    pub project_root: PathBuf,
    pub control_socket: Option<PathBuf>,
    pub auth: EdgeAuthState,
    pub pipeline_status: Arc<RwLock<Value>>,
    pub logs: Arc<Mutex<VecDeque<Value>>>,
    pub read_cache: Arc<DashboardReadCache>,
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
            control_socket: None,
            auth,
            pipeline_status: Arc::new(RwLock::new(json!({"running": false, "last_summary": null}))),
            logs,
            read_cache: Arc::new(DashboardReadCache::default()),
        }
    }
}

fn frontend_root(project_root: &Path) -> PathBuf {
    project_root.join("frontend")
}

fn warm_tracker(state: &AppState) -> Result<(), job_applier_core::db::DbError> {
    let conn = get_connection(state.db_path.as_deref())?;
    let snapshot = conn.unchecked_transaction()?;
    let version = read_apps_version_on_conn(&snapshot)?;
    state
        .read_cache
        .resolve_tracker_snapshot(&state.output_dir, &snapshot, version, &[], true)?;
    Ok(())
}

#[derive(Clone, Copy)]
struct JobApplierPrefix;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveFault {
    JournalWrite,
    AsideRename,
    MoveRename,
    CommitBeforeCleanup,
    RestoreFail,
}

#[cfg(test)]
static INJECTED_MOVE_FAULT: Mutex<Option<MoveFault>> = Mutex::new(None);
#[cfg(test)]
type CleanupGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
#[cfg(test)]
static BEFORE_CLEANUP_GATE: Mutex<Option<CleanupGate>> = Mutex::new(None);
#[cfg(test)]
static BEFORE_REGEN_BASELINE_GATES: Mutex<Option<HashMap<String, CleanupGate>>> = Mutex::new(None);
#[cfg(test)]
static BEFORE_COVER_SAVE_LOCK_GATES: Mutex<Option<HashMap<String, CleanupGate>>> = Mutex::new(None);
#[cfg(test)]
static BEFORE_TRACKER_COMMIT_GATES: Mutex<Option<HashMap<String, CleanupGate>>> = Mutex::new(None);
#[cfg(test)]
static REGEN_TEST_COVER_LETTERS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
#[cfg(test)]
fn pause_before_journal_cleanup() {
    if let Some((entered, release)) = BEFORE_CLEANUP_GATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = entered.send(());
        let _ = release.recv();
    }
}
#[cfg(test)]
fn pause_on_app_gate(gates: &Mutex<Option<HashMap<String, CleanupGate>>>, app_id: &str) {
    let gate = gates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|map| map.remove(app_id));
    if let Some((entered, release)) = gate {
        let _ = entered.send(());
        let _ = release.recv();
    }
}

#[cfg(test)]
fn take_move_fault(point: MoveFault) -> bool {
    let mut guard = INJECTED_MOVE_FAULT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if *guard == Some(point) {
        *guard = None;
        true
    } else {
        false
    }
}

/// Synchronously recovers any interrupted package move journal at startup before
/// serving requests or warming caches.
fn recover_pending_move_at_startup(db_path: Option<&Path>, output_dir: &Path) {
    if !output_dir.is_dir() {
        return;
    }
    let Ok(_move_lock) = lock_package_moves(output_dir) else {
        return;
    };
    if !output_dir.join(MOVE_JOURNAL_FILE).exists()
        && !output_dir.join(format!("{MOVE_JOURNAL_FILE}.tmp")).exists()
    {
        return;
    }
    let _guard = queue_lock().lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(()) = init_db(db_path) {
        if let Ok(conn) = get_connection(db_path) {
            if let Err(error) = recover_move_journal_on_conn(&conn, output_dir) {
                tracing::error!(%error, "Failed to recover interrupted package move at startup");
            }
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    let dist_dir = frontend_root(&state.project_root).join("dist/frontend/browser");
    let index_file = dist_dir.join("index.html");
    recover_pending_move_at_startup(state.db_path.as_deref(), &state.output_dir);

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let warm_state = state.clone();
        handle.spawn_blocking(move || {
            let _ = init_db(warm_state.db_path.as_deref());
            let _ = warm_state
                .read_cache
                .cached_dir_entry_count(&warm_state.output_dir.join("applications"));
            let _ = warm_state
                .read_cache
                .cached_dir_entry_count(&warm_state.output_dir.join("applied"));
            let _ = warm_tracker(&warm_state);
            warm_state
                .read_cache
                .refresh_urls(warm_state.db_path.as_deref(), false);
        });
    }

    let app = Router::new()
        .route("/", get(api_dashboard))
        .route("/index.html", get(api_dashboard))
        .route("/overview", get(api_dashboard))
        .route("/scraping", get(api_dashboard))
        .route("/live-view", get(api_dashboard))
        .route("/console", get(api_dashboard))
        .route("/metrics", get(api_dashboard))
        .route("/profile", get(api_dashboard))
        .route("/accounts", get(api_dashboard))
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
        .route("/api/applications/{app_id}/notes", post(api_update_notes))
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
        .route(
            "/api/folders/{root}/{folder_name}/diagnostics",
            get(api_folder_diagnostics),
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
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/auth/session", get(api_auth_session))
        .route("/api/auth/session/login", post(api_auth_session_login))
        .route("/api/auth/session/logout", post(api_auth_session_logout))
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
        .route("/api/resume/public-preview", get(api_resume_public_preview))
        .route("/api/profile", get(api_get_profile).post(api_save_profile))
        .route("/api/pipeline/run", post(api_pipeline_run))
        .route("/api/pipeline/status", get(api_pipeline_status))
        .route("/api/logs/clear", post(api_logs_clear))
        .route("/files/{*path}", get(api_files))
        .route("/browser/websockify", get(ws_novnc_proxy))
        .route("/websockify", get(ws_novnc_proxy))
        .route("/api/browser/ws", get(ws_novnc_proxy))
        .fallback_service(tower::Layer::layer(
            &CompressionLayer::new(),
            ServeDir::new(&dist_dir).not_found_service(ServeFile::new(&index_file)),
        ))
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

async fn api_openapi_json() -> Response {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../contract/api-routes.json")).unwrap();
    let extensions: Value = serde_json::from_str(include_str!(
        "../../../contract/rust-openapi-extensions.json"
    ))
    .unwrap();
    let mut doc = manifest["openapi"].clone();
    merge_json(&mut doc, &extensions);
    Json(doc).into_response()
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
        .extensions()
        .get::<OriginalUri>()
        .map(|OriginalUri(value)| value)
        .unwrap_or_else(|| request.uri())
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/")
        .to_string();
    let scheme = request
        .headers()
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| matches!(*value, "http" | "https"))
        .unwrap_or("http")
        .to_string();
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| {
            !value.is_empty() && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        })
        .map(str::to_string);
    let target = match host {
        Some(host) => format!("{scheme}://{host}{uri}"),
        None => uri,
    };
    let response = next.run(request).await;
    let status = response.status();
    append_dashboard_log(
        &state.logs,
        "INFO",
        "System",
        format!(
            "HTTP Request: {method} {target} \"HTTP/1.1 {} {}\"",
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

fn queue_summary_from_counts(counts: &HashMap<String, i64>) -> Value {
    let count = |name: &str| counts.get(name).copied().unwrap_or(0);
    let total_jobs: i64 = counts.values().sum();
    let skipped = counts
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("skipped"))
        .map(|(_, v)| *v)
        .sum::<i64>();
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
    json!({
        "total_jobs": total_jobs,
        "active_jobs": (total_jobs - skipped).max(0),
        "ready": count("ready"),
        "claimed": count("claimed"),
        "in_progress": in_progress,
        "retry_wait": count("retry_wait"),
        "exceptions": exceptions
    })
}

async fn api_stats(State(state): State<AppState>) -> impl IntoResponse {
    let pipeline = state.pipeline_status.read().await.clone();
    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let read_cache = state.read_cache.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        init_db(db_path.as_deref()).map_err(|e| e.to_string())?;
        let conn = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
        let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let mut stats = read_dashboard_stats_on_conn(&snapshot).map_err(|e| e.to_string())?;
        let apps_version = read_apps_version_on_conn(&snapshot).map_err(|e| e.to_string())?;
        let (folders, _) = read_cache
            .resolve_tracker_snapshot(&output_dir, &snapshot, apps_version, &[], true)
            .map_err(|e| e.to_string())?;
        let folder_only_count = folders.records.len();
        if folder_only_count > 0 {
            stats.tracker.total_records += folder_only_count;
            stats.tracker.applied += folder_only_count;
            for rec in &folders.records {
                let platform = rec
                    .get("platform")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Generic");
                *stats
                    .tracker
                    .platforms
                    .entry(platform.to_string())
                    .or_insert(0) += 1;
            }
        }
        let job_counts = read_job_state_counts_on_conn(&snapshot).unwrap_or_default();
        let queue = queue_summary_from_counts(&job_counts);
        let applied_folders = stats.applied + folder_only_count;
        let pending = if stats.pending == 0 {
            read_cache.cached_dir_subdir_count(&output_dir.join("applications")) as usize
        } else {
            stats.pending
        };
        Ok(json!({
            "pending": pending,
            "applied_folders": applied_folders,
            "applied": applied_folders,
            "tracker": stats.tracker,
            "db": {"total_records": stats.total, "applied": stats.applied, "auto_filled": stats.auto_filled, "pending": stats.pending, "failed": stats.failed, "validation_failed": stats.validation_failed, "skipped": stats.skipped, "platforms": stats.platforms, "queue": queue},
            "queue": queue,
            "pipeline": {"is_running": pipeline.get("running").and_then(Value::as_bool).unwrap_or(false), "status": pipeline.get("status").cloned().unwrap_or_else(|| json!("idle"))}
        }))
    })
    .await;

    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e})),
        )
            .into_response(),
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
    scope: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    queue_only: Option<bool>,
}

const TRACKED_ID_PREFIX: &str = "db:";

fn encode_tracked_id(id: &str) -> String {
    if is_reserved_folder_record_id(id) || id.starts_with(TRACKED_ID_PREFIX) {
        format!("{TRACKED_ID_PREFIX}{id}")
    } else {
        id.to_string()
    }
}

fn decode_tracked_id(id: &str) -> &str {
    id.strip_prefix(TRACKED_ID_PREFIX).unwrap_or(id)
}

fn canonical_app_id(app_id: &str) -> String {
    if parse_folder_record_id(app_id).is_some() {
        app_id.to_string()
    } else {
        encode_tracked_id(decode_tracked_id(app_id))
    }
}

fn encode_event_app_id(mut event: Value) -> Value {
    if let Some(slot) = event.get_mut("app_id") {
        if let Some(id) = slot.as_str() {
            *slot = Value::String(encode_tracked_id(id));
        }
    }
    event
}

fn folder_record_id(kind: &str, folder_name: &str) -> String {
    let prefix = if kind == "applied" {
        APPLIED_FOLDER_ID_PREFIX
    } else {
        PENDING_FOLDER_ID_PREFIX
    };
    format!("{prefix}{folder_name}")
}

fn parse_folder_record_id(app_id: &str) -> Option<(&'static str, &str)> {
    if let Some(name) = app_id.strip_prefix(PENDING_FOLDER_ID_PREFIX) {
        Some(("applications", name))
    } else {
        app_id
            .strip_prefix(APPLIED_FOLDER_ID_PREFIX)
            .map(|name| ("applied", name))
    }
}

fn require_tracked_id(app_id: &str) -> Result<String, Response> {
    if parse_folder_record_id(app_id).is_some() {
        return Err(detail_response(
            StatusCode::BAD_REQUEST,
            "This action is not supported for folder-only records.",
        ));
    }
    let id = decode_tracked_id(app_id);
    // Match JavaScript trim and the OpenAPI ECMA-262 whitespace class.
    if id.chars().all(|c| {
        matches!(c,
            '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}' |
            '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' |
            '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
        )
    }) {
        return Err(detail_response(
            StatusCode::BAD_REQUEST,
            "app_id must be a non-empty string",
        ));
    }
    Ok(id.to_string())
}

fn optional_tracked_id(value: Option<&Value>) -> Result<Option<String>, Response> {
    match value {
        None => Ok(None),
        Some(Value::String(id)) => require_tracked_id(id).map(Some),
        Some(_) => Err(detail_response(
            StatusCode::BAD_REQUEST,
            "app_id must be a non-empty string",
        )),
    }
}

fn folder_item_json(
    kind: &str,
    folder_name: &str,
    folder: &Path,
    job_url: &str,
    read_cache: &DashboardReadCache,
) -> Value {
    let info = parse_app_folder_info(folder);
    let is_applied = kind == "applied";
    let created_at = folder
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(|time| {
            chrono::DateTime::<chrono::Local>::from(time)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default();
    let pdf_url = if info.cv_name == "None" || info.cv_name.is_empty() {
        String::new()
    } else {
        format!("/files/{kind}/{folder_name}/{}", info.cv_name)
    };
    let cover_letter_preview = read_cache.cached_cover_preview(&folder.join("cover_letter.txt"));
    json!({
        "id": folder_record_id(kind, folder_name),
        "company": info.company,
        "title": info.title,
        "job_url": job_url,
        "platform": "Generic",
        "status": if is_applied { "applied" } else { "pending" },
        "submission_type": if is_applied { "folder_applied" } else { "folder_only" },
        "cv_filename": if info.cv_name == "None" { "" } else { info.cv_name.as_str() },
        "has_cover_letter": info.has_cover_letter == "Yes",
        "cover_letter_preview": cover_letter_preview,
        "pdf_url": pdf_url,
        "created_at": created_at,
        "automation_state": Value::Null,
        "job_state": Value::Null,
        "job_id": Value::Null,
        "lease_owner": Value::Null,
        "retry_count": 0,
        "checkpoint": Value::Null,
        "attempt_status": Value::Null,
        "error_message": Value::Null,
        "folder_name": folder_name,
        "has_artifacts": true
    })
}

#[derive(Default)]
struct ApplicationPackages {
    pending: Vec<Value>,
    applied: Vec<Value>,
    tracked: HashMap<String, ResolvedRowPackages>,
}

fn resolve_application_packages(
    conn: &rusqlite::Connection,
    output_dir: &Path,
    page: &[job_applier_core::dashboard_index::ApplicationListRow],
    read_cache: &DashboardReadCache,
) -> Result<ApplicationPackages, job_applier_core::db::DbError> {
    let applied_dir = output_dir.join("applied");
    let apps_dir = output_dir.join("applications");
    let mut applied_names = folder_names(&applied_dir);
    let mut pending_names = folder_names(&apps_dir);
    if applied_names.is_empty() && pending_names.is_empty() {
        return Ok(ApplicationPackages::default());
    }
    let all_names: Vec<String> = applied_names
        .iter()
        .chain(pending_names.iter())
        .cloned()
        .collect();
    let named = named_folders_on_conn(conn, &all_names)?;
    applied_names.sort_unstable();
    pending_names.sort_unstable();
    let mut batch: Vec<Package> = applied_names
        .iter()
        .filter_map(|name| Package::read(&applied_dir, name))
        .collect();
    let applied_len = batch.len();
    batch.extend(
        pending_names
            .iter()
            .filter_map(|name| Package::read(&apps_dir, name)),
    );
    let ownerships = resolve_packages_on_conn(conn, &batch)?;
    let mut seen_urls = HashSet::new();
    let names_by_id: HashMap<_, _> = page
        .iter()
        .map(|row| (row.app.id.as_str(), row_package_name(&row.app)))
        .collect();
    let mut result = ApplicationPackages::default();
    for (idx, (pkg, ownership)) in batch.into_iter().zip(ownerships).enumerate() {
        let is_applied = idx < applied_len;
        if let PackageOwnership::Owned(id) = ownership {
            if let Some(&name) = names_by_id.get(id.as_str()) {
                let row = result.tracked.entry(id).or_default();
                let slot = if is_applied {
                    &mut row.applied
                } else {
                    &mut row.queued
                };
                if slot.is_none() || pkg.name == name {
                    *slot = Some(pkg);
                }
            }
            continue;
        }
        if named.contains(&pkg.name) {
            continue;
        }
        match ownership {
            PackageOwnership::Unowned => {
                if !seen_urls.insert(pkg.canonical_url().to_string()) {
                    continue;
                }
            }
            PackageOwnership::MissingMarker | PackageOwnership::BrokenMarker if !is_applied => {}
            _ => continue,
        }
        let kind = if is_applied {
            "applied"
        } else {
            "applications"
        };
        let item = folder_item_json(kind, &pkg.name, &pkg.path, pkg.job_url(), read_cache);
        if is_applied {
            result.applied.push(item);
        } else {
            result.pending.push(item);
        }
    }
    Ok(result)
}

fn resolve_tracked_artifact_folder(
    conn: &rusqlite::Connection,
    root: &Path,
    app: &ApplicationRecord,
    allow_unmarked_primary: bool,
) -> Result<Option<(&'static str, String, PathBuf)>, job_applier_core::db::DbError> {
    let snapshot = resolve_snapshot_on_conn(
        conn,
        std::slice::from_ref(app),
        &root.join("applied"),
        &root.join("applications"),
        None,
        |_| None,
        None,
    )?;
    let Some(resolved) = snapshot.row(&app.id) else {
        return Ok(None);
    };
    if let Some((kind, name, path)) = pick_owned_package(resolved, &app.status) {
        return Ok(Some((kind, name.to_owned(), path.to_path_buf())));
    }
    let primary_issue = if app.status.eq_ignore_ascii_case("applied") {
        ("applied", &resolved.named_applied_issue)
    } else {
        ("applications", &resolved.named_queued_issue)
    };
    if allow_unmarked_primary && !app.folder_name.is_empty() {
        if let (kind, Some((name, PackageOwnership::MissingMarker))) = primary_issue {
            let unique = get_application_by_folder_name_on_conn(conn, name)?
                .is_some_and(|owner| owner.id == app.id);
            if unique {
                if let Some(path) = safe_artifact_folder(&root.join(kind), name)
                    .ok()
                    .filter(|p| p.is_dir())
                {
                    return Ok(Some((kind, name.clone(), path)));
                }
            }
        }
    }
    Ok(None)
}

async fn api_list_applications(
    State(state): State<AppState>,
    Query(q): Query<AppsQuery>,
) -> Response {
    let explicit_scope = q
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .or_else(|| {
            q.scope
                .as_deref()
                .map(str::trim)
                .filter(|scope| !scope.is_empty())
        })
        .map(str::to_lowercase);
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
    let status = q.status.as_deref().map(str::trim).unwrap_or("").to_owned();
    let search = q
        .search
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_lowercase();
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let has_explicit_scope = explicit_scope.is_some();

    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let read_cache = state.read_cache.clone();

    let result = tokio::task::spawn_blocking(move || -> Result<(Value, String), String> {
        init_db(db_path.as_deref()).map_err(|e| e.to_string())?;
        let conn = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
        let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let page = query_applications_page_on_conn(
            &snapshot,
            &ApplicationsPageQuery {
                scope: &scope,
                status_filter: &status,
                search: &search,
                limit,
                offset,
            },
            |apps_version, compute| {
                read_cache.get_or_compute_search_total(
                    apps_version,
                    &scope,
                    &status,
                    &search,
                    compute,
                )
            },
        )
        .map_err(|e| e.to_string())?;
        let mut counts_struct = page.counts;
        let ApplicationPackages { pending: unowned_pending, applied: unowned_applied, tracked: resolved_rows } =
            if scope == "legacy_inventory" {
                ApplicationPackages::default()
            } else {
                resolve_application_packages(&snapshot, &output_dir, &page.items, &read_cache)
                    .map_err(|e| e.to_string())?
            };
        drop(snapshot);
        counts_struct.pending += unowned_pending.len();
        counts_struct.applied += unowned_applied.len();
        counts_struct.all += unowned_pending.len() + unowned_applied.len();
        let counts = json!({
            "all": counts_struct.all,
            "queued": counts_struct.queued,
            "action_required": counts_struct.action_required,
            "pending": counts_struct.pending,
            "applied": counts_struct.applied,
            "skipped": counts_struct.skipped,
            "failed": counts_struct.failed
        });

        if !has_explicit_scope && !queue_only && page.total == 0 {
            let mut folders = fs::read_dir(output_dir.join("applications"))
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
            let folder_fingerprint = list_fingerprint(
                folders
                    .iter()
                    .filter_map(|path| path.file_name().and_then(|name| name.to_str())),
            );
            let items = folders.into_iter().skip(offset).take(limit).map(|folder| {
                let info = parse_app_folder_info(&folder);
                let filename = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let created_at = folder.metadata().and_then(|metadata| metadata.modified()).ok().map(|time| chrono::DateTime::<chrono::Local>::from(time).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                json!({
                    "id": folder_record_id("applications", &filename),
                    "company": info.company,
                    "title": info.title,
                    "job_url": info.job_url,
                    "submission_type": "folder_only",
                    "folder_name": filename,
                    "cv_filename": info.cv_name,
                    "has_cover_letter": info.has_cover_letter == "Yes",
                    "cover_letter_preview": if info.cover_letter_text.is_empty() { String::new() } else { format!("{}...", info.cover_letter_text.chars().take(160).collect::<String>()) },
                    "pdf_url": if info.cv_name == "None" { String::new() } else { format!("/files/applications/{filename}/{}", info.cv_name) },
                    "created_at": created_at
                })
            }).collect::<Vec<_>>();
            let version = format!("{}:{folder_fingerprint}", page.apps_version);
            return Ok((json!({"items": items, "total": total, "offset": offset, "limit": limit, "scope": scope, "counts": counts}), version));
        }

        let mut items = page
            .items
            .into_iter()
            .map(|row| {
                let app = row.app;
                let (folder_name, cover_letter_preview, pdf_url, has_artifacts) =
                    if let Some((kind, owned_name, folder)) =
                        resolved_rows.get(&app.id).and_then(|row| pick_owned_package(row, &app.status))
                    {
                        let preview = read_cache.cached_cover_preview(&folder.join("cover_letter.txt"));
                        let pdf = if app.cv_filename.is_empty() || app.cv_filename == "None" {
                            String::new()
                        } else {
                            format!("/files/{kind}/{owned_name}/{}", app.cv_filename)
                        };
                        (owned_name.to_string(), preview, pdf, true)
                    } else {
                        (String::new(), String::new(), String::new(), false)
                    };
                let job_state = row.job_state.as_deref();
                json!({
                    "id": encode_tracked_id(&app.id), "company": app.company, "title": app.title, "job_url": app.job_url,
                    "platform": app.platform, "status": app.status, "submission_type": app.submission_type,
                    "cv_filename": app.cv_filename, "has_cover_letter": app.has_cover_letter,
                    "cover_letter_preview": cover_letter_preview, "pdf_url": pdf_url, "created_at": app.created_at,
                    "automation_state": job_state, "job_state": job_state,
                    "job_id": row.job_id.as_deref(),
                    "lease_owner": row.lease_owner.as_deref(),
                    "retry_count": row.attempt_count,
                    "checkpoint": row.checkpoint.as_deref(),
                    "attempt_status": row.attempt_status.as_deref(),
                    "error_message": row.error_message.as_deref(),
                    "folder_name": folder_name, "has_artifacts": has_artifacts,
                    "state_revision": row.state_revision
                })
            })
            .collect::<Vec<_>>();
        let extra_candidates: Vec<Value> = match scope.as_str() {
            "all" => unowned_pending
                .into_iter()
                .chain(unowned_applied)
                .collect(),
            "pending" => unowned_pending,
            "applied" => unowned_applied,
            _ => Vec::new(),
        };
        let extra_items: Vec<Value> = extra_candidates
            .into_iter()
            .filter(|item| {
                let status_ok = status.is_empty()
                    || item
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.eq_ignore_ascii_case(&status));
                if !status_ok {
                    return false;
                }
                if search.is_empty() {
                    return true;
                }
                ["company", "title", "job_url", "folder_name"]
                    .iter()
                    .any(|key| {
                        item.get(*key)
                            .and_then(Value::as_str)
                            .is_some_and(|v| v.to_lowercase().contains(&search))
                    })
            })
            .collect();
        let total = page.total + extra_items.len();
        if items.len() < limit && !extra_items.is_empty() {
            let extra_offset = offset.saturating_sub(page.total);
            let remaining = limit - items.len();
            items.extend(
                extra_items
                    .iter()
                    .skip(extra_offset)
                    .take(remaining)
                    .cloned(),
            );
        }
        let version = if extra_items.is_empty() {
            page.apps_version.to_string()
        } else {
            let fp = list_fingerprint(
                extra_items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str)),
            );
            format!("{}:{fp}", page.apps_version)
        };
        Ok((json!({"items": items, "total": total, "offset": offset, "limit": limit, "scope": scope, "counts": counts}), version))
    })
    .await;

    match result {
        Ok(Ok((body, version))) => {
            let mut resp = Json(body).into_response();
            if let Ok(val) = HeaderValue::from_str(&version) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-dataset-version"), val);
            }
            resp
        }
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string()})),
        )
            .into_response(),
    }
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
            if validate_folder_name(folder).is_err() {
                return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
                    .into_response();
            }
            let app_root = state.output_dir.join("applications");
            let Ok(artifact_folder) = safe_artifact_folder(&app_root, folder) else {
                return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
                    .into_response();
            };
            let file_path = artifact_folder.join(parts.collect::<Vec<_>>().join("/"));
            (app_root, file_path)
        }
        "by-id" => {
            let Some(app_id) = parts.next() else {
                return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
                    .into_response();
            };
            let app_id = match require_tracked_id(app_id) {
                Ok(id) => id,
                Err(resp) => return resp,
            };
            let remaining = parts.collect::<Vec<_>>().join("/");
            let db_path = state.db_path.clone();
            let output_dir = state.output_dir.clone();
            let owned = tokio::task::spawn_blocking(move || {
                resolve_owned_package_for_id(db_path.as_deref(), &output_dir, &app_id)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
            let Some((kind, _, artifact_folder)) = owned else {
                return detail_response(StatusCode::NOT_FOUND, "Not Found");
            };
            (state.output_dir.join(kind), artifact_folder.join(remaining))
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
    let db_path = state.db_path.clone();
    let root = state.output_dir.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Value>, String> {
        let build_from_folder = |id: &str,
                                 kind: &str,
                                 folder_name: &str,
                                 folder: &Path,
                                 app: Option<&ApplicationRecord>| {
            let info = match app {
                Some(rec) => parse_app_folder_info_with_cv(folder, &rec.cv_filename),
                None => parse_app_folder_info(folder),
            };
            let tailored = safe_artifact_file(folder, "tailored_resume.json")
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
            let proof = safe_artifact_file(folder, "submission_proof.png")
                .is_ok_and(|path| path.is_file());
            let fail = safe_artifact_file(folder, "submission_failed.png")
                .is_ok_and(|path| path.is_file());
            match app {
                Some(rec) => json!({
                    "id": encode_tracked_id(&rec.id),
                    "company": rec.company,
                    "title": rec.title,
                    "job_url": rec.job_url,
                    "notes": rec.notes,
                    "status": rec.status,
                    "platform": rec.platform,
                    "submission_type": rec.submission_type,
                    "cv_filename": info.cv_name,
                    "cv_pdf_url": file_url(&info.cv_name),
                    "cover_letter": info.cover_letter_text,
                    "tailored_resume": tailored,
                    "bookmarklet": bookmarklet,
                    "proof_screenshot_url": if proof { file_url("submission_proof.png") } else { String::new() },
                    "fail_screenshot_url": if fail { file_url("submission_failed.png") } else { String::new() }
                }),
                None => {
                    let job_url = Package::read(&root.join(kind), folder_name)
                        .map(|pkg| pkg.job_url().to_string())
                        .unwrap_or_default();
                    let is_applied = kind == "applied";
                    json!({
                        "id": id,
                        "company": info.company,
                        "title": info.title,
                        "job_url": job_url,
                        "notes": if is_applied { "Application package in applied folder" } else { "" },
                        "status": if is_applied { "applied" } else { "pending" },
                        "platform": "Generic",
                        "submission_type": if is_applied { "folder_applied" } else { "folder_only" },
                        "cv_filename": info.cv_name,
                        "cv_pdf_url": file_url(&info.cv_name),
                        "cover_letter": info.cover_letter_text,
                        "tailored_resume": tailored,
                        "bookmarklet": bookmarklet,
                        "proof_screenshot_url": if proof { file_url("submission_proof.png") } else { String::new() },
                        "fail_screenshot_url": if fail { file_url("submission_failed.png") } else { String::new() },
                        "has_artifacts": true
                    })
                }
            }
        };

        if let Some((kind, folder_name)) = parse_folder_record_id(&app_id) {
            let folder = safe_artifact_folder(&root.join(kind), folder_name)
                .ok()
                .filter(|path| path.is_dir());
            return Ok(folder.map(|path| {
                build_from_folder(&app_id, kind, folder_name, &path, None)
            }));
        }

        let explicit_tracked = app_id.starts_with(TRACKED_ID_PREFIX);
        let lookup_id = decode_tracked_id(&app_id);
        init_db(db_path.as_deref()).map_err(|e| e.to_string())?;
        let conn = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
        let mut db_app = get_application_on_conn(&conn, lookup_id).map_err(|e| e.to_string())?;
        if db_app.is_none() && !explicit_tracked {
            db_app = get_application_by_folder_name_on_conn(&conn, lookup_id)
                .map_err(|e| e.to_string())?;
        }

        if let Some(app) = db_app {
            let found = resolve_tracked_artifact_folder(&conn, &root, &app, true)
                .map_err(|e| e.to_string())?;
            if let Some((kind, folder_name, folder)) = found {
                Ok(Some(build_from_folder(&app.id, kind, &folder_name, &folder, Some(&app))))
            } else {
                Ok(Some(json!({
                    "id": encode_tracked_id(&app.id),
                    "company": app.company,
                    "title": app.title,
                    "job_url": app.job_url,
                    "notes": app.notes,
                    "status": app.status,
                    "platform": app.platform,
                    "submission_type": app.submission_type,
                    "cv_filename": "",
                    "cv_pdf_url": "",
                    "cover_letter": "",
                    "tailored_resume": {},
                    "bookmarklet": "",
                    "proof_screenshot_url": "",
                    "fail_screenshot_url": "",
                    "has_artifacts": false
                })))
            }
        } else if explicit_tracked {
            Ok(None)
        } else {
            let mut found: Vec<_> = ["applications", "applied"]
                .into_iter()
                .filter_map(|kind| {
                    let folder = safe_artifact_folder(&root.join(kind), &app_id).ok()?;
                    folder.is_dir().then_some((kind, folder))
                })
                .collect();
            if found.len() == 1 {
                let (kind, folder) = found.remove(0);
                let id = folder_record_id(kind, &app_id);
                Ok(Some(build_from_folder(&id, kind, &app_id, &folder, None)))
            } else {
                Ok(None)
            }
        }
    })
    .await;

    match result {
        Ok(Ok(Some(body))) => Json(body).into_response(),
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Application not found"})),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": e})),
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
    let app_id = match require_tracked_id(&app_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if get_application(&app_id, db_path.as_deref())
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Ok(false);
        }
        let _move_lock = lock_package_moves(&output_dir)?;
        if !dismiss_application(&app_id, db_path.as_deref()).map_err(|e| e.to_string())? {
            return Ok(false);
        }
        let owned_folder = (|| -> Result<Option<PathBuf>, String> {
            let conn = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
            let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            let Some(app) =
                get_application_on_conn(&snapshot, &app_id).map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            Ok(resolve_owned_package_on_conn(&snapshot, &output_dir, &app)?.map(|(_, _, p)| p))
        })()
        .map_err(|error| format!("Application dismissed but folder cleanup failed: {error}"))?;
        if let Some(folder) = owned_folder {
            if let Err(error) = fs::remove_dir_all(&folder) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!(
                        "Application dismissed but folder cleanup failed: {error}"
                    ));
                }
            }
        }
        let _ = sync_tracker_csv(db_path.as_deref(), None);
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|res| res);

    match result {
        Ok(true) => Json(json!({
            "status": "success",
            "message": "Application dismissed and removed from queue"
        }))
        .into_response(),
        Ok(false) => detail_response(StatusCode::NOT_FOUND, "Application not found"),
        Err(error) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn api_update_cover_letter(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let app_id = match require_tracked_id(&app_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let text = body
        .get("cover_letter")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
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
    let output_dir = state.output_dir.clone();
    let db_path = state.db_path.clone();
    let write_result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let internal = |msg: String| (StatusCode::INTERNAL_SERVER_ERROR, msg);
        #[cfg(test)]
        pause_on_app_gate(&BEFORE_COVER_SAVE_LOCK_GATES, &app.id);
        let staging = create_stage_dir(&output_dir, ".cover-stage-").map_err(internal)?;
        publish_staged_for_app(
            &output_dir,
            db_path.as_deref(),
            staging,
            &app,
            "cover letter update",
            |tx, target, publish, gen_dir, backup_dir| {
                if target.created_new && !target.app.job_url.trim().is_empty() {
                    let marker = safe_artifact_file(gen_dir, "APPLY_HERE.txt").map_err(|e| {
                        internal(format!("Failed to stage cover letter marker: {e}"))
                    })?;
                    fs::write(marker, target.app.job_url.trim()).map_err(|e| {
                        internal(format!("Failed to stage cover letter marker: {e}"))
                    })?;
                }
                let staged_letter = safe_artifact_file(gen_dir, "cover_letter.txt")
                    .map_err(|e| internal(format!("Failed to stage cover letter: {e}")))?;
                fs::write(staged_letter, &text)
                    .map_err(|e| internal(format!("Failed to stage cover letter: {e}")))?;
                if target.folder_name != target.app.folder_name {
                    let updated = tx
                        .execute(
                            "UPDATE applications SET folder_name = ?1 WHERE id = ?2",
                            rusqlite::params![target.folder_name, &target.app.id],
                        )
                        .map_err(|e| {
                            internal(format!("Failed to persist cover letter metadata: {e}"))
                        })?;
                    if updated == 0 {
                        return Err((StatusCode::NOT_FOUND, "Application not found".into()));
                    }
                }
                publish
                    .install_from(gen_dir, backup_dir, CoverLetterBaseline::Replace)
                    .map_err(|e| internal(format!("Failed to update cover letter: {e}")))?;
                Ok(())
            },
        )
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    .and_then(|res| res);
    if let Err((status, detail)) = write_result {
        return detail_response(status, detail);
    }
    Json(json!({"status": "success", "message": "Cover letter updated"})).into_response()
}

fn pick_owned_package<'a>(
    row: &'a ResolvedRowPackages,
    status: &str,
) -> Option<(&'static str, &'a str, &'a Path)> {
    let queued = ("applications", row.queued.as_ref());
    let applied = ("applied", row.applied.as_ref());
    let ordered = if status.eq_ignore_ascii_case("applied") {
        [applied, queued]
    } else {
        [queued, applied]
    };
    ordered.into_iter().find_map(|(kind, package)| {
        package.map(|pkg| (kind, pkg.name.as_str(), pkg.path.as_path()))
    })
}

fn resolve_owned_package_for_id(
    db_path: Option<&Path>,
    output_dir: &Path,
    app_id: &str,
) -> Result<Option<(&'static str, String, PathBuf)>, String> {
    let Some(app) = get_application(app_id, db_path).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let conn = get_connection(db_path).map_err(|e| e.to_string())?;
    let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let Some((kind, owned_name, _)) = resolve_owned_package_on_conn(&snapshot, output_dir, &app)?
    else {
        return Ok(None);
    };
    if validate_folder_name(&owned_name).is_err() {
        return Ok(None);
    }
    let Ok(folder) = safe_artifact_folder(&output_dir.join(kind), &owned_name) else {
        return Ok(None);
    };
    Ok(folder.is_dir().then_some((kind, owned_name, folder)))
}

/// Resolves an existing package folder strictly owned by `app` via
/// `resolve_snapshot_on_conn` (never matching by folder name alone).
fn resolve_owned_package_on_conn(
    conn: &rusqlite::Connection,
    output_dir: &Path,
    app: &ApplicationRecord,
) -> Result<Option<(&'static str, String, PathBuf)>, String> {
    let apps_dir = output_dir.join("applications");
    let applied_dir = output_dir.join("applied");
    let resolved = resolve_snapshot_on_conn(
        conn,
        std::slice::from_ref(app),
        &applied_dir,
        &apps_dir,
        None,
        |_| None,
        None,
    )
    .map_err(|e| e.to_string())?;
    Ok(resolved
        .row(&app.id)
        .and_then(|row| pick_owned_package(row, &app.status))
        .map(|(kind, name, path)| (kind, name.to_string(), path.to_path_buf())))
}

fn verify_package_url_owner(
    conn: &rusqlite::Connection,
    app: &ApplicationRecord,
) -> Result<(), (StatusCode, String)> {
    let internal =
        |e: job_applier_core::db::DbError| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    match match_url_on_conn(conn, &app.job_url).map_err(internal)? {
        UrlMatch::Unique(id) if id == app.id => Ok(()),
        UrlMatch::Ambiguous => Err((
            StatusCode::CONFLICT,
            "Cannot publish package: job URL matches multiple applications".into(),
        )),
        UrlMatch::Unique(_) | UrlMatch::None => Err((
            StatusCode::CONFLICT,
            "Cannot publish package: job URL does not uniquely identify this application".into(),
        )),
    }
}

/// Resolves the package folder exclusively owned by `app` for writes such as
/// cover-letter saves and CV regeneration. Callers must hold
/// `lock_package_moves(output_dir)` through the write and metadata commit.
fn resolve_owned_or_allocate_folder_on_conn(
    snapshot: &rusqlite::Connection,
    output_dir: &Path,
    app: &ApplicationRecord,
) -> Result<(&'static str, String, PathBuf, bool), (StatusCode, String)> {
    use rusqlite::OptionalExtension as _;

    let internal = |msg: String| (StatusCode::INTERNAL_SERVER_ERROR, msg);
    verify_package_url_owner(snapshot, app)?;
    if let Some((kind, name, path)) =
        resolve_owned_package_on_conn(snapshot, output_dir, app).map_err(internal)?
    {
        return Ok((kind, name, path, false));
    }
    let apps_dir = output_dir.join("applications");
    let applied_dir = output_dir.join("applied");

    let raw_base = row_package_name(app);
    let base = if validate_folder_name(raw_base).is_ok() {
        raw_base.to_string()
    } else {
        sanitize_name(raw_base)
    };
    let id_suffix = sanitize_name(&app.id);
    let is_claimed_by_other = |candidate: &str| -> Result<bool, (StatusCode, String)> {
        let found: Option<i64> = snapshot
            .query_row(
                "SELECT 1 FROM applications
                 WHERE id != ?1 AND (folder_name = ?2 OR (folder_name = '' AND id = ?2))
                 LIMIT 1;",
                rusqlite::params![&app.id, candidate],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| internal(e.to_string()))?;
        Ok(found.is_some())
    };
    let path_exists_any = |candidate: &str| -> bool {
        apps_dir.join(candidate).symlink_metadata().is_ok()
            || applied_dir.join(candidate).symlink_metadata().is_ok()
    };

    let mut candidates = vec![base.clone()];
    if !id_suffix.is_empty() && !base.ends_with(&format!("_{id_suffix}")) && base != id_suffix {
        candidates.push(format!("{base}_{id_suffix}"));
    }
    for n in 2..=1000_u32 {
        let stem = if id_suffix.is_empty() {
            base.as_str()
        } else {
            &candidates[candidates.len().min(2) - 1]
        };
        candidates.push(format!("{stem}_{n}"));
    }

    let (kind, root) = if app.status.eq_ignore_ascii_case("applied") {
        ("applied", &applied_dir)
    } else {
        ("applications", &apps_dir)
    };
    fs::create_dir_all(root).map_err(|e| internal(e.to_string()))?;
    for candidate in candidates {
        if validate_folder_name(&candidate).is_err() {
            continue;
        }
        if is_claimed_by_other(&candidate)? || path_exists_any(&candidate) {
            continue;
        }
        let Ok(folder) = safe_artifact_folder(root, &candidate) else {
            continue;
        };
        match fs::create_dir(&folder) {
            Ok(()) => return Ok((kind, candidate, folder, true)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(internal(err.to_string())),
        }
    }
    Err(internal(
        "Could not allocate an unowned application folder".into(),
    ))
}

/// Atomically marks a still-pending application as `skipped` and appends
/// `prune_note` to its current database `notes` without overwriting concurrent writes.
fn prune_pending_application(
    conn: &rusqlite::Connection,
    app_id: &str,
    prune_note: &str,
) -> Result<bool, rusqlite::Error> {
    let now = now_local_str();
    let changed = conn.execute(
        "UPDATE applications
         SET status = 'skipped',
             notes = CASE
                 WHEN notes IS NULL OR TRIM(notes) = '' THEN ?1
                 WHEN instr(notes, ?1) > 0 THEN notes
                 ELSE TRIM(notes) || char(10) || ?1
             END,
             updated_at = ?2
         WHERE id = ?3 AND LOWER(status) = 'pending';",
        rusqlite::params![prune_note, &now, app_id],
    )?;
    Ok(changed > 0)
}

#[derive(Clone, Copy)]
enum CoverLetterBaseline<'a> {
    Replace,
    ExactBytes(Option<&'a [u8]>),
    ExpectedText(&'a str),
}

fn create_stage_dir(output_dir: &Path, prefix: &str) -> Result<tempfile::TempDir, String> {
    ensure_no_symlink_components(output_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(output_dir).map_err(|e| e.to_string())?;
    let staging = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(output_dir)
        .map_err(|e| e.to_string())?;
    fs::create_dir(staging.path().join("new")).map_err(|e| e.to_string())?;
    fs::create_dir(staging.path().join("backup")).map_err(|e| e.to_string())?;
    Ok(staging)
}

struct PublishTarget<'a> {
    app: &'a ApplicationRecord,
    kind: &'static str,
    folder_name: &'a str,
    folder: &'a Path,
    created_new: bool,
}

fn publish_staged_for_app<T, F>(
    output_dir: &Path,
    db_path: Option<&Path>,
    staging: tempfile::TempDir,
    initial: &ApplicationRecord,
    action: &str,
    f: F,
) -> Result<T, (StatusCode, String)>
where
    F: FnOnce(
        &rusqlite::Connection,
        PublishTarget<'_>,
        &mut StagedPublish,
        &Path,
        &Path,
    ) -> Result<T, (StatusCode, String)>,
{
    let internal = |msg: String| (StatusCode::INTERNAL_SERVER_ERROR, msg);
    let _move_lock = lock_package_moves(output_dir).map_err(internal)?;
    let mut conn = get_connection(db_path)
        .map_err(|e| internal(format!("Failed to persist {action} metadata: {e}")))?;
    let gen_dir = staging.path().join("new");
    let backup_dir = staging.path().join("backup");
    let staged = std::cell::RefCell::new(None::<StagedPublish>);
    let restore_failed = std::cell::Cell::new(false);
    let rollback_once = || -> Result<(), String> {
        let Some(record) = staged.borrow_mut().take() else {
            return Ok(());
        };
        let res = record.rollback();
        if res.is_err() {
            restore_failed.set(true);
        }
        res
    };
    let outcome = with_immediate_write_tx(
        &mut conn,
        |tx| {
            let Some(current_app) =
                get_application_on_conn(tx, &initial.id).map_err(|e| internal(e.to_string()))?
            else {
                return Err((StatusCode::NOT_FOUND, "Application not found".into()));
            };
            if current_app.job_url != initial.job_url
                || current_app.status.eq_ignore_ascii_case("dismissed")
            {
                return Err((
                    StatusCode::CONFLICT,
                    format!("Application changed during {action}"),
                ));
            }
            let (kind, folder_name, folder, created_new) =
                resolve_owned_or_allocate_folder_on_conn(tx, output_dir, &current_app)?;
            *staged.borrow_mut() = Some(StagedPublish {
                folder: folder.clone(),
                created_new,
                installed: Vec::new(),
            });
            let mut guard = staged.borrow_mut();
            let publish = guard.as_mut().expect("staged publish initialized");
            f(
                tx,
                PublishTarget {
                    app: &current_app,
                    kind,
                    folder_name: &folder_name,
                    folder: &folder,
                    created_new,
                },
                publish,
                &gen_dir,
                &backup_dir,
            )
        },
        rollback_once,
        |e| internal(format!("Failed to persist {action} metadata: {e}")),
    );
    let outcome = match outcome {
        Ok(val) => Ok(val),
        Err((status, msg)) => match rollback_once() {
            Ok(()) => Err((status, msg)),
            Err(rb_err) => Err((status, format!("{msg}; {rb_err}"))),
        },
    };
    if restore_failed.get() {
        // Keep backup files on disk only when restoring them failed.
        let _ = staging.keep();
    }
    outcome
}

/// Tracks staged package files moved into a live package so a failed install or
/// SQLite commit restores prior bytes (or removes a newly allocated folder).
struct StagedPublish {
    folder: PathBuf,
    created_new: bool,
    installed: Vec<(PathBuf, Option<PathBuf>)>,
}

impl StagedPublish {
    /// Installs files from `gen_dir` into `self.folder`, copying any replaced
    /// file to `backup_dir` first. Returns `true` if a `cover_letter.txt`
    /// diverging from `cover_letter_baseline` was preserved instead of overwritten.
    fn install_from(
        &mut self,
        gen_dir: &Path,
        backup_dir: &Path,
        cover_letter_baseline: CoverLetterBaseline<'_>,
    ) -> Result<bool, String> {
        let mut kept_cover_letter = false;
        let entries = fs::read_dir(gen_dir).map_err(|e| e.to_string())?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "Non-UTF-8 staged artifact filename".to_string())?;
            let src = entry.path();
            if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                return Err(format!("Refusing to publish non-regular artifact {name}"));
            }
            let dest = safe_artifact_file(&self.folder, &name).map_err(|e| e.to_string())?;
            if name == "cover_letter.txt" {
                let should_keep = match cover_letter_baseline {
                    CoverLetterBaseline::Replace => false,
                    CoverLetterBaseline::ExactBytes(expected) => match fs::read(&dest) {
                        Ok(bytes) => expected != Some(bytes.as_slice()),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            expected.is_some()
                        }
                        Err(err) => return Err(err.to_string()),
                    },
                    CoverLetterBaseline::ExpectedText(expected) => match fs::read(&dest) {
                        Ok(bytes) => std::str::from_utf8(&bytes)
                            .map(|text| text.trim() != expected.trim())
                            .unwrap_or(true),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            !expected.trim().is_empty()
                        }
                        Err(err) => return Err(err.to_string()),
                    },
                };
                if should_keep {
                    kept_cover_letter = true;
                    continue;
                }
            }
            let backup = match fs::symlink_metadata(&dest) {
                Ok(meta) if meta.file_type().is_file() => {
                    let bak = backup_dir.join(&name);
                    fs::copy(&dest, &bak).map_err(|e| e.to_string())?;
                    Some(bak)
                }
                Ok(_) => return Err(format!("Refusing to overwrite non-regular artifact {name}")),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.to_string()),
            };
            fs::rename(&src, &dest).map_err(|e| e.to_string())?;
            self.installed.push((dest, backup));
        }
        Ok(kept_cover_letter)
    }

    fn rollback(&self) -> Result<(), String> {
        if self.created_new {
            return match fs::remove_dir_all(&self.folder) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!("failed to remove new folder: {err}")),
            };
        }
        let mut errors = Vec::new();
        for (dest, backup) in self.installed.iter().rev() {
            let res = match backup {
                Some(bak) => fs::rename(bak, dest),
                None => match fs::remove_file(dest) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    other => other,
                },
            };
            if let Err(err) = res {
                errors.push(format!("{}: {err}", dest.display()));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("rollback failed: {}", errors.join("; ")))
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RegenerateCvRequest {
    #[serde(default)]
    expected_cover_letter: Option<String>,
}

async fn api_update_notes(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let app_id = match require_tracked_id(&app_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let Some(notes) = body.get("notes").and_then(Value::as_str) else {
        return detail_response(StatusCode::BAD_REQUEST, "notes must be a string");
    };
    let db_path = state.db_path.as_deref();
    match update_application_notes(&app_id, notes, db_path) {
        Ok(Some(state_revision)) => {
            let _ = sync_tracker_csv(db_path, None);
            Json(json!({
                "status": "success",
                "notes": notes,
                "state_revision": state_revision,
                "message": "Notes saved"
            }))
            .into_response()
        }
        Ok(None) => detail_response(StatusCode::NOT_FOUND, "Application not found"),
        Err(error) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn api_regenerate_cv(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    body: Option<Json<RegenerateCvRequest>>,
) -> impl IntoResponse {
    let app_id = match require_tracked_id(&app_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let expected_cover_letter = body.and_then(|Json(req)| req.expected_cover_letter);
    let app = match get_application(&app_id, state.db_path.as_deref()) {
        Ok(Some(app)) => app,
        Ok(None) => return detail_response(StatusCode::NOT_FOUND, "Application not found"),
        Err(error) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let ownership = get_connection(state.db_path.as_deref())
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
        .and_then(|conn| verify_package_url_owner(&conn, &app));
    if let Err((status, detail)) = ownership {
        return detail_response(status, detail);
    }
    let master_path = state.project_root.join("data").join("master_resume.json");
    let example_path = state
        .project_root
        .join("data")
        .join("master_resume.example.json");
    let master_res = if master_path.is_file() {
        load_master_resume(Some(&master_path))
    } else if example_path.is_file() {
        load_master_resume(Some(&example_path))
    } else {
        load_master_resume(None)
    };
    let Ok(master) = master_res else {
        return detail_response(StatusCode::INTERNAL_SERVER_ERROR, "Master resume missing");
    };
    let output_dir = state.output_dir.clone();
    let db_path = state.db_path.clone();
    let app_for_prep = app.clone();
    let capture_baseline = expected_cover_letter.is_none();
    let prep = tokio::task::spawn_blocking(move || -> Result<_, String> {
        #[cfg(test)]
        pause_on_app_gate(&BEFORE_REGEN_BASELINE_GATES, &app_for_prep.id);
        let staging = create_stage_dir(&output_dir, ".regen-stage-")?;
        let initial_cover_letter = if capture_baseline {
            let conn = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
            let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            resolve_owned_package_on_conn(&snapshot, &output_dir, &app_for_prep)?.and_then(
                |(_, _, folder)| {
                    safe_artifact_file(&folder, "cover_letter.txt")
                        .ok()
                        .and_then(|path| fs::read(path).ok())
                },
            )
        } else {
            None
        };
        Ok((staging, initial_cover_letter))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|res| res);
    let (staging, initial_cover_letter) = match prep {
        Ok(prepared) => prepared,
        Err(detail) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, detail),
    };
    let gen_dir = staging.path().join("new");
    let bundle = match tailor_and_generate(
        &master,
        &app.company,
        &app.title,
        "",
        &app.job_url,
        &gen_dir,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    #[cfg(test)]
    let mut bundle = bundle;
    #[cfg(test)]
    if let Some(letter) = REGEN_TEST_COVER_LETTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|map| map.remove(&app.id))
    {
        let _ = fs::write(gen_dir.join("cover_letter.txt"), &letter);
        bundle.cover_letter = letter;
    }
    let cv_filename = bundle
        .pdf_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_string();
    let output_dir = state.output_dir.clone();
    let db_path = state.db_path.clone();
    let cv_for_publish = cv_filename.clone();
    let published = tokio::task::spawn_blocking(
        move || -> Result<(&'static str, String, PathBuf, bool), (StatusCode, String)> {
            let internal = |msg: String| (StatusCode::INTERNAL_SERVER_ERROR, msg);
            publish_staged_for_app(
                &output_dir,
                db_path.as_deref(),
                staging,
                &app,
                "CV regeneration",
                |tx, target, publish, gen_dir, backup_dir| {
                    let stored_cv = if cv_for_publish.is_empty() {
                        target.app.cv_filename.as_str()
                    } else {
                        cv_for_publish.as_str()
                    };
                    let updated = tx
                        .execute(
                            "UPDATE applications SET cv_filename = ?1, folder_name = ?2 WHERE id = ?3",
                            rusqlite::params![stored_cv, target.folder_name, &target.app.id],
                        )
                        .map_err(|e| {
                            internal(format!("Failed to persist regenerated CV metadata: {e}"))
                        })?;
                    if updated == 0 {
                        return Err((StatusCode::NOT_FOUND, "Application not found".into()));
                    }
                    let baseline = match expected_cover_letter.as_deref() {
                        Some(expected) => CoverLetterBaseline::ExpectedText(expected),
                        None => CoverLetterBaseline::ExactBytes(initial_cover_letter.as_deref()),
                    };
                    let kept_cover_letter = publish
                        .install_from(gen_dir, backup_dir, baseline)
                        .map_err(|e| internal(format!("Failed to publish regenerated CV: {e}")))?;
                    Ok((
                        target.kind,
                        target.folder_name.to_string(),
                        target.folder.to_path_buf(),
                        kept_cover_letter,
                    ))
                },
            )
        },
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    .and_then(|res| res);

    match published {
        Ok((kind, folder_name, folder, kept_cover_letter)) => {
            let (pdf_path, cv_pdf_url) = if cv_filename.is_empty() {
                (PathBuf::new(), String::new())
            } else {
                (
                    folder.join(&cv_filename),
                    format!("/files/{kind}/{folder_name}/{cv_filename}"),
                )
            };
            let cover_letter = if kept_cover_letter {
                String::new()
            } else {
                bundle.cover_letter
            };
            Json(json!({
                "status": "regenerated",
                "pdf_path": pdf_path,
                "cv_filename": cv_filename,
                "cv_pdf_url": cv_pdf_url,
                "cover_letter": cover_letter,
                "message": "Tailored CV regenerated."
            }))
            .into_response()
        }
        Err((status, detail)) => detail_response(status, detail),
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
    let app_id = match require_tracked_id(&app_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(response) = require_assisted_mode(&body) {
        return response;
    }
    let Ok(Some(app)) = get_application(&app_id, state.db_path.as_deref()) else {
        return detail_response(StatusCode::NOT_FOUND, "Application not found");
    };
    if app.status.eq_ignore_ascii_case("applied") {
        return detail_response(
            StatusCode::CONFLICT,
            "Applied applications must be requeued from the tracker",
        );
    }
    match enqueue_unless_live(&app, state.db_path.as_deref()) {
        Ok(job_id) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "queued",
                "job_id": job_id,
                "app_id": encode_tracked_id(&app.id),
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
    let mut ids = Vec::new();
    match body.get("app_ids") {
        None | Some(Value::Null) => {}
        Some(Value::Array(raw_ids)) => {
            for id in raw_ids {
                match optional_tracked_id(Some(id)) {
                    Ok(Some(app_id)) => ids.push(app_id),
                    Ok(None) => {}
                    Err(resp) => return resp,
                }
            }
        }
        Some(_) => {
            return detail_response(
                StatusCode::BAD_REQUEST,
                "app_ids must be an array of strings",
            );
        }
    }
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
            if app.status.eq_ignore_ascii_case("applied") {
                return (
                    app,
                    false,
                    "Applied applications must be requeued from the tracker".into(),
                );
            }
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
            skipped.push(json!({"app_id": encode_tracked_id(&app.id), "reason": reason}));
            continue;
        }
        match enqueue_unless_live(&app, db_path) {
            Ok(job_id) => job_ids.push(job_id),
            Err(error) => {
                skipped.push(json!({"app_id": encode_tracked_id(&app.id), "reason": error}))
            }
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

fn verify_expected_revision(
    tx: &rusqlite::Connection,
    app_id: &str,
    expected: Option<i64>,
) -> Result<Result<(), String>, String> {
    let Some(exp) = expected else {
        return Ok(Err(format!(
            "Application {app_id} requires expected_revision; reload and try again"
        )));
    };
    let cur = read_app_revision_on_conn(tx, app_id).map_err(|e| e.to_string())?;
    Ok((cur == Some(exp)).then_some(()).ok_or_else(|| {
        format!(
            "Application {app_id} changed concurrently (expected revision {exp}, found {cur:?})"
        )
    }))
}

enum MarkDoneError {
    NotFound(String),
    Conflict(String),
    Internal(String),
}

async fn api_mark_done(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let app_id = match require_tracked_id(&app_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let payload: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    let expected_status = payload
        .get("expected_status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expected_job_state = payload
        .get("expected_job_state")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string());
    let expected_folder = payload
        .get("folder_name")
        .or_else(|| payload.get("expected_folder_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expected_revision = payload.get("expected_revision").and_then(Value::as_i64);

    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<String, MarkDoneError> {
        init_db(db_path.as_deref()).map_err(|e| MarkDoneError::Internal(e.to_string()))?;
        let mut conn =
            get_connection(db_path.as_deref()).map_err(|e| MarkDoneError::Internal(e.to_string()))?;
        let applied_dir = output_dir.join("applied");
        let apps_dir = output_dir.join("applications");
        let moved: std::cell::RefCell<Option<(PathBuf, PathBuf)>> = std::cell::RefCell::new(None);
        let journal_written = std::cell::Cell::new(false);
        let _move_lock = lock_package_moves(&output_dir).map_err(MarkDoneError::Internal)?;

        let folder_name = with_immediate_write_tx(
            &mut conn,
            |tx| {
                recover_move_journal_on_conn(tx, &output_dir)
                    .map_err(MarkDoneError::Internal)?;
                let app = get_application_on_conn(tx, &app_id)
                    .map_err(|e| MarkDoneError::Internal(e.to_string()))?
                    .ok_or_else(|| MarkDoneError::NotFound("Application not found".into()))?;
                if app.status.eq_ignore_ascii_case("applied") {
                    return Err(MarkDoneError::Conflict(
                        "Application is already marked applied".into(),
                    ));
                }
                verify_expected_revision(tx, &app.id, expected_revision)
                    .map_err(MarkDoneError::Internal)?
                    .map_err(MarkDoneError::Conflict)?;
                if let Some(exp) = &expected_status {
                    if !app.status.eq_ignore_ascii_case(exp) {
                        return Err(MarkDoneError::Conflict(format!(
                            "Application {} status changed concurrently (expected {}, found {})",
                            app.id, exp, app.status
                        )));
                    }
                }
                if let Some(exp_job_state) = &expected_job_state {
                    let current_job_state: String = tx
                        .query_row(
                            &format!(
                                "SELECT state FROM automation_jobs WHERE app_id = ?1 ORDER BY {CURRENT_JOB_ORDER_SQL} LIMIT 1;"
                            ),
                            rusqlite::params![app.id],
                            |r| r.get(0),
                        )
                        .unwrap_or_default();
                    if !current_job_state.eq_ignore_ascii_case(exp_job_state) {
                        return Err(MarkDoneError::Conflict(format!(
                            "Application {} queue state changed concurrently (expected '{}', found '{}')",
                            app.id, exp_job_state, current_job_state
                        )));
                    }
                }
                let source = if let Some(req_folder) = &expected_folder {
                    let Some(pkg) = Package::read(&apps_dir, req_folder) else {
                        return Err(MarkDoneError::Conflict(format!(
                            "Selected application package {req_folder} is missing or was moved"
                        )));
                    };
                    let own = resolve_packages_on_conn(tx, std::slice::from_ref(&pkg))
                        .map_err(|e| MarkDoneError::Internal(e.to_string()))?
                        .remove(0);
                    if !own.is_owned_by(&app.id) {
                        return Err(MarkDoneError::Conflict(own.reason(req_folder)));
                    }
                    pkg
                } else {
                    let snapshot = resolve_snapshot_on_conn(
                        tx,
                        std::slice::from_ref(&app),
                        &applied_dir,
                        &apps_dir,
                        None,
                        |_| None,
                        None,
                    )
                    .map_err(|e| MarkDoneError::Internal(e.to_string()))?;
                    let resolved = snapshot.row(&app.id).cloned().unwrap_or_default();
                    match resolved.queued {
                        Some(pkg) => pkg,
                        None => {
                            if let Some((name, ownership)) = resolved.named_queued_issue {
                                return Err(MarkDoneError::Conflict(ownership.reason(&name)));
                            }
                            if resolved.applied.is_some() {
                                return Err(MarkDoneError::Conflict(
                                    "Application package was already moved to applied".into(),
                                ));
                            }
                            return Err(MarkDoneError::NotFound("Application not found".into()));
                        }
                    }
                };
                let target = safe_artifact_folder(&applied_dir, &source.name)
                    .map_err(|_| MarkDoneError::NotFound("Application not found".into()))?;
                if target.exists() {
                    return Err(MarkDoneError::Conflict(
                        "Application already exists in applied".into(),
                    ));
                }
                let info = parse_app_folder_info_with_cv(&source.path, &app.cv_filename);
                let company = if app.company.trim().is_empty() {
                    info.company.as_str()
                } else {
                    app.company.as_str()
                };
                let title = if app.title.trim().is_empty() {
                    info.title.as_str()
                } else {
                    app.title.as_str()
                };
                let job_url = if app.job_url.trim().is_empty() {
                    source.job_url()
                } else {
                    app.job_url.as_str()
                };
                let move_nonce = new_move_nonce();
                let journal = PackageMoveJournal {
                    move_nonce,
                    from: source.path.clone(),
                    to: target.clone(),
                    aside: None,
                };
                write_move_journal(&output_dir, &journal).map_err(MarkDoneError::Internal)?;
                journal_written.set(true);
                #[cfg(test)]
                if take_move_fault(MoveFault::JournalWrite) {
                    return Err(MarkDoneError::Internal("simulated crash after journal write".into()));
                }
                if let Err(error) = fs::create_dir_all(&applied_dir)
                    .and_then(|_| fs::rename(&source.path, &target))
                {
                    remove_move_journal(&output_dir);
                    journal_written.set(false);
                    return Err(MarkDoneError::Internal(format!(
                        "Failed to mark application done: {error}"
                    )));
                }
                *moved.borrow_mut() = Some((source.path.clone(), target.clone()));
                #[cfg(test)]
                if take_move_fault(MoveFault::MoveRename) {
                    return Err(MarkDoneError::Internal("simulated crash after move rename".into()));
                }

                let now = job_applier_core::utils::now_local_str();
                let sql_result = (|| -> Result<(), String> {
                    let changed = tx
                        .execute(
                            "UPDATE applications SET company = ?1, title = ?2, job_url = ?3, status = 'applied', submission_type = 'web_dashboard', notes = CASE WHEN TRIM(notes) = '' THEN 'Marked as done from Web Dashboard' ELSE notes END, has_cover_letter = ?4, has_artifacts = 1, folder_name = ?5, updated_at = ?6 WHERE id = ?7",
                            rusqlite::params![
                                company,
                                title,
                                job_url,
                                info.has_cover_letter == "Yes",
                                source.name,
                                now,
                                app.id
                            ],
                        )
                        .map_err(|e| e.to_string())?;
                    if changed == 0 {
                        return Err("Application not found".into());
                    }
                    tx.execute(
                        "UPDATE automation_jobs SET state = 'applied', is_cancelled = 0, lease_owner = NULL, lease_expires_at = NULL, fencing_generation = fencing_generation + 1, error_code = NULL, error_message = NULL, updated_at = ?1 WHERE app_id = ?2 AND state IN ('ready', 'retry_wait', 'claimed', 'navigating', 'filling', 'validating', 'auth_required', 'mfa_required', 'captcha_required', 'unknown_question', 'site_changed')",
                        rusqlite::params![now, app.id],
                    )
                    .map_err(|e| e.to_string())?;
                    record_move_commit_nonce(tx, move_nonce).map_err(|e| e.to_string())?;
                    Ok(())
                })();
                if let Err(error) = sql_result {
                    let restored = match moved.borrow_mut().take() {
                        Some((src, dst)) => fs::rename(&dst, &src).is_ok(),
                        None => true,
                    };
                    if restored && journal_written.get() {
                        remove_move_journal(&output_dir);
                        journal_written.set(false);
                    }
                    return Err(MarkDoneError::Internal(format!(
                        "Failed to mark application done: {error}"
                    )));
                }
                Ok(source.name)
            },
            || {
                if let Some((src, dst)) = moved.borrow_mut().take() {
                    fs::rename(&dst, &src)
                        .map_err(|e| format!("Failed to restore moved folder: {e}"))?;
                }
                if journal_written.get() {
                    remove_move_journal(&output_dir);
                    journal_written.set(false);
                }
                Ok(())
            },
            |e| MarkDoneError::Internal(format!("Failed to mark application done: {e}")),
        )?;
        #[cfg(test)]
        if take_move_fault(MoveFault::CommitBeforeCleanup) {
            return Err(MarkDoneError::Internal(
                "simulated crash after commit before cleanup".into(),
            ));
        }
        #[cfg(test)]
        if journal_written.get() {
            pause_before_journal_cleanup();
        }
        if journal_written.get() {
            remove_move_journal(&output_dir);
        }
        Ok(folder_name)
    })
    .await
    .unwrap_or_else(|e| Err(MarkDoneError::Internal(e.to_string())));

    match result {
        Ok(folder_name) => {
            state.read_cache.dir_packages.clear();
            Json(json!({
                "status": "success",
                "message": format!("Moved to applied: {folder_name}")
            }))
            .into_response()
        }
        Err(MarkDoneError::NotFound(detail)) => {
            (StatusCode::NOT_FOUND, Json(json!({"detail": detail}))).into_response()
        }
        Err(MarkDoneError::Conflict(detail)) => {
            (StatusCode::CONFLICT, Json(json!({"detail": detail}))).into_response()
        }
        Err(MarkDoneError::Internal(detail)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": detail})),
        )
            .into_response(),
    }
}

fn diagnostics_response(id: &str, folder: &Path) -> Response {
    let Ok(diag) = safe_artifact_file(folder, "diagnostics.json") else {
        return detail_response(StatusCode::NOT_FOUND, "Not Found");
    };
    let data: Value = fs::read_to_string(diag)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    Json(json!({
        "app_id": id,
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

async fn api_app_diagnostics(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> Response {
    if let Some((kind, folder_name)) = parse_folder_record_id(&app_id) {
        return folder_diagnostics_response(&state.output_dir, kind, folder_name, &app_id);
    }
    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let id_for_lookup = decode_tracked_id(&app_id).to_owned();
    let resolved = tokio::task::spawn_blocking(move || {
        resolve_owned_package_for_id(db_path.as_deref(), &output_dir, &id_for_lookup)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|res| res);
    match resolved {
        Ok(Some((_, _, folder))) => diagnostics_response(&canonical_app_id(&app_id), &folder),
        Ok(None) => detail_response(StatusCode::NOT_FOUND, "Not Found"),
        Err(detail) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, detail),
    }
}

fn folder_diagnostics_response(
    output_dir: &Path,
    root: &str,
    folder_name: &str,
    id: &str,
) -> Response {
    if !matches!(root, "applications" | "applied") {
        return detail_response(StatusCode::NOT_FOUND, "Not Found");
    }
    let Ok(folder) = safe_artifact_folder(&output_dir.join(root), folder_name) else {
        return detail_response(StatusCode::NOT_FOUND, "Not Found");
    };
    if !folder.is_dir() {
        return detail_response(StatusCode::NOT_FOUND, "Not Found");
    }
    diagnostics_response(id, &folder)
}

async fn api_folder_diagnostics(
    State(state): State<AppState>,
    AxumPath((root, folder_name)): AxumPath<(String, String)>,
) -> Response {
    folder_diagnostics_response(&state.output_dir, &root, &folder_name, &folder_name)
}

fn prune_response(removed: &[String], label: &str) -> Json<Value> {
    let pruned = removed.len();
    let ids: Vec<String> = removed.iter().map(|id| encode_tracked_id(id)).collect();
    Json(json!({
        "status": "success",
        "pruned_count": pruned,
        "message": format!("Pruned {pruned} {label}."),
        "removed": pruned,
        "ids": ids
    }))
}

async fn api_prune_dupes(State(state): State<AppState>) -> impl IntoResponse {
    match prune_duplicate_applications(state.db_path.as_deref()) {
        Ok(removed) => {
            let _ = sync_tracker_csv(state.db_path.as_deref(), None);
            prune_response(&removed, "duplicate applications").into_response()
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
    prune_response(&removed, "inactive applications")
}

/// Location of an owned queued package: the tailored resume, else a token in its folder name.
fn package_location(pkg: &Package) -> Option<String> {
    let from_resume = safe_artifact_file(&pkg.path, "tailored_resume.json")
        .ok()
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
        pkg.name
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

    if let Err(error) = init_db(db_path) {
        return detail_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to initialize database for pruning: {error}"),
        );
    }
    let pending_apps = match list_applications(Some("pending"), db_path) {
        Ok(apps) => apps,
        Err(error) => {
            return detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load pending applications for pruning: {error}"),
            );
        }
    };
    let mut conn = match get_connection(db_path) {
        Ok(conn) => conn,
        Err(error) => {
            return detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to open database for pruning: {error}"),
            );
        }
    };
    let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(error) => {
            return detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to start prune transaction: {error}"),
            );
        }
    };
    let applied_dir = state.output_dir.join("applied");
    let resolved = match resolve_snapshot_on_conn(
        &tx,
        &pending_apps,
        &applied_dir,
        &apps_dir,
        None,
        |_| None,
        None,
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            return detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to resolve package ownership for pruning: {error}"),
            );
        }
    };
    let mut removed = Vec::new();
    for app in pending_apps {
        let Some(pkg) = resolved.row(&app.id).and_then(|row| row.queued.as_ref()) else {
            continue;
        };
        // Unknown and unqualified remote locations are kept.
        let Some(location) = package_location(pkg) else {
            continue;
        };
        if accept_all || location.eq_ignore_ascii_case("remote") || scope.matches(&location, "") {
            continue;
        }
        let prune_note = format!("Pruned non-matching region ({region}): {location}");
        match prune_pending_application(&tx, &app.id, &prune_note) {
            Ok(true) => removed.push(app.id),
            Ok(false) => {}
            Err(error) => {
                return detail_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to prune application {}: {error}", app.id),
                );
            }
        }
    }
    if let Err(error) = tx.commit() {
        return detail_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to commit prune transaction: {error}"),
        );
    }
    let _ = sync_tracker_csv(db_path, None);
    prune_response(&removed, "applications outside the region").into_response()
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

fn automation_status_job_on_conn(conn: &rusqlite::Connection, selector: &str) -> Option<Value> {
    let sql = match selector {
        "browser_owner" => "SELECT j.id, j.app_id, j.adapter, j.adapter_version, j.state, j.priority, j.lease_owner, j.lease_expires_at, j.fencing_generation, j.checkpoint, j.attempt_count, j.max_retries, j.next_retry_at, j.error_code, j.error_message, j.is_cancelled, j.created_at, j.updated_at, a.company, a.title, a.job_url FROM runtime_control rc JOIN automation_jobs j ON j.id = rc.browser_job_id JOIN applications a ON a.id = j.app_id WHERE rc.id = 1 AND rc.browser_session_generation = j.fencing_generation AND rc.browser_active = 1 AND rc.browser_is_closed = 0 AND j.state IN ('claimed', 'navigating', 'filling', 'validating', 'submit_intent', 'verifying', 'auth_required', 'mfa_required', 'captcha_required', 'unknown_question', 'ambiguous_submission') LIMIT 1;",
        "active" => "WITH latest_per_state(id, updated_at) AS (
            SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'claimed' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'navigating' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'filling' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'validating' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'submit_intent' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'verifying' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'auth_required' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'mfa_required' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'captcha_required' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'unknown_question' ORDER BY updated_at DESC LIMIT 1)
            UNION ALL SELECT * FROM (SELECT id, updated_at FROM automation_jobs WHERE state = 'ambiguous_submission' ORDER BY updated_at DESC LIMIT 1)
        )
        SELECT j.id, j.app_id, j.adapter, j.adapter_version, j.state, j.priority, j.lease_owner, j.lease_expires_at, j.fencing_generation, j.checkpoint, j.attempt_count, j.max_retries, j.next_retry_at, j.error_code, j.error_message, j.is_cancelled, j.created_at, j.updated_at, a.company, a.title, a.job_url
        FROM latest_per_state l
        JOIN automation_jobs j ON j.id = l.id
        JOIN applications a ON a.id = j.app_id
        ORDER BY l.updated_at DESC
        LIMIT 1;",
        _ => "SELECT j.id, j.app_id, j.adapter, j.adapter_version, j.state, j.priority, j.lease_owner, j.lease_expires_at, j.fencing_generation, j.checkpoint, j.attempt_count, j.max_retries, j.next_retry_at, j.error_code, j.error_message, j.is_cancelled, j.created_at, j.updated_at, a.company, a.title, a.job_url FROM automation_jobs j JOIN applications a ON a.id = j.app_id ORDER BY j.updated_at DESC LIMIT 1;",
    };
    conn.query_row(sql, [], |row| {
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "app_id": encode_tracked_id(&row.get::<_, String>(1)?),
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
    let db_path = state.db_path.clone();
    let (rc, counts, browser_owner_job, active_job, latest_job) =
        tokio::task::spawn_blocking(move || {
            let _ = init_db(db_path.as_deref());
            let Ok(conn) = get_connection(db_path.as_deref()) else {
                return (None, HashMap::new(), None, None, None);
            };
            let rc = get_runtime_control_on_conn(&conn).ok();
            let counts = read_job_state_counts_on_conn(&conn).unwrap_or_default();
            let browser_owner_job = automation_status_job_on_conn(&conn, "browser_owner");
            let active_job = browser_owner_job
                .clone()
                .or_else(|| automation_status_job_on_conn(&conn, "active"));
            let latest_job = if active_job.is_some() {
                None
            } else {
                automation_status_job_on_conn(&conn, "latest")
            };
            (rc, counts, browser_owner_job, active_job, latest_job)
        })
        .await
        .unwrap_or_default();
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
    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let read_cache = state.read_cache.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        init_db(db_path.as_deref()).map_err(|e| e.to_string())?;
        let connection = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
        let paused_or_stopped = get_runtime_control_on_conn(&connection)
            .map(|control| control.is_paused || control.is_stopped)
            .unwrap_or(false);
        let summary = read_funnel_db_summary_on_conn(&connection, paused_or_stopped)
            .map_err(|e| e.to_string())?;
        let states = summary.job_states;
        let outcomes = summary.attempt_outcomes;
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
        let generated = read_cache.cached_dir_entry_count(&output_dir.join("applications"));
        let applied = read_cache.cached_dir_entry_count(&output_dir.join("applied"));
        Ok(json!({
            "verified_autonomous_submissions": summary.verified_autonomous,
            "manual_applied": summary.manual_applied,
            "generated_artifacts": generated + applied,
            "applied_artifacts": applied,
            "unqueued_artifacts": (generated + applied - total).max(0),
            "jobs_tracked": total,
            "runnable_jobs": summary.runnable_jobs,
            "jobs_queued": total,
            "jobs_with_attempt": summary.jobs_with_attempt,
            "current_auth_blocked_jobs": auth_jobs,
            "current_site_changed_jobs": site_jobs,
            "historical_auth_blocked_attempts": auth_attempts,
            "historical_site_changed_attempts": site_attempts,
            "total_attempts": attempts_total,
            "current_permanent_failures": permanent,
            "current_retry_wait_jobs": retries,
            "current_skipped_jobs": skipped,
            "jobs_attempted": summary.jobs_with_attempt,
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
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string()})),
        )
            .into_response(),
    }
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
    let init_db_path = state.db_path.clone();
    let (latest, queue, notification_stats) = tokio::task::spawn_blocking(move || {
        let _ = init_db(init_db_path.as_deref());
        let Ok(conn) = get_connection(init_db_path.as_deref()) else {
            return (0_i64, json!({}), (0_i64, 0_i64));
        };
        let latest: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(id), 0) FROM automation_events;",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let counts = read_job_state_counts_on_conn(&conn).unwrap_or_default();
        let count = |name: &str| counts.get(name).copied().unwrap_or(0);
        let exceptions = [
            "auth_required",
            "mfa_required",
            "captcha_required",
            "unknown_question",
            "site_changed",
            "ambiguous_submission",
        ]
        .iter()
        .map(|s| count(s))
        .sum::<i64>();
        let in_progress = [
            "claimed",
            "navigating",
            "filling",
            "validating",
            "submit_intent",
            "verifying",
        ]
        .iter()
        .map(|s| count(s))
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
        let (_total, unread, max_id) = read_notification_counts_on_conn(&conn).unwrap_or_default();
        (latest, queue, (unread, max_id))
    })
    .await
    .unwrap_or((0, json!({}), (0, 0)));
    let cursor = q.after.or(last_event_id).unwrap_or_else(|| {
        if q.replay.unwrap_or(false) {
            0
        } else {
            latest
        }
    });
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
            let db_for_tick = db_path.clone();
            let rows = tokio::task::spawn_blocking(move || {
                list_events_after(cursor, 50, db_for_tick.as_deref()).unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let mut output = String::new();
            for event in rows {
                let id = event.get("id").and_then(Value::as_i64).unwrap_or(0);
                if id > cursor {
                    let event = encode_event_app_id(event);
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
    let db_path = state.db_path.clone();
    let app_id_clone = app_id.clone();
    let job_id_filter = query.job_id.clone();
    let jobs = tokio::task::spawn_blocking(move || {
        if parse_folder_record_id(&app_id_clone).is_some() {
            return Vec::new();
        }
        let app_id_clone = decode_tracked_id(&app_id_clone).to_string();
        let _ = init_db(db_path.as_deref());
        get_connection(db_path.as_deref())
            .ok()
            .and_then(|conn| {
                let mut statement = conn
                    .prepare("SELECT job_id, app_id, attempt_id, attempt_number, state, step, outcome, last_event_id, worker_id, lease_generation, browser_job_id, submit_intent_at, started_at, completed_at, updated_at FROM automation_job_status WHERE app_id = ?1 AND (?2 IS NULL OR job_id = ?2) ORDER BY updated_at DESC, job_id ASC LIMIT 100;")
                    .ok()?;
                let rows = statement
                    .query_map(rusqlite::params![app_id_clone, job_id_filter], |row| {
                        Ok(json!({
                            "job_id": row.get::<_, String>(0)?,
                            "app_id": encode_tracked_id(&row.get::<_, String>(1)?),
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
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    Json(json!({"app_id": canonical_app_id(&app_id), "jobs": jobs}))
}

async fn api_app_automation_events(
    State(state): State<AppState>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    let db_path = state.db_path.clone();
    let app_id_clone = app_id.clone();
    let events = tokio::task::spawn_blocking(move || {
        if parse_folder_record_id(&app_id_clone).is_some() {
            return Vec::new();
        }
        let app_id_clone = decode_tracked_id(&app_id_clone).to_string();
        list_events(None, Some(&app_id_clone), 50, db_path.as_deref())
            .unwrap_or_default()
            .into_iter()
            .map(encode_event_app_id)
            .collect()
    })
    .await
    .unwrap_or_default();
    Json(json!({
        "app_id": canonical_app_id(&app_id),
        "events": events,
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
    let db_path = state.db_path.clone();
    let Ok(Ok(control)) =
        tokio::task::spawn_blocking(move || get_runtime_control(db_path.as_deref())).await
    else {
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
    let after = query.after.clone();
    let db_path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        init_db(db_path.as_deref()).map_err(|e| e.to_string())?;
        let connection = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
        let items =
            list_notifications_after_on_conn(&connection, after.as_deref(), unread_only, limit)
                .map_err(|e| e.to_string())?;
        let stats = read_notification_counts_on_conn(&connection).unwrap_or_default();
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
                    "app_id": item.app_id.as_deref().map(encode_tracked_id),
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
        Ok(json!({
            "status": "success",
            "notifications": notifications,
            "total": stats.0,
            "unread_count": stats.1,
            "latest_id": stats.2
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string()})),
        )
            .into_response(),
    }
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

async fn api_auth_status() -> Response {
    let runtime_mode = std::env::var("JOB_APPLIER_RUNTIME_MODE").unwrap_or_default();
    let use_socket = runtime_mode.trim().eq_ignore_ascii_case("service")
        || std::env::var_os("RUNTIME_CONTROL_SOCKET").is_some();
    let socket = use_socket.then(configured_control_socket_path);
    api_auth_status_impl(socket.as_deref()).await
}

async fn api_auth_status_impl(control_socket: Option<&Path>) -> Response {
    if let Some(sock) = control_socket {
        let ctrl = send_auth_status_request(sock, CONTROL_IO_TIMEOUT).await;
        let mut resp = if ctrl.ok {
            Json(json!({
                "browser": "chromium",
                "profile_dir": ctrl.profile_dir.unwrap_or_default(),
                "platforms": ctrl.platforms.unwrap_or_default(),
            }))
            .into_response()
        } else {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": ctrl.error.unwrap_or_else(|| "Runtime auth status is unavailable.".to_string()),
                    "retryable": ctrl.retryable.unwrap_or(true),
                    "code": ctrl.code.unwrap_or_else(|| "unavailable".to_string()),
                })),
            )
                .into_response()
        };
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache"),
        );
        return resp;
    }

    let auth = check_auth_status(None);
    let platform = |name: &str, login_url: &str| {
        let configured = auth.platforms.get(name).copied().unwrap_or(false);
        json!({
            "configured": configured,
            "login_url": login_url,
            "status": if configured { "logged_in" } else { "not_logged_in" }
        })
    };
    let mut resp = Json(json!({
        "browser": "chromium",
        "profile_dir": auth.profile_dir,
        "platforms": {
            "linkedin": platform("linkedin", "https://www.linkedin.com/login"),
            "bestjobs": platform("bestjobs", "https://www.bestjobs.eu/login"),
            "ejobs": platform("ejobs", "https://www.ejobs.ro/login"),
            "google": platform("google", "https://accounts.google.com")
        }
    }))
    .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    resp
}

async fn api_auth_login() -> Response {
    browser_login_unavailable()
}

fn parse_logout_platform(body: &Value) -> Result<Option<String>, &'static str> {
    let Some(obj) = body.as_object() else {
        return Err("Request body must be a JSON object");
    };
    for key in obj.keys() {
        if key != "platform" {
            return Err("Unknown field in logout request; only 'platform' is allowed");
        }
    }
    let Some(raw) = obj.get("platform") else {
        return Err("Request body must include 'platform'");
    };
    let Some(text) = raw.as_str() else {
        return Err("'platform' must be a string");
    };
    let normalized = text.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("'platform' must not be empty");
    }
    if normalized == "all" {
        return Ok(None);
    }
    if PLATFORM_COOKIE_DOMAINS
        .iter()
        .any(|(p, _)| *p == normalized)
    {
        return Ok(Some(normalized));
    }
    Err("Unsupported logout platform")
}

async fn api_auth_logout(
    State(state): State<AppState>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let socket = state.control_socket.clone().or_else(|| {
        let runtime_mode = std::env::var("JOB_APPLIER_RUNTIME_MODE").unwrap_or_default();
        let use_socket = runtime_mode.trim().eq_ignore_ascii_case("service")
            || std::env::var_os("RUNTIME_CONTROL_SOCKET").is_some();
        use_socket.then(configured_control_socket_path)
    });
    api_auth_logout_impl(body, socket.as_deref()).await
}

async fn api_auth_logout_impl(
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
    control_socket: Option<&Path>,
) -> Response {
    let Json(val) = match body {
        Ok(json) => json,
        Err(err) => {
            return detail_response(
                StatusCode::BAD_REQUEST,
                format!("Invalid JSON logout request: {err}"),
            );
        }
    };
    let platform = match parse_logout_platform(&val) {
        Ok(p) => p,
        Err(msg) => return detail_response(StatusCode::BAD_REQUEST, msg),
    };
    let target_label = platform.clone().unwrap_or_else(|| "all".to_string());

    // In service mode (or whenever RUNTIME_CONTROL_SOCKET is set), delegate cookie logout
    // exclusively to the runtime service over the private Unix control socket.
    if let Some(sock) = control_socket {
        let ctrl = send_clear_cookies_request(sock, &target_label, CONTROL_IO_TIMEOUT).await;
        let mut resp = if ctrl.ok {
            let cleared = ctrl.cleared_cookies.unwrap_or(0);
            let message = if cleared == 0 {
                format!("No stored cookies found for {target_label}; session is clear.")
            } else {
                format!("Cleared {cleared} stored session cookies for {target_label}.")
            };
            Json(json!({
                "status": "logged_out",
                "platform": ctrl.platform.unwrap_or(target_label),
                "cleared_cookies": cleared,
                "message": message,
                "profile_dir": ctrl.profile_dir.unwrap_or_default(),
                "platforms": ctrl.platforms.unwrap_or_default(),
            }))
            .into_response()
        } else {
            let status = if ctrl.code.as_deref() == Some("bad_request") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (
                status,
                Json(json!({
                    "detail": ctrl.error.unwrap_or_else(|| "Runtime cookie logout failed.".to_string()),
                    "retryable": ctrl.retryable.unwrap_or(true),
                    "code": ctrl.code.unwrap_or_else(|| "unavailable".to_string()),
                })),
            )
                .into_response()
        };
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache"),
        );
        return resp;
    }

    match clear_platform_cookies(platform.as_deref(), None) {
        Ok(cleared_cookies) => {
            let auth = check_auth_status(None);
            let build_platform = |name: &str, login_url: &str| {
                let configured = auth.platforms.get(name).copied().unwrap_or(false);
                json!({
                    "configured": configured,
                    "login_url": login_url,
                    "status": if configured { "logged_in" } else { "not_logged_in" }
                })
            };
            let message = if cleared_cookies == 0 {
                format!("No stored cookies found for {target_label}; session is clear.")
            } else {
                format!("Cleared {cleared_cookies} stored session cookies for {target_label}.")
            };
            let mut resp = Json(json!({
                "status": "logged_out",
                "platform": target_label,
                "cleared_cookies": cleared_cookies,
                "message": message,
                "profile_dir": auth.profile_dir,
                "platforms": {
                    "linkedin": build_platform("linkedin", "https://www.linkedin.com/login"),
                    "bestjobs": build_platform("bestjobs", "https://www.bestjobs.eu/login"),
                    "ejobs": build_platform("ejobs", "https://www.ejobs.ro/login"),
                    "google": build_platform("google", "https://accounts.google.com")
                }
            }))
            .into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache"),
            );
            resp
        }
        Err(CookieClearError::UnsupportedPlatform(name)) => {
            detail_response(StatusCode::BAD_REQUEST, format!("Unsupported logout platform: {name}"))
        }
        Err(CookieClearError::Locked) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "detail": "Browser cookie store is locked by a running browser process; retry after closing it.",
                "retryable": true
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string(), "retryable": true})),
        )
            .into_response(),
    }
}

async fn api_auth_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    identity: Option<axum::Extension<SessionIdentity>>,
) -> Response {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let body = if state.auth.config.cf_access_enabled {
        let (email, expires_at, expires_in) = match identity {
            Some(axum::Extension(id)) => (
                Some(id.email),
                Some(id.expires_at),
                Some(id.expires_at.saturating_sub(now)),
            ),
            None => (None, None, None),
        };
        json!({
            "authenticated": email.is_some(),
            "mode": "cloudflare_access",
            "identity": email,
            "expires_at": expires_at,
            "expires_in": expires_in,
            "sign_out_url": "/cdn-cgi/access/logout",
            "reauth_url": "/"
        })
    } else if has_local_signed_out_cookie(&headers) {
        json!({
            "authenticated": false,
            "mode": "local",
            "identity": null,
            "expires_at": null,
            "expires_in": null,
            "sign_out_url": null,
            "reauth_url": "/"
        })
    } else {
        json!({
            "authenticated": true,
            "mode": "local",
            "identity": "local-operator",
            "expires_at": null,
            "expires_in": null,
            "sign_out_url": null,
            "reauth_url": "/"
        })
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    response
}

async fn api_auth_session_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if state.auth.config.cf_access_enabled {
        return detail_response(StatusCode::NOT_FOUND, "Not Found");
    }
    let secure = is_trusted_https_request(
        &state.auth.config,
        &headers,
        peer.map(|axum::Extension(c)| c.0.ip()),
    );
    let mut response = Json(json!({
        "authenticated": true,
        "mode": "local",
        "identity": "local-operator",
        "expires_at": null,
        "expires_in": null,
        "sign_out_url": null,
        "reauth_url": "/"
    }))
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        clear_local_signed_out_cookie_header(secure),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    response
}

async fn api_auth_session_logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    identity: Option<axum::Extension<SessionIdentity>>,
) -> Response {
    let owner = if state.auth.config.cf_access_enabled {
        identity.map(|axum::Extension(id)| id.email)
    } else {
        Some("operator".to_string())
    };
    let released_takeover = owner
        .as_deref()
        .and_then(|o| release_takeover(Some(o), state.db_path.as_deref()).ok())
        .unwrap_or(false);
    let cf_enabled = state.auth.config.cf_access_enabled;
    let redirect_url = if cf_enabled {
        "/cdn-cgi/access/logout"
    } else {
        "/"
    };
    let mut response = Json(json!({
        "status": "signed_out",
        "mode": if cf_enabled { "cloudflare_access" } else { "local" },
        "redirect_url": redirect_url,
        "released_takeover": released_takeover,
        "cleared_cookies": ["CF_Authorization"]
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, clear_access_cookie_header(cf_enabled));
    if !cf_enabled {
        let secure = is_trusted_https_request(
            &state.auth.config,
            &headers,
            peer.map(|axum::Extension(c)| c.0.ip()),
        );
        response.headers_mut().append(
            header::SET_COOKIE,
            set_local_signed_out_cookie_header(secure),
        );
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    response
}

#[cfg(test)]
mod browser_login_route_tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    #[tokio::test]
    async fn diagnostics_rejects_unsafe_application_folder_components() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diag.db");
        init_db(Some(&db)).unwrap();
        let mut state = AppState::new(Some(db));
        state.output_dir = dir.path().to_path_buf();
        let response =
            api_app_diagnostics(State(state.clone()), AxumPath("../outside".to_string())).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let folder_resp = api_folder_diagnostics(
            State(state.clone()),
            AxumPath(("applications".to_string(), "../outside".to_string())),
        )
        .await;
        assert_eq!(folder_resp.status(), StatusCode::NOT_FOUND);
        let bad_root = api_folder_diagnostics(
            State(state),
            AxumPath(("other".to_string(), "valid-app".to_string())),
        )
        .await;
        assert_eq!(bad_root.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn diagnostics_returns_404_for_missing_or_symlinked_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diag.db");
        init_db(Some(&db)).unwrap();
        let mut state = AppState::new(Some(db.clone()));
        state.output_dir = dir.path().to_path_buf();
        let apps_dir = dir.path().join("applications");
        fs::create_dir_all(&apps_dir).unwrap();

        let missing =
            api_app_diagnostics(State(state.clone()), AxumPath("missing-app".to_string())).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let app_dir = apps_dir.join("valid-app");
        fs::create_dir_all(&app_dir).unwrap();
        let job_url = "https://example.test/jobs/valid-app";
        fs::write(app_dir.join("APPLY_HERE.txt"), job_url).unwrap();
        get_connection(Some(&db))
            .unwrap()
            .execute(
                "INSERT INTO applications (id, company, title, job_url, platform, status, submission_type, folder_name, created_at, updated_at) VALUES ('valid-app','Acme','Eng',?,'generic','pending','manual','valid-app','1','1')",
                [job_url],
            )
            .unwrap();

        let secret = dir.path().join("secret.json");
        fs::write(&secret, r#"{"secret": true}"#).unwrap();
        std::os::unix::fs::symlink(&secret, app_dir.join("diagnostics.json")).unwrap();

        let symlinked =
            api_app_diagnostics(State(state.clone()), AxumPath("valid-app".to_string())).await;
        assert_eq!(symlinked.status(), StatusCode::NOT_FOUND);

        fs::remove_file(app_dir.join("diagnostics.json")).unwrap();
        let empty =
            api_app_diagnostics(State(state.clone()), AxumPath("valid-app".to_string())).await;
        assert_eq!(empty.status(), StatusCode::OK);

        fs::write(app_dir.join("diagnostics.json"), r#"{"step": "ok"}"#).unwrap();
        let ok = api_app_diagnostics(State(state), AxumPath("valid-app".to_string())).await;
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn api_auth_logout_rejects_bad_inputs_instead_of_clearing_all() {
        let cases = [
            (r#"{"platfrom":"linkedin"}"#, "application/json"),
            (r#"{"platform":123}"#, "application/json"),
            (r#"{"platform":""}"#, "application/json"),
            (r#"{}"#, "application/json"),
            (
                r#"{"platform":"linkedin","extra":true}"#,
                "application/json",
            ),
            (r#"{"platform":"linkedin"}"#, "text/plain"),
        ];
        for (raw_body, content_type) in cases {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("logout_bad.db");
            init_db(Some(&db)).unwrap();
            let app = build_router(AppState::new(Some(db)));
            let resp = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/auth/logout")
                        .header("host", "localhost:8000")
                        .header("content-type", content_type)
                        .body(Body::from(raw_body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "case {raw_body} ({content_type}) must return 400"
            );
        }
    }

    #[tokio::test]
    async fn api_auth_session_logout_with_cf_enabled_returns_cf_redirect_and_secure_cookie() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cf_sess_logout.db");
        init_db(Some(&db)).unwrap();
        let mut state = AppState::new(Some(db));
        state.auth = EdgeAuthState {
            config: Arc::new(crate::edge_auth::EdgeAuthConfig {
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
            jwks: crate::edge_auth::JwksCache::new(),
        };
        let identity = Some(axum::Extension(SessionIdentity {
            email: "op@example.test".into(),
            expires_at: 9_999_999_999,
        }));
        let resp = api_auth_session_logout(State(state), HeaderMap::new(), None, identity).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("CF_Authorization=;"));
        assert!(set_cookie.contains("Secure"));
        let body = axum::body::to_bytes(resp.into_body(), 2048).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["mode"], "cloudflare_access");
        assert_eq!(payload["redirect_url"], "/cdn-cgi/access/logout");
    }

    #[tokio::test]
    async fn api_auth_status_delegates_in_service_mode_and_fails_closed_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.sock");
        let resp = api_auth_status_impl(Some(&missing)).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        use job_applier_automation::control_socket::{bind_control_socket, serve_control_socket};
        let runtime_profile = dir.path().join("runtime_profile");
        fs::create_dir_all(runtime_profile.join("Default")).unwrap();
        let conn = rusqlite::Connection::open(runtime_profile.join("Default/Cookies")).unwrap();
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
        drop(conn);

        let sock = dir.path().join("viewer/control.sock");
        let listener = bind_control_socket(&sock).unwrap();
        let server = tokio::spawn(serve_control_socket(
            listener,
            runtime_profile,
            None,
            true,
            CONTROL_IO_TIMEOUT,
        ));
        let resp = api_auth_status_impl(Some(&sock)).await;
        server.abort();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["platforms"]["linkedin"]["status"], "logged_in");
        assert_eq!(payload["platforms"]["bestjobs"]["status"], "not_logged_in");
    }

    #[tokio::test]
    async fn api_auth_logout_fails_closed_in_service_mode_when_runtime_absent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-control.sock");
        let resp =
            api_auth_logout_impl(Ok(Json(json!({"platform": "linkedin"}))), Some(&missing)).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), 2048).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("Runtime control socket"), "got {text}");
    }

    #[tokio::test]
    async fn api_auth_logout_delegates_through_control_socket_between_separate_profiles() {
        use job_applier_automation::control_socket::{bind_control_socket, serve_control_socket};
        let dir = tempfile::tempdir().unwrap();
        let runtime_profile = dir.path().join("runtime_profile");
        let runtime_default = runtime_profile.join("Default");
        fs::create_dir_all(&runtime_default).unwrap();
        let conn = rusqlite::Connection::open(runtime_default.join("Cookies")).unwrap();
        conn.execute(
            "CREATE TABLE cookies (host_key TEXT NOT NULL, name TEXT NOT NULL);",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cookies (host_key, name) VALUES ('.linkedin.com', 'li_at'), ('.bestjobs.eu', 'bj');",
            [],
        )
        .unwrap();
        drop(conn);

        let db_path = dir.path().join("web_ctrl.db");
        init_db(Some(&db_path)).unwrap();
        let sock = dir.path().join("viewer/control.sock");
        let listener = bind_control_socket(&sock).unwrap();
        let server = tokio::spawn(serve_control_socket(
            listener,
            runtime_profile.clone(),
            Some(db_path.clone()),
            true,
            CONTROL_IO_TIMEOUT,
        ));

        let resp =
            api_auth_logout_impl(Ok(Json(json!({"platform": "linkedin"}))), Some(&sock)).await;
        server.abort();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["cleared_cookies"], 1);
        assert_eq!(payload["platforms"]["linkedin"]["status"], "not_logged_in");
        assert_eq!(payload["platforms"]["bestjobs"]["status"], "logged_in");
        assert_eq!(
            check_auth_status(Some(&runtime_profile))
                .platforms
                .get("linkedin"),
            Some(&false)
        );
    }

    #[test]
    fn only_web_and_runtime_mount_shared_viewer_volume_in_compose() {
        let compose = include_str!("../../../compose.yaml");
        let mut current = "";
        let mut mounts = Vec::new();
        for line in compose.lines() {
            if let Some(svc) = line.strip_prefix("  ").and_then(|l| l.strip_suffix(':')) {
                if !svc.starts_with(' ') && !svc.is_empty() {
                    current = svc;
                }
            }
            if line.contains("job-applier-viewer:/run/job-applier-viewer") {
                mounts.push(current.to_string());
            }
        }
        mounts.sort();
        assert_eq!(mounts, vec!["runtime", "web"]);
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
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn api_tracker(
    State(state): State<AppState>,
    Query(q): Query<TrackerQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(150).clamp(1, 500);
    let offset = q.offset.unwrap_or(0);
    let status = q.status.clone();
    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let read_cache = state.read_cache.clone();

    let (body, version) = tokio::task::spawn_blocking(move || {
        let _ = init_db(db_path.as_deref());
        let Ok(conn) = get_connection(db_path.as_deref()) else {
            return (json!({"records": [], "total": 0, "stats": {}}), None);
        };
        // Never refresh here: stale rows are compared exactly until the refresh is done.
        if canonical_urls_are_stale_on_conn(&conn).unwrap_or(false) {
            let (cache, db_path) = (read_cache.clone(), db_path.clone());
            tokio::task::spawn_blocking(move || cache.refresh_urls(db_path.as_deref(), false));
        }
        let status = status.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let applied_only = status.is_some_and(|s| s.eq_ignore_ascii_case("applied"));

        // Every database read of this response uses this one snapshot and one scan.
        let read = || -> Result<_, job_applier_core::db::DbError> {
            let snapshot = conn.unchecked_transaction()?;
            let page = query_tracker_page_on_conn(&snapshot, status, limit, offset)?;
            let include_unowned = status.is_none() || applied_only;
            let (folders, resolved_rows) = read_cache.resolve_tracker_snapshot(
                &output_dir,
                &snapshot,
                page.apps_version,
                &page.apps,
                include_unowned,
            )?;
            Ok((page, folders, resolved_rows))
        };
        let Ok((page, folders, resolved_rows)) = read() else {
            return (json!({"records": [], "total": 0, "stats": {}}), None);
        };

        let folder_only = &folders.records;
        let total = page.total_db + folder_only.len();
        let mut records: Vec<Value> = page
            .apps
            .iter()
            .map(|app| {
                let folder_name = resolved_rows
                    .get(&app.id)
                    .map(ResolvedRowPackages::tracker_folder_name)
                    .unwrap_or("");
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
                    "folder_name": folder_name,
                    "id": encode_tracked_id(&app.id),
                    "failed": page.failed_ids.contains(&app.id),
                    "state_revision": page.revisions.get(&app.id).copied()
                })
            })
            .collect();

        // Append folder-only applied records if the requested page extends past DB rows.
        if records.len() < limit && !folder_only.is_empty() {
            let folder_offset = offset.saturating_sub(page.total_db);
            let remaining = limit - records.len();
            records.extend(
                folder_only
                    .iter()
                    .skip(folder_offset)
                    .take(remaining)
                    .cloned(),
            );
        }

        let version = format!("{}:{}", page.apps_version, folders.records_fingerprint);
        (
            json!({"records": records, "total": total, "stats": page.stats}),
            Some(version),
        )
    })
    .await
    .unwrap_or_else(|_| (json!({"records": [], "total": 0, "stats": {}}), None));

    let mut resp = Json(body).into_response();
    if let Some(version) = version {
        if let Ok(val) = HeaderValue::from_str(&version) {
            resp.headers_mut()
                .insert(HeaderName::from_static("x-dataset-version"), val);
        }
    }
    resp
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
    let app_id = match optional_tracked_id(body.get("app_id")) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    };
    let job_url = text("job_url").to_string();
    let status = text("status").to_string();
    if status.is_empty() || (app_id.is_none() && job_url.is_empty()) {
        return detail_response(StatusCode::BAD_REQUEST, "Must provide job_url and status");
    }
    let notes = Some(text("notes").to_string()).filter(|notes| !notes.is_empty());
    let db_path = state.db_path.clone();
    let status_for_db = status.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        #[cfg(test)]
        if let Some(id) = &app_id {
            pause_on_app_gate(&BEFORE_TRACKER_COMMIT_GATES, id);
        }
        let internal = |msg: String| (StatusCode::INTERNAL_SERVER_ERROR, msg);
        let db = db_path.as_deref();
        init_db(db).map_err(|e| internal(e.to_string()))?;
        let mut conn = get_connection(db).map_err(|e| internal(e.to_string()))?;
        with_immediate_write_tx(
            &mut conn,
            |tx| {
                let target_id = match app_id {
                    Some(id) => id,
                    None => {
                        let canonical = canonicalize_url(&job_url);
                        if canonical.is_empty() {
                            return Err((
                                StatusCode::BAD_REQUEST,
                                "Must provide job_url and status".into(),
                            ));
                        }
                        let urls = HashSet::from([canonical.clone()]);
                        let by_url = claims_by_url_on_conn(tx, &urls)
                            .map_err(|e| internal(e.to_string()))?;
                        let matches = by_url
                            .get(&canonical)
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        match matches {
                            [] => {
                                return Err((
                                    StatusCode::NOT_FOUND,
                                    "No tracked application matches that job".into(),
                                ));
                            }
                            [only] => only.app_id.clone(),
                            _ => {
                                return Err((
                                    StatusCode::CONFLICT,
                                    "Job URL matches multiple tracked applications; provide app_id"
                                        .into(),
                                ));
                            }
                        }
                    }
                };
                let now = now_local_str();
                let changed = tx
                    .execute(
                        "UPDATE applications
                         SET status = ?1,
                             notes = COALESCE(?2, notes),
                             updated_at = ?3
                         WHERE id = ?4;",
                        rusqlite::params![&status_for_db, notes.as_deref(), &now, &target_id],
                    )
                    .map_err(|e| internal(e.to_string()))?;
                if changed == 0 {
                    return Err((
                        StatusCode::NOT_FOUND,
                        "No tracked application matches that job".into(),
                    ));
                }
                Ok(())
            },
            || Ok(()),
            internal,
        )?;
        let _ = sync_tracker_csv(db, None);
        Ok(())
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    .and_then(|res| res);
    if let Err((code, detail)) = outcome {
        return detail_response(code, detail);
    }
    Json(json!({
        "status": "success",
        "updated": true,
        "message": format!("Updated 1 application(s) to {status}")
    }))
    .into_response()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectedPackage {
    /// Exact folder in `output/applied/<name>` selected for moving to `output/applications/`.
    Applied(String),
    /// Exact folder in `output/applications/<name>` already owned by this row.
    Queued(String),
    /// Batch-resolved: no package folder exists for this non-applied row.
    None,
}

#[derive(Debug, Default)]
struct RequeueTarget {
    app_id: String,
    job_url: String,
    folder_name: String,
    /// Set by `requeue_all` snapshots or callers so concurrent status changes return 409.
    expected_status: Option<String>,
    /// Per-application revision checked under write lock so concurrent actions return 409.
    expected_revision: Option<i64>,
    /// Pre-selected package location carried into the write-locked move.
    selected_package: Option<SelectedPackage>,
}

impl RequeueTarget {
    fn from_value(value: &Value) -> Result<Option<Self>, Response> {
        let target = Self {
            app_id: optional_tracked_id(value.get("app_id"))?.unwrap_or_default(),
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
            expected_status: value
                .get("expected_status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            expected_revision: value.get("expected_revision").and_then(Value::as_i64),
            selected_package: None,
        };
        if target.app_id.is_empty() && target.job_url.is_empty() && target.folder_name.is_empty() {
            Ok(None)
        } else {
            Ok(Some(target))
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

#[derive(Debug)]
enum RequeueError {
    Conflict(String),
    Internal(String),
}

impl RequeueError {
    fn message(&self) -> &str {
        match self {
            Self::Conflict(msg) | Self::Internal(msg) => msg,
        }
    }
}

/// What a requeue request names: a database row (plus optional exact selected folder),
/// or a standalone unowned applied package.
enum RequeueSource {
    Application(Box<ApplicationRecord>, Option<SelectedPackage>),
    Folder(Package),
}

fn resolve_requeue_target_on_tx(
    tx: &rusqlite::Connection,
    target: &RequeueTarget,
    applied_dir: &Path,
    apps_dir: &Path,
) -> Result<Option<RequeueSource>, RequeueError> {
    let app_by_id = if !target.app_id.is_empty() {
        let found = get_application_on_conn(tx, &target.app_id)
            .map_err(|e| RequeueError::Internal(e.to_string()))?;
        let Some(app) = found else {
            return Ok(None);
        };
        Some(app)
    } else {
        None
    };

    let target_canon = canonicalize_url(&target.job_url);
    let matched_app = if let Some(app) = app_by_id {
        if !target.job_url.is_empty() && canonicalize_url(&app.job_url) != target_canon {
            return Err(RequeueError::Conflict(
                "Requested app_id and job_url belong to different jobs".into(),
            ));
        }
        Some(app)
    } else if target.job_url.is_empty() {
        None
    } else {
        match match_url_on_conn(tx, &target.job_url)
            .map_err(|e| RequeueError::Internal(e.to_string()))?
        {
            UrlMatch::Unique(id) => get_application_on_conn(tx, &id)
                .map_err(|e| RequeueError::Internal(e.to_string()))?,
            UrlMatch::Ambiguous => {
                return Err(RequeueError::Conflict(
                    "Job URL matches multiple applications (canonical URL tie)".into(),
                ));
            }
            UrlMatch::None => None,
        }
    };

    if !target.folder_name.is_empty() {
        let applied_pkg = Package::read(applied_dir, &target.folder_name);
        let queued_pkg = Package::read(apps_dir, &target.folder_name);
        let mut to_check = Vec::new();
        if let Some(pkg) = &applied_pkg {
            to_check.push(pkg.clone());
        }
        if let Some(pkg) = &queued_pkg {
            to_check.push(pkg.clone());
        }
        let ownerships = resolve_packages_on_conn(tx, &to_check)
            .map_err(|e| RequeueError::Internal(e.to_string()))?;
        let mut iter = ownerships.into_iter();
        let applied_own = applied_pkg.as_ref().and_then(|_| iter.next());
        let queued_own = queued_pkg.as_ref().and_then(|_| iter.next());

        if let Some(app) = matched_app {
            if let Some(own) = &applied_own {
                if own.is_owned_by(&app.id) {
                    return Ok(Some(RequeueSource::Application(
                        Box::new(app),
                        Some(SelectedPackage::Applied(target.folder_name.clone())),
                    )));
                }
            }
            if let Some(own) = &queued_own {
                if own.is_owned_by(&app.id) {
                    // A verified queued package succeeds even if another job owns an applied
                    // folder with the same name, while a markerless/broken/tied applied
                    // folder at that name still fails closed.
                    if let Some(bad_applied) = &applied_own {
                        if !matches!(bad_applied, PackageOwnership::Owned(_)) {
                            return Err(RequeueError::Conflict(
                                bad_applied.reason(&target.folder_name),
                            ));
                        }
                    }
                    return Ok(Some(RequeueSource::Application(
                        Box::new(app),
                        Some(SelectedPackage::Queued(target.folder_name.clone())),
                    )));
                }
            }
            if let Some(own) = applied_own {
                return Err(RequeueError::Conflict(own.reason(&target.folder_name)));
            }
            if let Some(own) = queued_own {
                return Err(RequeueError::Conflict(own.reason(&target.folder_name)));
            }
            // The user selected a specific folder that does not exist in either location:
            // never silently fall back to moving another folder.
            return Err(RequeueError::Conflict(format!(
                "Selected application package {} is missing or was moved",
                target.folder_name
            )));
        }

        if let (Some(pkg), Some(own)) = (applied_pkg, applied_own) {
            return match own {
                PackageOwnership::Owned(owner_id) => {
                    if !target.job_url.is_empty() {
                        Err(RequeueError::Conflict(format!(
                            "Requested folder {} belongs to another job",
                            target.folder_name
                        )))
                    } else {
                        Ok(get_application_on_conn(tx, &owner_id)
                            .map_err(|e| RequeueError::Internal(e.to_string()))?
                            .map(|app| {
                                RequeueSource::Application(
                                    Box::new(app),
                                    Some(SelectedPackage::Applied(target.folder_name.clone())),
                                )
                            }))
                    }
                }
                PackageOwnership::Unowned => {
                    if !target_canon.is_empty() && pkg.canonical_url() != target_canon {
                        Err(RequeueError::Conflict(format!(
                            "Requested job URL does not match folder {}",
                            target.folder_name
                        )))
                    } else {
                        Ok(Some(RequeueSource::Folder(pkg)))
                    }
                }
                other => Err(RequeueError::Conflict(other.reason(&target.folder_name))),
            };
        }
        if let Some(own) = queued_own {
            return match own {
                PackageOwnership::Owned(owner_id) => {
                    if !target.job_url.is_empty() {
                        Err(RequeueError::Conflict(format!(
                            "Requested folder {} belongs to another job",
                            target.folder_name
                        )))
                    } else {
                        Ok(get_application_on_conn(tx, &owner_id)
                            .map_err(|e| RequeueError::Internal(e.to_string()))?
                            .map(|app| {
                                RequeueSource::Application(
                                    Box::new(app),
                                    Some(SelectedPackage::Queued(target.folder_name.clone())),
                                )
                            }))
                    }
                }
                PackageOwnership::Unowned => Ok(None),
                other => Err(RequeueError::Conflict(other.reason(&target.folder_name))),
            };
        }
        return Err(RequeueError::Conflict(format!(
            "Selected application package {} is missing or was moved",
            target.folder_name
        )));
    }

    if let Some(app) = matched_app {
        return Ok(Some(RequeueSource::Application(
            Box::new(app),
            target.selected_package.clone(),
        )));
    }

    if !target_canon.is_empty() {
        let snapshot = resolve_snapshot_on_conn(
            tx,
            &[],
            applied_dir,
            apps_dir,
            Some(folder_names(applied_dir)),
            |name| Package::read(applied_dir, name),
            None,
        )
        .map_err(|e| RequeueError::Internal(e.to_string()))?;
        if let Some(pkg) = snapshot
            .unowned_applied
            .into_iter()
            .find(|pkg| pkg.canonical_url() == target_canon)
        {
            return Ok(Some(RequeueSource::Folder(pkg)));
        }
    }
    Ok(None)
}

fn move_applied_folder_to_applications(
    output_dir: &Path,
    found_applied_folder: &Path,
    apps_dir: &Path,
    move_nonce: i64,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let folder_name = found_applied_folder
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid applied folder name".to_string())?;
    fs::create_dir_all(apps_dir)
        .map_err(|e| format!("Failed to create applications directory: {e}"))?;
    let target_dir = safe_artifact_folder(apps_dir, folder_name)
        .map_err(|e| format!("Unsafe target folder: {e}"))?;
    // Pre-plan the aside path and persist the move journal before any rename.
    let replaced = if target_dir.exists() {
        Some(apps_dir.join(format!(".replaced-{}", uuid::Uuid::new_v4())))
    } else {
        None
    };
    let journal = PackageMoveJournal {
        move_nonce,
        from: found_applied_folder.to_path_buf(),
        to: target_dir.clone(),
        aside: replaced.clone(),
    };
    write_move_journal(output_dir, &journal)?;
    #[cfg(test)]
    if take_move_fault(MoveFault::JournalWrite) {
        return Err("simulated crash after journal write".into());
    }
    if let Some(aside) = &replaced {
        if let Err(error) = fs::rename(&target_dir, aside) {
            remove_move_journal(output_dir);
            return Err(format!(
                "Failed to set aside existing queue folder: {error}"
            ));
        }
        #[cfg(test)]
        if take_move_fault(MoveFault::AsideRename) {
            return Err("simulated crash after aside rename".into());
        }
    }
    if let Err(error) = fs::rename(found_applied_folder, &target_dir) {
        if let Some(aside) = &replaced {
            if let Err(restore_error) = fs::rename(aside, &target_dir) {
                return Err(format!(
                    "Failed to move folder back to queue: {error}; also failed to restore existing queue folder: {restore_error}"
                ));
            }
        }
        remove_move_journal(output_dir);
        return Err(format!("Failed to move folder back to queue: {error}"));
    }
    #[cfg(test)]
    if take_move_fault(MoveFault::MoveRename) {
        return Err("simulated crash after move rename".into());
    }
    Ok((target_dir, replaced))
}

fn restore_moved_folder(
    moved_record: Option<(PathBuf, PathBuf, Option<PathBuf>)>,
) -> Result<(), String> {
    let Some((src_folder, dest_dir, replaced)) = moved_record else {
        return Ok(());
    };
    #[cfg(test)]
    if take_move_fault(MoveFault::RestoreFail) {
        return Err("simulated restore failure".into());
    }
    if let Err(error) = fs::rename(&dest_dir, &src_folder) {
        return Err(format!(
            "Failed to restore moved folder {} -> {}: {error}",
            dest_dir.display(),
            src_folder.display()
        ));
    }
    if let Some(aside) = replaced {
        if let Err(error) = fs::rename(&aside, &dest_dir) {
            return Err(format!(
                "Failed to restore displaced queue folder {} -> {}: {error}",
                aside.display(),
                dest_dir.display()
            ));
        }
    }
    Ok(())
}

fn requeue_single_item(
    output_dir: &Path,
    conn: &mut rusqlite::Connection,
    target: &RequeueTarget,
    seen_app_ids: &mut HashSet<String>,
    eligibility: RequeueEligibility<'_>,
    require_revision: bool,
) -> Result<Option<RequeuedItem>, RequeueError> {
    let applied_dir = output_dir.join("applied");
    let apps_dir = output_dir.join("applications");
    let moved_record: std::cell::RefCell<Option<(PathBuf, PathBuf, Option<PathBuf>)>> =
        std::cell::RefCell::new(None);
    let journal_written = std::cell::Cell::new(false);
    let _move_lock = lock_package_moves(output_dir).map_err(RequeueError::Internal)?;

    let outcome = with_immediate_write_tx(
        conn,
        |tx| -> Result<Option<RequeuedItem>, RequeueError> {
            recover_move_journal_on_conn(tx, output_dir).map_err(RequeueError::Internal)?;
            let Some(source) = resolve_requeue_target_on_tx(tx, target, &applied_dir, &apps_dir)?
            else {
                return Ok(None);
            };
            let now = job_applier_core::utils::now_local_str();
            let (updated_app, is_existing, folder_to_move) = match source {
                RequeueSource::Application(app, selected_package) => {
                    let mut app = *app;
                    if seen_app_ids.contains(&app.id) || !eligibility.matches(&app.status) {
                        return Ok(None);
                    }
                    if require_revision || target.expected_revision.is_some() {
                        verify_expected_revision(tx, &app.id, target.expected_revision)
                            .map_err(RequeueError::Internal)?
                            .map_err(RequeueError::Conflict)?;
                    }
                    if let Some(expected) = &target.expected_status {
                        if !app.status.eq_ignore_ascii_case(expected) {
                            return Err(RequeueError::Conflict(format!(
                                "Application {} status changed concurrently",
                                app.id
                            )));
                        }
                    }
                    let verify_move_target = |pkg: Package, app: &mut ApplicationRecord| {
                        // Before moving over an existing queue folder, prove the queue folder
                        // is also owned by this same application.
                        if let Some(existing_queued) = Package::read(&apps_dir, &pkg.name) {
                            let own = resolve_packages_on_conn(
                                tx,
                                std::slice::from_ref(&existing_queued),
                            )
                            .map_err(|e| RequeueError::Internal(e.to_string()))?
                            .remove(0);
                            if !own.is_owned_by(&app.id) {
                                return Err(RequeueError::Conflict(format!(
                                    "Queue folder {}: {}",
                                    pkg.name,
                                    own.reason(&pkg.name)
                                )));
                            }
                        }
                        app.folder_name = pkg.name.clone();
                        app.has_artifacts = true;
                        Ok(Some(pkg))
                    };
                    let folder_to_move = match selected_package {
                        Some(SelectedPackage::Applied(name)) => {
                            let Some(pkg) = Package::read(&applied_dir, &name) else {
                                return Err(RequeueError::Conflict(format!(
                                    "Selected application package {name} is missing or was moved"
                                )));
                            };
                            let own = resolve_packages_on_conn(tx, std::slice::from_ref(&pkg))
                                .map_err(|e| RequeueError::Internal(e.to_string()))?
                                .remove(0);
                            if !own.is_owned_by(&app.id) {
                                return Err(RequeueError::Conflict(own.reason(&name)));
                            }
                            verify_move_target(pkg, &mut app)?
                        }
                        Some(SelectedPackage::Queued(name)) => {
                            let Some(pkg) = Package::read(&apps_dir, &name) else {
                                return Err(RequeueError::Conflict(format!(
                                    "Selected queued package {name} is missing or was moved"
                                )));
                            };
                            let own = resolve_packages_on_conn(tx, std::slice::from_ref(&pkg))
                                .map_err(|e| RequeueError::Internal(e.to_string()))?
                                .remove(0);
                            if !own.is_owned_by(&app.id) {
                                return Err(RequeueError::Conflict(own.reason(&name)));
                            }
                            app.folder_name = pkg.name;
                            None
                        }
                        Some(SelectedPackage::None) => {
                            if app.status.eq_ignore_ascii_case("applied") {
                                return Err(RequeueError::Conflict(format!(
                                    "Application package {} is missing or has no valid APPLY_HERE.txt link. Open the folder, add APPLY_HERE.txt with the job URL, and try again.",
                                    row_package_name(&app)
                                )));
                            }
                            let named = row_package_name(&app);
                            let mut check = Vec::new();
                            if let Some(p) = Package::read(&applied_dir, named) {
                                check.push((true, p));
                            }
                            if let Some(p) = Package::read(&apps_dir, named) {
                                check.push((false, p));
                            }
                            if !check.is_empty() {
                                let pkgs: Vec<Package> =
                                    check.iter().map(|(_, p)| p.clone()).collect();
                                let owns = resolve_packages_on_conn(tx, &pkgs)
                                    .map_err(|e| RequeueError::Internal(e.to_string()))?;
                                for ((is_applied, pkg), own) in check.into_iter().zip(owns) {
                                    if is_applied && own.is_owned_by(&app.id) {
                                        return Err(RequeueError::Conflict(format!(
                                            "Application package {} appeared in applied/ concurrently",
                                            pkg.name
                                        )));
                                    }
                                    if !own.is_owned_by(&app.id)
                                        && !matches!(own, PackageOwnership::Owned(_))
                                    {
                                        return Err(RequeueError::Conflict(own.reason(&pkg.name)));
                                    }
                                }
                            }
                            None
                        }
                        None => {
                            let snapshot = resolve_snapshot_on_conn(
                                tx,
                                std::slice::from_ref(&app),
                                &applied_dir,
                                &apps_dir,
                                None,
                                |_| None,
                                None,
                            )
                            .map_err(|e| RequeueError::Internal(e.to_string()))?;
                            let resolved = snapshot.row(&app.id).cloned().unwrap_or_default();
                            if let Some(pkg) = resolved.applied {
                                verify_move_target(pkg, &mut app)?
                            } else if let Some(queued) = resolved.queued {
                                // A verified queued package succeeds even if another job owns an
                                // applied folder with the same name; a markerless/broken/tied
                                // applied folder at the row's name still fails closed.
                                if let Some((name, ownership)) = resolved.named_applied_issue {
                                    if !matches!(ownership, PackageOwnership::Owned(_)) {
                                        return Err(RequeueError::Conflict(
                                            ownership.reason(&name),
                                        ));
                                    }
                                }
                                app.folder_name = queued.name;
                                None
                            } else if let Some((name, ownership)) = resolved.named_applied_issue {
                                return Err(RequeueError::Conflict(ownership.reason(&name)));
                            } else if let Some((name, ownership)) = resolved.named_queued_issue {
                                return Err(RequeueError::Conflict(ownership.reason(&name)));
                            } else if app.status.eq_ignore_ascii_case("applied") {
                                return Err(RequeueError::Conflict(format!(
                                    "Application package {} is missing or has no valid APPLY_HERE.txt link. Open the folder, add APPLY_HERE.txt with the job URL, and try again.",
                                    row_package_name(&app)
                                )));
                            } else {
                                None
                            }
                        }
                    };
                    app.status = "pending".to_string();
                    if app.platform.trim().is_empty() && !app.job_url.trim().is_empty() {
                        app.platform = detect_platform_from_url(app.job_url.trim());
                    }
                    app.updated_at = now;
                    (app, true, folder_to_move)
                }
                RequeueSource::Folder(package) => {
                    // Never overwrite an existing queue folder for a newly adopted package.
                    if apps_dir.join(&package.name).exists() {
                        return Err(RequeueError::Conflict(format!(
                            "Queue folder {} already exists and cannot be overwritten",
                            package.name
                        )));
                    }
                    let info = parse_app_folder_info(&package.path);
                    let final_job_url = package.job_url().to_string();
                    let taken = get_application_on_conn(tx, &package.name)
                        .map_err(|e| RequeueError::Internal(e.to_string()))?;
                    let id = if taken.is_some() {
                        format!("{}-{}", package.name, uuid::Uuid::new_v4().simple())
                    } else {
                        package.name.clone()
                    };
                    let folder_name = package.name.clone();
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
                    let app = ApplicationRecord {
                        id,
                        company: info.company,
                        title: info.title,
                        job_url: final_job_url,
                        platform,
                        status: "pending".to_string(),
                        submission_type: "manual".to_string(),
                        folder_name,
                        cv_filename,
                        has_cover_letter: info.has_cover_letter == "Yes",
                        proof_screenshot: String::new(),
                        notes: String::new(),
                        has_artifacts: true,
                        created_at: now.clone(),
                        updated_at: now,
                    };
                    (app, false, Some(package))
                }
            };

            let move_nonce = folder_to_move.as_ref().map(|_| new_move_nonce());
            if let (Some(pkg), Some(nonce)) = (folder_to_move, move_nonce) {
                journal_written.set(true);
                let (dest_dir, replaced) =
                    move_applied_folder_to_applications(output_dir, &pkg.path, &apps_dir, nonce)
                        .map_err(RequeueError::Internal)?;
                *moved_record.borrow_mut() = Some((pkg.path, dest_dir, replaced));
            }

            let restore_and_cleanup = || -> Result<(), String> {
                restore_moved_folder(moved_record.borrow_mut().take())?;
                if journal_written.get() {
                    remove_move_journal(output_dir);
                    journal_written.set(false);
                }
                Ok(())
            };
            let job_id =
                match requeue_application_on_tx(tx, &updated_app, is_existing, eligibility, 5) {
                    Ok(job_id) => job_id,
                    Err(error) => {
                        let _ = restore_and_cleanup();
                        return Err(RequeueError::Internal(error));
                    }
                };
            let Some(job_id) = job_id else {
                restore_and_cleanup().map_err(RequeueError::Internal)?;
                return Ok(None);
            };
            if let Some(nonce) = move_nonce {
                if let Err(error) = record_move_commit_nonce(tx, nonce) {
                    let _ = restore_and_cleanup();
                    return Err(RequeueError::Internal(error.to_string()));
                }
            }

            let folder_name = row_package_name(&updated_app).to_string();
            Ok(Some(RequeuedItem {
                app_id: updated_app.id,
                job_id,
                job_url: updated_app.job_url,
                folder_name,
            }))
        },
        || {
            restore_moved_folder(moved_record.borrow_mut().take())?;
            if journal_written.get() {
                remove_move_journal(output_dir);
                journal_written.set(false);
            }
            Ok(())
        },
        RequeueError::Internal,
    )?;

    #[cfg(test)]
    if journal_written.get() && take_move_fault(MoveFault::CommitBeforeCleanup) {
        return Err(RequeueError::Internal(
            "simulated crash after commit before cleanup".into(),
        ));
    }
    #[cfg(test)]
    if journal_written.get() {
        pause_before_journal_cleanup();
    }
    let aside_cleaned = match moved_record.into_inner() {
        Some((_, _, Some(aside))) => fs::remove_dir_all(aside).is_ok(),
        _ => true,
    };
    if aside_cleaned && journal_written.get() {
        remove_move_journal(output_dir);
    }
    if let Some(item) = &outcome {
        seen_app_ids.insert(item.app_id.clone());
    }
    Ok(outcome)
}

async fn api_tracker_requeue(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let target = match RequeueTarget::from_value(&body) {
        Ok(Some(target)) => target,
        Err(response) => return response,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "detail": "Must provide job_url, folder_name, or app_id",
                    "error": "Must provide job_url, folder_name, or app_id"
                })),
            )
                .into_response()
        }
    };
    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let result = tokio::task::spawn_blocking(move || {
        init_db(db_path.as_deref()).map_err(|e| RequeueError::Internal(e.to_string()))?;
        let mut conn = get_connection(db_path.as_deref())
            .map_err(|e| RequeueError::Internal(e.to_string()))?;
        let mut seen = HashSet::new();
        let outcome = requeue_single_item(
            &output_dir,
            &mut conn,
            &target,
            &mut seen,
            RequeueEligibility::default(),
            true,
        )?;
        if outcome.is_some() {
            let _ = sync_tracker_csv(db_path.as_deref(), None);
        }
        Ok(outcome)
    })
    .await
    .unwrap_or_else(|e| Err(RequeueError::Internal(e.to_string())));

    match result {
        Ok(Some(item)) => {
            state.read_cache.dir_packages.clear();
            let label = if !item.app_id.is_empty() {
                item.app_id.as_str()
            } else {
                item.job_url.as_str()
            };
            Json(json!({
                "status": "success",
                "requeued": true,
                "count": 1,
                "app_id": encode_tracked_id(&item.app_id),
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
        Err(RequeueError::Conflict(detail)) => (
            StatusCode::CONFLICT,
            Json(json!({"detail": detail, "error": detail, "requeued": false})),
        )
            .into_response(),
        Err(RequeueError::Internal(detail)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": detail, "error": detail, "requeued": false})),
        )
            .into_response(),
    }
}

async fn api_tracker_batch_requeue(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let requeue_all = body
        .get("requeue_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status_filter = body
        .get("status_filter")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(str::to_string);
    // The paged tracker hides dismissed rows, so its "Send All" must too.
    let exclude_dismissed = body.get("exclude_dismissed") == Some(&Value::Bool(true));

    let explicit_targets = if !requeue_all {
        let mut targets = Vec::new();
        if let Some(items) = body.get("items").and_then(Value::as_array) {
            for item in items {
                match RequeueTarget::from_value(item) {
                    Ok(Some(target)) => targets.push(target),
                    Ok(None) => {}
                    Err(response) => return response,
                }
            }
        }
        if let Some(ids) = body.get("app_ids").and_then(Value::as_array) {
            for id in ids {
                match optional_tracked_id(Some(id)) {
                    Ok(Some(app_id)) => targets.push(RequeueTarget {
                        app_id,
                        ..Default::default()
                    }),
                    Ok(None) => {}
                    Err(response) => return response,
                }
            }
        }
        targets
    } else {
        Vec::new()
    };

    let db_path = state.db_path.clone();
    let output_dir = state.output_dir.clone();
    let read_cache = state.read_cache.clone();

    let result = tokio::task::spawn_blocking(move || -> Result<(Vec<Value>, usize), String> {
        init_db(db_path.as_deref()).map_err(|e| e.to_string())?;
        let batch_eligibility = RequeueEligibility {
            status_filter: status_filter.as_deref(),
            exclude_dismissed,
        };
        // One connection for the whole batch so SQLite does not checkpoint WAL per item.
        let mut conn = get_connection(db_path.as_deref()).map_err(|e| e.to_string())?;
        let applied_dir = output_dir.join("applied");
        let apps_dir = output_dir.join("applications");
        // Finish any in-flight startup URL backfill before entering the write loop.
        read_cache.refresh_urls(db_path.as_deref(), true);

        let targets = if requeue_all {
            let mut targets = Vec::new();
            let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            let eligible_apps: Vec<ApplicationRecord> = list_applications(None, db_path.as_deref())
                .unwrap_or_default()
                .into_iter()
                .filter(|app| batch_eligibility.matches(&app.status))
                .collect();
            let include_unowned = status_filter
                .as_deref()
                .is_none_or(|filter| filter.eq_ignore_ascii_case("applied"));
            let unowned_candidates = include_unowned.then(|| folder_names(&applied_dir));
            let batch_resolved = resolve_snapshot_on_conn(
                &snapshot,
                &eligible_apps,
                &applied_dir,
                &apps_dir,
                unowned_candidates,
                |name| Package::read(&applied_dir, name),
                None,
            )
            .map_err(|e| e.to_string())?;
            for app in eligible_apps {
                let resolved = batch_resolved.row(&app.id);
                let selected_package = match resolved {
                    Some(res) if res.applied.is_some() => Some(SelectedPackage::Applied(
                        res.applied.as_ref().unwrap().name.clone(),
                    )),
                    Some(res) if res.queued.is_some() => {
                        let blocked = res
                            .named_applied_issue
                            .as_ref()
                            .is_some_and(|(_, own)| !matches!(own, PackageOwnership::Owned(_)));
                        if blocked {
                            Some(SelectedPackage::None)
                        } else {
                            Some(SelectedPackage::Queued(
                                res.queued.as_ref().unwrap().name.clone(),
                            ))
                        }
                    }
                    _ => Some(SelectedPackage::None),
                };
                targets.push(RequeueTarget {
                    expected_revision: read_app_revision_on_conn(&snapshot, &app.id)
                        .map_err(|e| e.to_string())?,
                    app_id: app.id,
                    job_url: String::new(),
                    folder_name: String::new(),
                    expected_status: Some(app.status),
                    selected_package,
                });
            }
            targets.extend(batch_resolved.unowned_applied.into_iter().map(|package| {
                RequeueTarget {
                    app_id: String::new(),
                    job_url: package.job_url().to_string(),
                    folder_name: package.name,
                    expected_status: None,
                    expected_revision: None,
                    selected_package: None,
                }
            }));
            drop(snapshot);
            targets
        } else {
            // Pre-resolve explicit targets that omitted folder_name so the write lock
            // never scans directories per row either.
            let mut explicit = explicit_targets;
            let needs_pre = explicit
                .iter()
                .any(|t| t.folder_name.is_empty() && !t.app_id.is_empty());
            if needs_pre {
                let snapshot = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                let mut rows = Vec::new();
                for t in &explicit {
                    if t.folder_name.is_empty() && !t.app_id.is_empty() {
                        if let Ok(Some(app)) = get_application_on_conn(&snapshot, &t.app_id) {
                            rows.push(app);
                        }
                    }
                }
                let batch_resolved = resolve_snapshot_on_conn(
                    &snapshot,
                    &rows,
                    &applied_dir,
                    &apps_dir,
                    None,
                    |_| None,
                    None,
                )
                .map_err(|e| e.to_string())?;
                for t in &mut explicit {
                    if t.folder_name.is_empty() && !t.app_id.is_empty() {
                        if let Some(res) = batch_resolved.row(&t.app_id) {
                            t.selected_package = if let Some(pkg) = &res.applied {
                                Some(SelectedPackage::Applied(pkg.name.clone()))
                            } else if let Some(pkg) = &res.queued {
                                let blocked =
                                    res.named_applied_issue.as_ref().is_some_and(|(_, own)| {
                                        !matches!(own, PackageOwnership::Owned(_))
                                    });
                                if blocked {
                                    Some(SelectedPackage::None)
                                } else {
                                    Some(SelectedPackage::Queued(pkg.name.clone()))
                                }
                            } else {
                                Some(SelectedPackage::None)
                            };
                        }
                    }
                }
                drop(snapshot);
            }
            explicit
        };

        let mut seen_app_ids = HashSet::new();
        let mut enqueued = Vec::new();
        let mut failed = 0usize;
        let item_eligibility = if requeue_all {
            batch_eligibility
        } else {
            RequeueEligibility::default()
        };
        for target in &targets {
            match requeue_single_item(
                &output_dir,
                &mut conn,
                target,
                &mut seen_app_ids,
                item_eligibility,
                requeue_all,
            ) {
                Ok(Some(item)) => enqueued.push(json!({
                    "app_id": encode_tracked_id(&item.app_id),
                    "job_id": item.job_id,
                    "job_url": item.job_url,
                    "folder_name": item.folder_name
                })),
                Ok(None) => {}
                Err(error) => {
                    failed += 1;
                    tracing::warn!(
                        app_id = %target.app_id,
                        error = %error.message(),
                        "Batch requeue item failed"
                    );
                }
            }
        }
        let _ = sync_tracker_csv(db_path.as_deref(), None);
        Ok((enqueued, failed))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));

    match result {
        Ok((enqueued, failed)) => {
            state.read_cache.dir_packages.clear();
            let count = enqueued.len();
            Json(json!({
                "success": true,
                "count": count,
                "requeued": count,
                "requeued_count": count,
                "failed": failed,
                "enqueued": enqueued
            }))
            .into_response()
        }
        Err(detail) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, detail),
    }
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

async fn api_resume_public_preview() -> impl IntoResponse {
    let body = if !main_resume_available() {
        json!({
            "status": "unavailable",
            "preview": null,
            "error": "Master resume file is not available in this workspace."
        })
    } else {
        match load_master_resume(None) {
            Ok(val) => json!({
                "status": "ready",
                "preview": preview_public_cv(&val),
                "error": null
            }),
            Err(error) => json!({
                "status": "unavailable",
                "preview": null,
                "error": error.to_string()
            }),
        }
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    response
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
    if let Some(salary) = body.get("salary_expectation").and_then(Value::as_object) {
        if let (Some(minimum), Some(desired)) = (
            salary.get("minimum").and_then(Value::as_f64),
            salary.get("desired").and_then(Value::as_f64),
        ) {
            if minimum > desired {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "detail": "Minimum salary expectation cannot exceed desired salary expectation."
                    })),
                )
                    .into_response();
            }
        }
    }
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
    use job_applier_core::queue::{enqueue_job, get_automation_funnel, set_runtime_pause};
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
            control_socket: None,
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
            read_cache: Arc::new(DashboardReadCache::default()),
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

        let rev = read_app_revision_on_conn(&get_connection(Some(&db)).unwrap(), "acme-app")
            .unwrap()
            .unwrap();
        let router = build_router(test_app_state(dir.path(), &db));
        let (status, body) = post_json(
            router.clone(),
            "/api/tracker/requeue",
            json!({
                "job_url": "https://boards.greenhouse.io/acme/jobs/123",
                "folder_name": "Acme_Role",
                "expected_revision": rev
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
            (
                "dismissed-app",
                "dismissed",
                "https://example.test/jobs/dismissed",
                "dismissed-app",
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
        let applied_dir = dir.path().join("output/applied/applied-app");
        fs::create_dir_all(&applied_dir).unwrap();
        fs::write(
            applied_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/applied",
        )
        .unwrap();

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
            router.clone(),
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

        post_json(
            router,
            "/api/tracker/batch-requeue",
            json!({"requeue_all": true, "exclude_dismissed": true}),
        )
        .await;
        assert_eq!(
            get_application("dismissed-app", Some(&db))
                .unwrap()
                .unwrap()
                .status,
            "dismissed"
        );
    }

    #[tokio::test]
    async fn send_all_folder_scan_keeps_unselected_applications() {
        for (body, id, status) in [
            (
                json!({"requeue_all": true, "exclude_dismissed": true}),
                "gone",
                "dismissed",
            ),
            (
                json!({"requeue_all": true, "status_filter": "applied"}),
                "no",
                "rejected",
            ),
        ] {
            let f = fixture(&[(id, status)]);
            let folder = f.dir.path().join("output/applied").join(id);
            fs::create_dir_all(&folder).unwrap();

            let (code, reply) =
                post_json(f.router.clone(), "/api/tracker/batch-requeue", body).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(reply["count"], json!(0), "{status}");
            assert_eq!(app_status(&f, id), status);
            assert!(folder.is_dir(), "{status}");
        }
    }

    #[tokio::test]
    async fn send_all_does_not_overwrite_concurrent_dismissal() {
        let f = fixture(&[("race-app", "applied")]);
        let applied_folder = applied_package(
            &f,
            "race-app",
            "https://boards.greenhouse.io/acme/jobs/race-app",
        );
        let queued_folder = f.dir.path().join("output/applications/race-app");

        let db = f.db.clone();
        let watch_folder = queued_folder.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let dismisser = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE applications SET status = 'dismissed' WHERE id = 'race-app';",
            )
            .unwrap();
            locked_tx.send(()).unwrap();
            // Hold the write lock briefly while Send All reads 'applied' and blocks on DB;
            // Send All must not move the folder before acquiring the write lock.
            std::thread::sleep(std::time::Duration::from_millis(80));
            assert!(
                !watch_folder.exists(),
                "Send All must not move folder before winning the conditional DB write"
            );
            conn.execute_batch("COMMIT;").unwrap();
        });

        locked_rx.recv().unwrap();
        let (code, reply) = post_json(
            f.router.clone(),
            "/api/tracker/batch-requeue",
            json!({"requeue_all": true, "exclude_dismissed": true}),
        )
        .await;
        dismisser.join().unwrap();

        assert_eq!(code, StatusCode::OK);
        assert_eq!(reply["count"], json!(0));
        assert_eq!(app_status(&f, "race-app"), "dismissed");
        let conn = get_connection(Some(&f.db)).unwrap();
        let jobs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_jobs WHERE app_id = 'race-app'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(jobs, 0, "dismissed application must not be enqueued");
        assert!(
            applied_folder.is_dir(),
            "moved folder must be restored to applied/"
        );
        assert!(
            !queued_folder.exists(),
            "applications/ folder must not remain after skipped requeue"
        );
    }

    #[tokio::test]
    async fn concurrent_send_all_keeps_queued_job_folder_intact() {
        let f = fixture(&[("race-app", "applied")]);
        let applied_folder = applied_package(
            &f,
            "race-app",
            "https://boards.greenhouse.io/acme/jobs/race-app",
        );
        let queued_folder = f.dir.path().join("output/applications/race-app");

        let db = f.db.clone();
        let applied_copy = applied_folder.clone();
        let queued_copy = queued_folder.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let winner = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE applications SET status = 'pending' WHERE id = 'race-app';
                 INSERT INTO automation_jobs (id, app_id, adapter, state, priority, created_at, updated_at)
                 VALUES ('winner-job', 'race-app', 'greenhouse', 'ready', 5, '2026-01-01', '2026-01-01');",
            )
            .unwrap();
            locked_tx.send(()).unwrap();
            // Give the second Send All a window to race if it moves folders before locking DB.
            for _ in 0..25 {
                if queued_copy.is_dir() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if applied_copy.is_dir() && !queued_copy.exists() {
                fs::create_dir_all(queued_copy.parent().unwrap()).unwrap();
                fs::rename(&applied_copy, &queued_copy).unwrap();
            }
            conn.execute_batch("COMMIT;").unwrap();
        });

        locked_rx.recv().unwrap();
        let (code, reply) = post_json(
            f.router.clone(),
            "/api/tracker/batch-requeue",
            json!({"requeue_all": true, "status_filter": "applied"}),
        )
        .await;
        winner.join().unwrap();

        assert_eq!(code, StatusCode::OK);
        assert_eq!(reply["count"], json!(0));
        assert_eq!(app_status(&f, "race-app"), "pending");
        assert!(
            queued_folder.is_dir(),
            "losing Send All must not move the queued job's folder back to applied/"
        );
        assert!(
            !applied_folder.exists(),
            "applied/ folder must stay moved once the job is queued"
        );
    }

    #[test]
    fn restore_moved_folder_reports_rename_errors() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("applied/app-1");
        let missing_dest = dir.path().join("applications/app-1");
        let err = restore_moved_folder(Some((src.clone(), missing_dest.clone(), None)))
            .expect_err("missing moved folder must report rename error");
        assert!(err.contains("Failed to restore moved folder"), "{err}");

        fs::create_dir_all(dir.path().join("applied")).unwrap();
        fs::create_dir_all(&missing_dest).unwrap();
        let missing_aside = dir.path().join("applications/.replaced-missing");
        let err = restore_moved_folder(Some((src, missing_dest, Some(missing_aside))))
            .expect_err("missing aside folder must report displaced restore error");
        assert!(
            err.contains("Failed to restore displaced queue folder"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn paged_lists_return_dataset_version_header_that_advances_on_writes() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let f = fixture(&[("a1", "pending")]);
        let version_of = |uri: &str| {
            let router = f.router.clone();
            let uri = uri.to_string();
            async move {
                let response = router
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header("host", "localhost:8000")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                response
                    .headers()
                    .get("x-dataset-version")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            }
        };

        let apps_v1 = version_of("/api/applications?filter=all&limit=24&offset=0").await;
        let tracker_v1 = version_of("/api/tracker?limit=150&offset=0").await;
        assert!(
            apps_v1.is_some(),
            "applications must emit x-dataset-version"
        );
        assert!(tracker_v1.is_some(), "tracker must emit x-dataset-version");
        assert_eq!(
            version_of("/api/applications?filter=all&limit=24&offset=0").await,
            apps_v1
        );
        assert_eq!(
            version_of("/api/tracker?limit=150&offset=0").await,
            tracker_v1
        );

        upsert_application(
            &contract_app("a2", "https://boards.greenhouse.io/acme/jobs/a2", "pending"),
            Some(&f.db),
        )
        .unwrap();

        assert_ne!(
            version_of("/api/applications?filter=all&limit=24&offset=0").await,
            apps_v1
        );
        assert_ne!(
            version_of("/api/tracker?limit=150&offset=0").await,
            tracker_v1
        );
    }

    async fn get_versioned(router: &Router, uri: &str) -> (Value, String) {
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::ServiceExt;
        let request = Request::builder()
            .uri(uri)
            .header("host", "localhost:8000")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let version = response.headers()["x-dataset-version"]
            .to_str()
            .unwrap()
            .to_string();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (serde_json::from_slice(&body).unwrap(), version)
    }

    fn applied_package(f: &Fixture, folder: &str, url: &str) -> PathBuf {
        let path = f.dir.path().join("output/applied").join(folder);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("APPLY_HERE.txt"), url).unwrap();
        path
    }

    fn set_url(f: &Fixture, id: &str, url: &str) {
        rusqlite::Connection::open(&f.db)
            .unwrap()
            .execute(
                "UPDATE applications SET job_url = ?1 WHERE id = ?2;",
                [url, id],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn send_all_never_queues_an_applied_job_without_its_package() {
        let f = fixture(&[
            ("lost", "applied"),
            ("no-artifacts", "applied"),
            ("renamed", "applied"),
        ]);
        get_connection(Some(&f.db))
            .unwrap()
            .execute(
                "UPDATE applications SET has_artifacts = 0 WHERE id = 'no-artifacts';",
                [],
            )
            .unwrap();
        set_url(&f, "renamed", "https://example.test/jobs/renamed");
        applied_package(&f, "other-name", "https://example.test/jobs/renamed");
        for expected in [1, 0] {
            let (code, reply) = post_json(
                f.router.clone(),
                "/api/tracker/batch-requeue",
                json!({"requeue_all": true, "status_filter": "applied"}),
            )
            .await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(reply["count"], json!(expected));
            assert_eq!(reply["failed"], json!(2));
            for id in ["lost", "no-artifacts"] {
                assert_eq!(app_status(&f, id), "applied");
                assert!(!has_live_job(id, Some(&f.db)).unwrap());
            }
        }
        // A package found by URL is queued under the folder name that the worker opens.
        let renamed = get_application("renamed", Some(&f.db)).unwrap().unwrap();
        assert_eq!(renamed.status, "pending");
        assert_eq!(renamed.folder_name, "other-name");
        assert!(f.dir.path().join("output/applications/other-name").is_dir());
    }

    #[tokio::test]
    async fn requeue_never_takes_the_package_of_another_application() {
        let f = fixture(&[("a", "applied"), ("b", "applied"), ("c", "applied")]);
        let output = f.dir.path().join("output");
        let url = |id: &str| format!("https://boards.greenhouse.io/acme/jobs/{id}");
        for id in ["a", "b"] {
            applied_package(&f, id, &url(id));
        }
        let requeue = |body: Value| post_json(f.router.clone(), "/api/tracker/requeue", body);

        // The folder in the request names the package of `b`, contradicting `a`.
        let (code, reply) = requeue(json!({"app_id": "a", "folder_name": "b"})).await;
        assert_eq!(
            (code, &reply["requeued"]),
            (StatusCode::CONFLICT, &json!(false))
        );
        assert_eq!(app_status(&f, "a"), "applied");
        assert!(output.join("applied/a").is_dir());
        assert!(output.join("applied/b").is_dir());

        // Same contradiction via job_url and folder_name (Finding 6).
        let (code, reply) = requeue(json!({"job_url": url("a"), "folder_name": "b"})).await;
        assert_eq!(
            (code, &reply["requeued"]),
            (StatusCode::CONFLICT, &json!(false))
        );
        assert_eq!(app_status(&f, "a"), "applied");
        assert!(output.join("applied/a").is_dir());
        assert!(output.join("applied/b").is_dir());

        // Requeueing `a` without a contradicting folder moves `a`'s own package.
        let (code, reply) =
            requeue(json!({"app_id": "a", "expected_revision": app_rev(&f, "a")})).await;
        assert_eq!((code, &reply["folder_name"]), (StatusCode::OK, &json!("a")));
        let a = get_application("a", Some(&f.db)).unwrap().unwrap();
        assert_eq!(
            (a.status.as_str(), a.folder_name.as_str()),
            ("pending", "a")
        );
        assert!(output.join("applications/a").is_dir());
        assert!(output.join("applied/b").is_dir());

        // The row of `c` itself names the package of `b`.
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'b' WHERE id = 'c';",
            [],
        )
        .unwrap();
        let (code, _) = requeue(json!({"app_id": "c"})).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(app_status(&f, "c"), "applied");
        assert!(output.join("applied/b").is_dir());

        // The only row that names the folder has another job URL.
        applied_package(&f, "stale", "https://example.test/another-job");
        conn.execute(
            "UPDATE applications SET folder_name = 'stale' WHERE id = 'c';",
            [],
        )
        .unwrap();
        for body in [
            json!({"app_id": "c"}),
            json!({"job_url": url("c"), "folder_name": "stale"}),
        ] {
            let (code, _) = requeue(body).await;
            assert_eq!(code, StatusCode::CONFLICT);
        }
        assert_eq!(app_status(&f, "c"), "applied");
        assert!(output.join("applied/stale").is_dir());

        // No row has the requested URL, and the folder is for another one.
        let (code, reply) = requeue(json!({"job_url": url("new"), "folder_name": "b"})).await;
        assert_eq!(
            (code, &reply["requeued"]),
            (StatusCode::CONFLICT, &json!(false))
        );
        assert_eq!(app_status(&f, "b"), "applied");
    }

    #[tokio::test]
    async fn requeue_keeps_the_queue_folder_of_another_application() {
        let f = fixture(&[("a", "applied"), ("shared", "pending")]);
        let url = |id: &str| format!("https://boards.greenhouse.io/acme/jobs/{id}");
        let source = applied_package(&f, "shared", &url("a"));
        let queued = f.dir.path().join("output/applications/shared");
        fs::create_dir_all(&queued).unwrap();
        fs::write(queued.join("APPLY_HERE.txt"), url("shared")).unwrap();

        let body = json!({"app_id": "a"});
        let (code, _) = post_json(f.router.clone(), "/api/tracker/requeue", body).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(app_status(&f, "a"), "applied");
        assert!(source.is_dir());
        let kept = fs::read_to_string(queued.join("APPLY_HERE.txt")).unwrap();
        assert_eq!(kept, url("shared"));
    }

    #[tokio::test]
    async fn requeue_of_a_folder_does_not_reuse_the_id_of_another_application() {
        let f = fixture(&[("taken", "rejected")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute("UPDATE applications SET folder_name = 'elsewhere';", [])
            .unwrap();
        let url = "https://example.test/jobs/loose";
        applied_package(&f, "taken", url);
        let body = json!({"job_url": url, "folder_name": "taken"});
        let (code, reply) = post_json(f.router.clone(), "/api/tracker/requeue", body).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(app_status(&f, "taken"), "rejected");
        let id = reply["app_id"].as_str().unwrap();
        let made = get_application(id, Some(&f.db)).unwrap().unwrap();
        assert_eq!(
            (made.folder_name.as_str(), made.job_url.as_str()),
            ("taken", url)
        );
    }

    #[tokio::test]
    async fn applied_view_and_send_all_select_the_same_jobs() {
        let f = fixture(&[
            ("sent", "applied"),
            ("queued", "pending"),
            ("gone", "dismissed"),
        ]);
        let url = |id: &str| format!("https://boards.greenhouse.io/acme/jobs/{id}");
        applied_package(&f, "sent", &url("sent"));
        // Packages of rows with another status, by name and by URL.
        applied_package(&f, "queued", &url("queued"));
        applied_package(&f, "queued-copy", &url("queued"));
        applied_package(&f, "gone-copy", &url("gone"));
        // One job without a row, in two folders, and a folder without a URL.
        applied_package(&f, "loose", "https://example.test/loose?utm_source=x");
        applied_package(&f, "loose-copy", "https://example.test/loose");
        fs::create_dir_all(f.dir.path().join("output/applied/empty")).unwrap();

        let (view, _) = get_versioned(&f.router, "/api/tracker?status=applied").await;
        let names = |rows: &Value| -> Vec<String> {
            let rows = rows.as_array().unwrap().iter();
            let mut names: Vec<String> = rows
                .map(|row| row["folder_name"].as_str().unwrap().to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&view["records"]), ["loose", "sent"]);
        assert_eq!(view["total"], json!(2));

        let body = json!({"requeue_all": true, "status_filter": "applied"});
        let (_, reply) = post_json(f.router.clone(), "/api/tracker/batch-requeue", body).await;
        assert_eq!(names(&reply["enqueued"]), names(&view["records"]));
        assert_eq!(reply["failed"], json!(0));
        assert_eq!(app_status(&f, "queued"), "pending");
        assert_eq!(app_status(&f, "gone"), "dismissed");
    }

    #[tokio::test]
    async fn tracker_shows_the_package_of_a_row_without_a_folder_name() {
        let f = fixture(&[
            ("unique", "applied"),
            ("tie-1", "applied"),
            ("tie-2", "applied"),
        ]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = '', job_url = 'https://example.test/unique' WHERE id = 'unique';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = '', job_url = 'https://example.test/same' WHERE id IN ('tie-1', 'tie-2');",
            [],
        )
        .unwrap();
        applied_package(&f, "found-unique", "https://example.test/unique?ref=x");
        applied_package(&f, "found-tied", "https://example.test/same?ref=x");

        let (body, _) = get_versioned(&f.router, "/api/tracker").await;
        let folders: HashMap<&str, &str> = body["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["id"].as_str().unwrap(),
                    r["folder_name"].as_str().unwrap(),
                )
            })
            .collect();
        // Unique canonical match belongs to `unique`; canonical tie belongs to neither row.
        assert_eq!(
            folders,
            HashMap::from([("unique", "found-unique"), ("tie-1", ""), ("tie-2", ""),])
        );
        let requeue = |id| {
            let body = json!({"app_id": id, "expected_revision": app_rev(&f, id)});
            post_json(f.router.clone(), "/api/tracker/requeue", body)
        };
        assert_eq!(requeue("tie-1").await.0, StatusCode::CONFLICT);
        assert_eq!(requeue("tie-2").await.0, StatusCode::CONFLICT);
        let (code, reply) = requeue("unique").await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(reply["folder_name"], json!("found-unique"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mark_done_waits_for_a_writer_that_commits_first() {
        let f = fixture(&[("done", "pending")]);
        let queued = f.dir.path().join("output/applications/done");
        fs::create_dir_all(&queued).unwrap();
        fs::write(
            queued.join("APPLY_HERE.txt"),
            "https://boards.greenhouse.io/acme/jobs/done",
        )
        .unwrap();
        let db = f.db.clone();
        let applied = f.dir.path().join("output/applied/done");
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let moved = applied.clone();
        let writer = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE; UPDATE dashboard_app_state SET url_rules = 0;")
                .unwrap();
            locked_tx.send(()).unwrap();
            // Mark Done takes the write lock first, so it must not move the folder yet.
            std::thread::sleep(Duration::from_millis(120));
            assert!(
                !moved.exists(),
                "Mark Done must acquire the write lock before moving files"
            );
            conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv().unwrap();
        let uri = "/api/applications/done/mark-done";
        let (code, body) = post_json(
            f.router.clone(),
            uri,
            json!({"expected_revision": app_rev(&f, "done")}),
        )
        .await;
        writer.join().unwrap();
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(app_status(&f, "done"), "applied");
        assert!(applied.is_dir());
    }

    #[tokio::test]
    async fn requeue_never_replaces_verified_queue_package_with_markerless_applied_folder() {
        // Finding 1: two rows name `shared`; `applications/shared` is a verified queue
        // package for `a`, while `applied/shared` has no APPLY_HERE.txt URL marker.
        let f = fixture(&[("a", "applied"), ("b", "applied")]);
        let url_a = "https://boards.greenhouse.io/acme/jobs/a";
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'shared' WHERE id IN ('a', 'b');",
            [],
        )
        .unwrap();

        let applied_shared = f.dir.path().join("output/applied/shared");
        fs::create_dir_all(&applied_shared).unwrap();
        fs::write(applied_shared.join("note.txt"), "unverified").unwrap();

        let queued_shared = f.dir.path().join("output/applications/shared");
        fs::create_dir_all(&queued_shared).unwrap();
        fs::write(queued_shared.join("APPLY_HERE.txt"), url_a).unwrap();
        fs::write(queued_shared.join("CV_verified.pdf"), b"real-cv").unwrap();

        let (code, body) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "a", "expected_revision": app_rev(&f, "a")}),
        )
        .await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or("")
                .contains("APPLY_HERE.txt"),
            "{body}"
        );
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or("")
                .contains("Open the shared folder"),
            "missing-marker error must explain how to fix it: {body}"
        );
        assert_eq!(app_status(&f, "a"), "applied");
        assert!(applied_shared.join("note.txt").is_file());
        assert_eq!(
            fs::read_to_string(queued_shared.join("APPLY_HERE.txt")).unwrap(),
            url_a
        );
        assert!(queued_shared.join("CV_verified.pdf").is_file());

        // Broken marker must also be rejected without touching the queue folder.
        fs::write(applied_shared.join("APPLY_HERE.txt"), "not a valid url").unwrap();
        let (code, body) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "a"}),
        )
        .await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert!(queued_shared.join("CV_verified.pdf").is_file());
    }

    #[tokio::test]
    async fn requeue_gives_package_to_exact_url_owner_over_folder_name() {
        // Finding 2: `a` names `shared` with `?ref=a`, `b` has `?ref=b`.
        // `applied/shared` carries `b`'s exact `?ref=b` URL.
        let f = fixture(&[("a", "applied"), ("b", "applied")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'shared', job_url = 'https://example.test/role?ref=a' WHERE id = 'a';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'other', job_url = 'https://example.test/role?ref=b' WHERE id = 'b';",
            [],
        )
        .unwrap();
        applied_package(&f, "shared", "https://example.test/role?ref=b");

        let (code_a, body_a) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "a"}),
        )
        .await;
        assert_eq!(code_a, StatusCode::CONFLICT, "{body_a}");
        assert_eq!(app_status(&f, "a"), "applied");
        assert!(f.dir.path().join("output/applied/shared").is_dir());

        let (code_b, body_b) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "b", "expected_revision": app_rev(&f, "b")}),
        )
        .await;
        assert_eq!(code_b, StatusCode::OK, "{body_b}");
        assert_eq!(body_b["folder_name"], json!("shared"));
        assert_eq!(app_status(&f, "b"), "pending");
        assert!(f.dir.path().join("output/applications/shared").is_dir());
        assert!(!f.dir.path().join("output/applied/shared").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requeue_concurrent_with_mark_done_never_strands_package() {
        // Finding 3a (deterministic): Requeue waits at the write lock while another
        // writer moves the package to applied/ and commits. Requeue must re-read
        // status and package location under the lock and move the package back.
        let f = fixture(&[("race", "pending")]);
        let url = "https://boards.greenhouse.io/acme/jobs/race";
        let queued = f.dir.path().join("output/applications/race");
        let applied = f.dir.path().join("output/applied/race");
        fs::create_dir_all(&queued).unwrap();
        fs::write(queued.join("APPLY_HERE.txt"), url).unwrap();

        let db = f.db.clone();
        let queued_move = queued.clone();
        let applied_move = applied.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let mover = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(80));
            fs::create_dir_all(applied_move.parent().unwrap()).unwrap();
            fs::rename(&queued_move, &applied_move).unwrap();
            conn.execute(
                "UPDATE applications SET status = 'applied' WHERE id = 'race';",
                [],
            )
            .unwrap();
            conn.execute_batch("COMMIT;").unwrap();
        });
        let old_rev = app_rev(&f, "race");
        locked_rx.recv().unwrap();
        let (code, body) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "race", "expected_revision": old_rev}),
        )
        .await;
        mover.join().unwrap();
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(app_status(&f, "race"), "applied");
        assert!(applied.is_dir() && !queued.exists());

        // S6: requests without expected_revision on a tracked row are rejected with 409.
        let (m_no_rev, r_no_rev) = tokio::join!(
            post_json(
                f.router.clone(),
                "/api/applications/race/mark-done",
                json!({})
            ),
            post_json(
                f.router.clone(),
                "/api/tracker/requeue",
                json!({"app_id": "race"})
            ),
        );
        assert_eq!(
            (m_no_rev.0, r_no_rev.0),
            (StatusCode::CONFLICT, StatusCode::CONFLICT)
        );

        // Finding 3b + S6 (real two concurrent HTTP requests): Mark Done vs Requeue,
        // both without a job (rounds 0..4) and with an already-ready job (rounds 4..8).
        for round in 0..8 {
            let id = format!("pair-{round}");
            let url = format!("https://boards.greenhouse.io/acme/jobs/{id}");
            upsert_application(&contract_app(&id, &url, "pending"), Some(&f.db)).unwrap();
            let job_state = if round >= 4 {
                enqueue_or_requeue_job(&id, "greenhouse", 5, Some(&f.db)).unwrap();
                "ready"
            } else {
                ""
            };
            let q = f.dir.path().join("output/applications").join(&id);
            let a = f.dir.path().join("output/applied").join(&id);
            fs::create_dir_all(&q).unwrap();
            fs::write(q.join("APPLY_HERE.txt"), &url).unwrap();
            let rev = read_app_revision_on_conn(&get_connection(Some(&f.db)).unwrap(), &id)
                .unwrap()
                .unwrap();

            let mark_uri = format!("/api/applications/{id}/mark-done");
            let (mark_res, req_res) = tokio::join!(
                post_json(
                    f.router.clone(),
                    &mark_uri,
                    json!({"expected_status": "pending", "expected_job_state": job_state, "expected_revision": rev})
                ),
                post_json(
                    f.router.clone(),
                    "/api/tracker/requeue",
                    json!({"app_id": id, "expected_status": "pending", "expected_revision": rev})
                ),
            );
            let mut codes = [mark_res.0, req_res.0];
            codes.sort();
            assert_eq!(
                codes,
                [StatusCode::OK, StatusCode::CONFLICT],
                "round {round}: mark_done={mark_res:?} requeue={req_res:?}"
            );
            let final_status = app_status(&f, &id);
            if final_status == "pending" {
                assert!(q.is_dir() && !a.exists(), "round {round}");
            } else {
                assert_eq!(final_status, "applied", "round {round}");
                assert!(a.is_dir() && !q.exists(), "round {round}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_mark_done_allows_one_and_returns_conflict_for_second() {
        let f = fixture(&[("done-race", "pending")]);
        let queued = f.dir.path().join("output/applications/done-race");
        let applied = f.dir.path().join("output/applied/done-race");
        fs::create_dir_all(&queued).unwrap();
        fs::write(
            queued.join("APPLY_HERE.txt"),
            "https://boards.greenhouse.io/acme/jobs/done-race",
        )
        .unwrap();

        let rev = app_rev(&f, "done-race");
        let (r1, r2) = tokio::join!(
            post_json(
                f.router.clone(),
                "/api/applications/done-race/mark-done",
                json!({"expected_revision": rev})
            ),
            post_json(
                f.router.clone(),
                "/api/applications/done-race/mark-done",
                json!({"expected_revision": rev})
            ),
        );
        let mut codes = [r1.0, r2.0];
        codes.sort();
        assert_eq!(
            codes,
            [StatusCode::OK, StatusCode::CONFLICT],
            "{r1:?} vs {r2:?}"
        );
        assert_eq!(app_status(&f, "done-race"), "applied");
        assert!(applied.is_dir());
        assert!(!queued.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_send_all_and_mark_done_keeps_db_and_folder_consistent() {
        let f = fixture(&[("batch-race", "pending")]);
        let queued = f.dir.path().join("output/applications/batch-race");
        let applied = f.dir.path().join("output/applied/batch-race");
        fs::create_dir_all(&queued).unwrap();
        fs::write(
            queued.join("APPLY_HERE.txt"),
            "https://boards.greenhouse.io/acme/jobs/batch-race",
        )
        .unwrap();

        // Deterministic lock contention: finish initial URL backfill first so Send All
        // builds its snapshot while `batch-race` is pending, then blocks on the write lock
        // while a concurrent Mark Done commits.
        refresh_canonical_urls(Some(&f.db)).unwrap();
        let db = f.db.clone();
        let queued_move = queued.clone();
        let applied_move = applied.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let marker = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(80));
            fs::create_dir_all(applied_move.parent().unwrap()).unwrap();
            fs::rename(&queued_move, &applied_move).unwrap();
            conn.execute(
                "UPDATE applications SET status = 'applied' WHERE id = 'batch-race';",
                [],
            )
            .unwrap();
            conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv().unwrap();
        let (code, body) = post_json(
            f.router.clone(),
            "/api/tracker/batch-requeue",
            json!({"requeue_all": true, "exclude_dismissed": true}),
        )
        .await;
        marker.join().unwrap();
        assert_eq!(code, StatusCode::OK, "{body}");
        // Send All saw status changed from pending -> applied under the write lock,
        // stopped with a conflict for this item, and left applied/ intact.
        assert_eq!(body["count"], json!(0), "{body}");
        assert_eq!(body["failed"], json!(1), "{body}");
        assert_eq!(app_status(&f, "batch-race"), "applied");
        assert!(applied.is_dir());
        assert!(!queued.exists());
    }

    #[tokio::test]
    async fn tracker_checks_ownership_for_rows_with_stored_folder_name() {
        // Finding 5: rows with a stored folder_name must still be resolved through the
        // single ownership resolver so a row never displays another application's folder.
        let f = fixture(&[
            ("a", "applied"),
            ("b", "applied"),
            ("c", "applied"),
            ("d", "applied"),
            ("tie-1", "applied"),
            ("tie-2", "applied"),
        ]);
        let url_b = "https://boards.greenhouse.io/acme/jobs/b";
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'b' WHERE id = 'a';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'stale' WHERE id = 'c';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'no-marker' WHERE id = 'd';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'tied', job_url = 'https://example.test/tie?ref=1' WHERE id = 'tie-1';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'other-tie', job_url = 'https://example.test/tie?ref=2' WHERE id = 'tie-2';",
            [],
        )
        .unwrap();

        applied_package(&f, "b", url_b);
        applied_package(&f, "stale", "https://example.test/completely-different");
        fs::create_dir_all(f.dir.path().join("output/applied/no-marker")).unwrap();
        applied_package(&f, "tied", "https://example.test/tie");

        let (body, _) = get_versioned(&f.router, "/api/tracker").await;
        let by_id: HashMap<&str, &str> = body["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| Some((r["id"].as_str()?, r["folder_name"].as_str()?)))
            .collect();
        assert_eq!(by_id["b"], "b");
        assert_eq!(by_id["a"], "", "row a must not display b's folder");
        assert_eq!(
            by_id["c"], "",
            "contradicted stored folder must not display"
        );
        assert_eq!(by_id["d"], "", "markerless stored folder must not display");
        assert_eq!(by_id["tie-1"], "", "canonical tie folder must not display");
        assert_eq!(by_id["tie-2"], "", "canonical tie folder must not display");
    }

    #[tokio::test]
    async fn send_all_queues_distinct_exact_url_owners_and_skips_canonical_ties() {
        // Finding 6 verification: two DB rows with distinct exact URLs sharing a canonical
        // URL each own their exact-URL package; a canonical tie owns neither; unowned
        // folders with the same canonical URL deduplicate to one.
        let f = fixture(&[
            ("exact-a", "applied"),
            ("exact-b", "applied"),
            ("tie-a", "applied"),
            ("tie-b", "applied"),
        ]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/exact?ref=a' WHERE id = 'exact-a';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/exact?ref=b' WHERE id = 'exact-b';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/tie?ref=1' WHERE id = 'tie-a';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/tie?ref=2' WHERE id = 'tie-b';",
            [],
        )
        .unwrap();
        applied_package(&f, "exact-a", "https://example.test/exact?ref=a");
        applied_package(&f, "exact-b", "https://example.test/exact?ref=b");
        applied_package(&f, "tie-a", "https://example.test/tie");
        applied_package(&f, "unowned-1", "https://example.test/loose?ref=1");
        applied_package(&f, "unowned-2", "https://example.test/loose?ref=2");

        let (code, body) = post_json(
            f.router.clone(),
            "/api/tracker/batch-requeue",
            json!({"requeue_all": true, "status_filter": "applied"}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let mut folders: Vec<&str> = body["enqueued"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["folder_name"].as_str().unwrap())
            .collect();
        folders.sort();
        assert_eq!(folders, ["exact-a", "exact-b", "unowned-1"]);
        assert_eq!(body["failed"], json!(2));
        assert_eq!(app_status(&f, "tie-a"), "applied");
        assert_eq!(app_status(&f, "tie-b"), "applied");
    }

    fn has_hidden_replaced_dir(dir: &Path) -> bool {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".replaced-"))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn package_move_journal_recovers_every_fault_point_on_restart() {
        static FAULT_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _serial = FAULT_SERIAL.lock().await;

        // 1. Mark Done crashes at every fault point.
        for fault in [
            MoveFault::JournalWrite,
            MoveFault::MoveRename,
            MoveFault::CommitBeforeCleanup,
        ] {
            let f = fixture(&[("md", "pending")]);
            let output = f.dir.path().join("output");
            let queued = output.join("applications/md");
            let applied = output.join("applied/md");
            fs::create_dir_all(&queued).unwrap();
            fs::write(
                queued.join("APPLY_HERE.txt"),
                "https://boards.greenhouse.io/acme/jobs/md",
            )
            .unwrap();

            *INJECTED_MOVE_FAULT.lock().unwrap() = Some(fault);
            let rev = app_rev(&f, "md");
            let (code, _) = post_json(
                f.router.clone(),
                "/api/applications/md/mark-done",
                json!({"expected_revision": rev}),
            )
            .await;
            assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{fault:?}");
            assert!(
                output.join(MOVE_JOURNAL_FILE).is_file(),
                "journal must remain on disk after simulated crash at {fault:?}"
            );

            // Simulate process restart via build_router (startup recovery).
            let restarted = build_router(test_app_state(f.dir.path(), &f.db));
            assert!(
                !output.join(MOVE_JOURNAL_FILE).exists(),
                "startup recovery must clear journal for {fault:?}"
            );
            assert!(!has_hidden_replaced_dir(&output.join("applications")));
            if fault == MoveFault::CommitBeforeCleanup {
                assert_eq!(app_status(&f, "md"), "applied", "{fault:?}");
                assert!(applied.is_dir(), "{fault:?}");
                assert!(!queued.exists(), "{fault:?}");
            } else {
                // Uncommitted crash: rolled back cleanly, and retrying Mark Done succeeds!
                assert_eq!(app_status(&f, "md"), "pending", "{fault:?}");
                assert!(queued.is_dir(), "{fault:?}");
                assert!(!applied.exists(), "{fault:?}");
                let (retry_code, retry_body) = post_json(
                    restarted,
                    "/api/applications/md/mark-done",
                    json!({"expected_revision": app_rev(&f, "md")}),
                )
                .await;
                assert_eq!(retry_code, StatusCode::OK, "{fault:?}: {retry_body}");
                assert_eq!(app_status(&f, "md"), "applied");
                assert!(applied.is_dir());
            }
        }

        // 2. S1: two overlapping moves (Mark Done `ov-a` pauses before journal cleanup
        // while Requeue `rq` replacing an existing owned queue folder waits on the
        // cross-process lock, then crashes at every fault point); after restart both agree.
        for fault in [
            MoveFault::JournalWrite,
            MoveFault::AsideRename,
            MoveFault::MoveRename,
            MoveFault::CommitBeforeCleanup,
        ] {
            let f = fixture(&[("ov-a", "pending"), ("rq", "applied")]);
            let output = f.dir.path().join("output");
            let q_a = output.join("applications/ov-a");
            fs::create_dir_all(&q_a).unwrap();
            fs::write(
                q_a.join("APPLY_HERE.txt"),
                "https://boards.greenhouse.io/acme/jobs/ov-a",
            )
            .unwrap();
            let url = "https://boards.greenhouse.io/acme/jobs/rq";
            let applied = applied_package(&f, "rq", url);
            fs::write(applied.join("source.txt"), "from-applied").unwrap();
            let queued = output.join("applications/rq");
            fs::create_dir_all(&queued).unwrap();
            fs::write(queued.join("APPLY_HERE.txt"), url).unwrap();
            fs::write(queued.join("old.txt"), "old-queued").unwrap();

            let (enter_tx, enter_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            *BEFORE_CLEANUP_GATE.lock().unwrap() = Some((enter_tx, rel_rx));
            let (rev_a, rev_rq) = (app_rev(&f, "ov-a"), app_rev(&f, "rq"));
            let (ra, rb) = (f.router.clone(), f.router.clone());
            let ta = tokio::spawn(async move {
                post_json(
                    ra,
                    "/api/applications/ov-a/mark-done",
                    json!({"expected_revision": rev_a}),
                )
                .await
            });
            enter_rx.recv().unwrap();
            *INJECTED_MOVE_FAULT.lock().unwrap() = Some(fault);
            let tb = tokio::spawn(async move {
                post_json(
                    rb,
                    "/api/tracker/requeue",
                    json!({"app_id": "rq", "expected_revision": rev_rq}),
                )
                .await
            });
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(!tb.is_finished(), "second move must wait on move lock");
            let _ = rel_tx.send(());
            assert_eq!(ta.await.unwrap().0, StatusCode::OK, "{fault:?}");
            assert_eq!(
                tb.await.unwrap().0,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{fault:?}"
            );
            assert!(
                output.join(MOVE_JOURNAL_FILE).is_file(),
                "journal lost at {fault:?}"
            );

            // Simulate process restart via build_router (startup recovery).
            let restarted = build_router(test_app_state(f.dir.path(), &f.db));
            assert!(!output.join(MOVE_JOURNAL_FILE).exists(), "{fault:?}");
            assert!(!has_hidden_replaced_dir(&output.join("applications")));
            assert_eq!(app_status(&f, "ov-a"), "applied");
            assert!(output.join("applied/ov-a").is_dir() && !q_a.exists());
            if fault == MoveFault::CommitBeforeCleanup {
                assert_eq!(app_status(&f, "rq"), "pending", "{fault:?}");
                assert!(!applied.exists(), "{fault:?}");
                assert_eq!(
                    fs::read_to_string(queued.join("source.txt")).unwrap(),
                    "from-applied"
                );
            } else {
                assert_eq!(app_status(&f, "rq"), "applied", "{fault:?}");
                assert_eq!(
                    fs::read_to_string(applied.join("source.txt")).unwrap(),
                    "from-applied"
                );
                assert_eq!(
                    fs::read_to_string(queued.join("old.txt")).unwrap(),
                    "old-queued"
                );
                let (retry_code, retry_body) = post_json(
                    restarted,
                    "/api/tracker/requeue",
                    json!({"app_id": "rq", "expected_revision": app_rev(&f, "rq")}),
                )
                .await;
                assert_eq!(retry_code, StatusCode::OK, "{fault:?}: {retry_body}");
                assert_eq!(app_status(&f, "rq"), "pending");
                assert!(!applied.exists());
                assert_eq!(
                    fs::read_to_string(queued.join("source.txt")).unwrap(),
                    "from-applied"
                );
            }
        }

        // 3. S2: failed requeue restore keeps journal until startup recovery finishes.
        {
            let f = fixture(&[("s2", "applied")]);
            let output = f.dir.path().join("output");
            let url = "https://boards.greenhouse.io/acme/jobs/s2";
            let (applied, queued) = (
                applied_package(&f, "s2", url),
                output.join("applications/s2"),
            );
            fs::create_dir_all(&queued).unwrap();
            fs::write(queued.join("APPLY_HERE.txt"), url).unwrap();
            fs::write(queued.join("orig.txt"), "keep").unwrap();
            get_connection(Some(&f.db)).unwrap().execute_batch(
                "CREATE TRIGGER fail_s2 BEFORE UPDATE ON applications WHEN NEW.id = 's2' BEGIN SELECT RAISE(ABORT, 'fail'); END;",
            ).unwrap();
            *INJECTED_MOVE_FAULT.lock().unwrap() = Some(MoveFault::RestoreFail);
            assert_eq!(
                post_json(
                    f.router.clone(),
                    "/api/tracker/requeue",
                    json!({"app_id": "s2", "expected_revision": app_rev(&f, "s2")})
                )
                .await
                .0,
                StatusCode::INTERNAL_SERVER_ERROR
            );
            assert!(output.join(MOVE_JOURNAL_FILE).is_file());
            let _ = build_router(test_app_state(f.dir.path(), &f.db));
            assert!(!output.join(MOVE_JOURNAL_FILE).exists() && applied.is_dir());
            assert_eq!(app_status(&f, "s2"), "applied");
            assert_eq!(fs::read_to_string(queued.join("orig.txt")).unwrap(), "keep");
        }
    }

    #[tokio::test]
    async fn requeue_and_mark_done_resolve_both_locations_and_carry_selected_path() {
        // Finding 3a: verified queued package `applications/shared` belongs to `a`,
        // while `applied/shared` belongs to another job `b`. Requeue for `a` must
        // succeed (200) and leave `applied/shared` untouched.
        let f = fixture(&[("a", "pending"), ("b", "applied")]);
        let output = f.dir.path().join("output");
        let url_a = "https://boards.greenhouse.io/acme/jobs/a";
        let url_b = "https://boards.greenhouse.io/acme/jobs/b";
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'shared' WHERE id IN ('a', 'b');",
            [],
        )
        .unwrap();
        let queued_a = output.join("applications/shared");
        fs::create_dir_all(&queued_a).unwrap();
        fs::write(queued_a.join("APPLY_HERE.txt"), url_a).unwrap();
        applied_package(&f, "shared", url_b);

        for mut body in [
            json!({"app_id": "a"}),
            json!({"job_url": url_a, "folder_name": "shared"}),
        ] {
            body["expected_revision"] = json!(app_rev(&f, "a"));
            let (code, reply) = post_json(f.router.clone(), "/api/tracker/requeue", body).await;
            assert_eq!(code, StatusCode::OK, "{reply}");
            assert_eq!(reply["folder_name"], json!("shared"));
        }
        assert!(output.join("applied/shared").is_dir());
        assert!(output.join("applications/shared").is_dir());

        // Finding 3b: one job `two` owns TWO applied folders (`two` and `two-extra`).
        // Requesting `two-extra` must move `two-extra`, NOT `two`, and requesting a
        // gone folder must return 409 instead of falling back to `two`.
        let url_two = "https://boards.greenhouse.io/acme/jobs/two";
        upsert_application(&contract_app("two", url_two, "applied"), Some(&f.db)).unwrap();
        applied_package(&f, "two", url_two);
        let extra = applied_package(&f, "two-extra", url_two);
        fs::write(extra.join("marker.txt"), "extra").unwrap();

        let (gone_code, _) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "two", "folder_name": "two-gone"}),
        )
        .await;
        assert_eq!(gone_code, StatusCode::CONFLICT);
        assert!(output.join("applied/two").is_dir());
        assert!(output.join("applied/two-extra").is_dir());

        let (code, reply) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "two", "folder_name": "two-extra", "expected_revision": app_rev(&f, "two")}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{reply}");
        assert_eq!(reply["folder_name"], json!("two-extra"));
        assert!(output.join("applications/two-extra/marker.txt").is_file());
        assert!(!output.join("applied/two-extra").exists());
        assert!(
            output.join("applied/two").is_dir(),
            "other folder of the same job must not be moved"
        );

        // S4: row `two` is now `pending`; requesting a gone folder must still give 409
        // and leave `applied/two` untouched.
        let (gone_pending_code, _) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"app_id": "two", "folder_name": "two-gone"}),
        )
        .await;
        assert_eq!(gone_pending_code, StatusCode::CONFLICT);
        assert!(output.join("applied/two").is_dir());

        // S4: deleted folder-only tracker entry (no DB row) must return 409, not 200.
        let (gone_only, _) = post_json(
            f.router.clone(),
            "/api/tracker/requeue",
            json!({"job_url": "https://example.test/deleted-only", "folder_name": "deleted-only"}),
        )
        .await;
        assert_eq!(gone_only, StatusCode::CONFLICT);

        // Finding 3c / S5: a queued folder with a different name than `app.folder_name`
        // must be found by Mark Done (200, not 404/409) when the UI omits folder_name.
        let url_renamed = "https://boards.greenhouse.io/acme/jobs/renamed-queued";
        let mut renamed_app = contract_app("renamed-queued", url_renamed, "pending");
        renamed_app.folder_name = "old-stale-name".into();
        upsert_application(&renamed_app, Some(&f.db)).unwrap();
        let actual_queued = output.join("applications/real-queued-folder");
        fs::create_dir_all(&actual_queued).unwrap();
        fs::write(actual_queued.join("APPLY_HERE.txt"), url_renamed).unwrap();
        let rev = read_app_revision_on_conn(&conn, "renamed-queued")
            .unwrap()
            .unwrap();

        let (md_code, md_body) = post_json(
            f.router.clone(),
            "/api/applications/renamed-queued/mark-done",
            json!({"expected_status": "pending", "expected_job_state": "", "expected_revision": rev}),
        )
        .await;
        assert_eq!(md_code, StatusCode::OK, "{md_body}");
        assert_eq!(app_status(&f, "renamed-queued"), "applied");
        assert!(output.join("applied/real-queued-folder").is_dir());
        assert!(!actual_queued.exists());
        assert_eq!(
            get_application("renamed-queued", Some(&f.db))
                .unwrap()
                .unwrap()
                .folder_name,
            "real-queued-folder"
        );
    }

    fn hold_url_refresh(
        cache: Arc<DashboardReadCache>,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let ((lk_tx, lk_rx), (rel_tx, rel_rx)) =
            (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let h = std::thread::spawn(move || {
            let _g = cache.url_refresh_lock.lock().unwrap();
            let _ = lk_tx.send(());
            let _ = rel_rx.recv();
        });
        lk_rx.recv().unwrap();
        (rel_tx, h)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn send_all_resolves_batch_once_and_checks_only_selected_folder_under_lock() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        let _tracker = TrackerPathGuard::set(&dir.path().join("tracker.csv"));
        init_db(Some(&db)).unwrap();
        for i in 0..40 {
            let (id, url) = (
                format!("b-{i:02}"),
                format!("https://boards.greenhouse.io/acme/jobs/b-{i:02}"),
            );
            let mut app = contract_app(&id, &url, "applied");
            app.folder_name = String::new();
            upsert_application(&app, Some(&db)).unwrap();
            let folder = dir.path().join(format!("output/applied/renamed-{i:02}"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("APPLY_HERE.txt"), &url).unwrap();
        }
        let conn = get_connection(Some(&db)).unwrap();
        let state = test_app_state(dir.path(), &db);
        let (rel_tx, holder) = hold_url_refresh(state.read_cache.clone());
        let router = build_router(state);
        assert!(canonical_urls_are_stale_on_conn(&conn).unwrap());
        let task = tokio::spawn(async move {
            post_json(
                router,
                "/api/tracker/batch-requeue",
                json!({"requeue_all": true, "status_filter": "applied"}),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!task.is_finished(), "Send All must wait for backfill");
        let _ = rel_tx.send(());
        holder.join().unwrap();
        let (code, body) = task.await.unwrap();
        assert!(!canonical_urls_are_stale_on_conn(&conn).unwrap());
        assert_eq!(
            (code, &body["count"], &body["failed"]),
            (StatusCode::OK, &json!(40), &json!(0))
        );
        for i in 0..40 {
            let (id, f) = (format!("b-{i:02}"), format!("renamed-{i:02}"));
            assert_eq!(
                get_application(&id, Some(&db)).unwrap().unwrap().status,
                "pending"
            );
            assert!(dir.path().join("output/applications").join(&f).is_dir());
            assert!(!dir.path().join("output/applied").join(&f).exists());
        }
    }

    #[tokio::test]
    async fn tracker_request_does_not_wait_for_the_url_refresh() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("applications.db");
        init_db(Some(&db)).unwrap();
        upsert_application(
            &contract_app("tracked", "https://example.test/jobs/tracked", "pending"),
            Some(&db),
        )
        .unwrap();
        for (name, url) in [
            ("copy", "https://example.test/jobs/tracked?ref=x"),
            ("loose", "https://example.test/jobs/loose"),
        ] {
            let folder = dir.path().join("output/applied").join(name);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("APPLY_HERE.txt"), url).unwrap();
        }
        let state = test_app_state(dir.path(), &db);
        let cache = state.read_cache.clone();
        let (release_tx, holder) = hold_url_refresh(cache.clone());
        let router = build_router(state);
        let conn = get_connection(Some(&db)).unwrap();
        let stale = || canonical_urls_are_stale_on_conn(&conn).unwrap();

        let (body, _) = get_versioned(&router, "/api/tracker").await;
        assert_eq!(body["total"], json!(2));
        assert!(stale());

        let _ = release_tx.send(());
        holder.join().unwrap();
        get_versioned(&router, "/api/tracker").await;
        for _ in 0..500 {
            if !stale() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!stale());

        // S7: cache hit must not re-read queued markers, and a marker change refreshes it.
        let apps_dir = dir.path().join("output/applications");
        for i in 0..4 {
            let q = apps_dir.join(format!("q-{i}"));
            fs::create_dir_all(&q).unwrap();
            fs::write(
                q.join("APPLY_HERE.txt"),
                format!("https://example.test/jobs/q-{i}"),
            )
            .unwrap();
        }
        let mut q_row = contract_app("q-target", "https://example.test/jobs/q-target", "pending");
        q_row.folder_name = String::new();
        upsert_application(&q_row, Some(&db)).unwrap();
        let _ = get_versioned(&router, "/api/tracker").await;
        let reads = cache.dir_packages.marker_reads();
        assert!(reads >= 4);
        let _ = get_versioned(&router, "/api/tracker").await;
        assert_eq!(cache.dir_packages.marker_reads(), reads);
        let extra = apps_dir.join("q-new");
        fs::create_dir_all(&extra).unwrap();
        fs::write(
            extra.join("APPLY_HERE.txt"),
            "https://example.test/jobs/q-target",
        )
        .unwrap();
        let (body7, _) = get_versioned(&router, "/api/tracker").await;
        assert_eq!(cache.dir_packages.marker_reads(), reads + 1);
        assert!(body7["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "q-target" && r["folder_name"] == "q-new"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tracker_reads_one_snapshot_while_rows_come_and_go() {
        let f = fixture(&[("base", "pending")]);
        let url = "https://example.test/jobs/flip";
        applied_package(&f, "flip", url);
        let mut flip = get_application("base", Some(&f.db)).unwrap().unwrap();
        flip.id = "flip".into();
        flip.folder_name = "flip".into();
        flip.job_url = url.into();
        flip.status = "applied".into();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (db, stop) = (f.db.clone(), done.clone());
        let writer = std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                upsert_application(&flip, Some(&db)).unwrap();
                delete_application("flip", Some(&db)).unwrap();
            }
        });
        let mut totals = HashSet::new();
        for _ in 0..300 {
            let (body, _) = get_versioned(&f.router, "/api/tracker").await;
            totals.insert(body["total"].as_u64().unwrap());
            totals.insert(body["records"].as_array().unwrap().len() as u64);
        }
        done.store(true, std::sync::atomic::Ordering::Release);
        writer.join().unwrap();
        assert_eq!(totals, HashSet::from([2]));
    }

    #[tokio::test]
    async fn restored_database_with_the_same_sequence_is_not_served_from_cache() {
        let f = fixture(&[("one", "pending")]);
        let conn = rusqlite::Connection::open(&f.db).unwrap();
        let insert = |prefix: &str, count: usize| {
            for i in 0..count {
                conn.execute(
                    "INSERT INTO applications (id, company, title, job_url, platform, status,
                        submission_type, folder_name, created_at, updated_at)
                     VALUES (?1, ?2, 'Engineer', '', 'Generic', 'pending', 'manual', '', '1', '1');",
                    [&format!("{prefix}{i}"), prefix],
                )
                .unwrap();
            }
        };
        insert("Nova", 510);
        let backup = f.dir.path().join("backup.db");
        job_applier_core::db::backup_db(&backup, Some(&f.db)).unwrap();

        insert("Nova", 0);
        insert("Novax", 5);
        let list = "/api/applications?filter=all&search=nova";
        let (live, live_version) = get_versioned(&f.router, list).await;
        let (_, live_tracker) = get_versioned(&f.router, "/api/tracker").await;
        assert_eq!(live["total"], json!(515));

        // Go back to the backup, then write the same number of other rows.
        let source = rusqlite::Connection::open(&backup).unwrap();
        let mut target = rusqlite::Connection::open(&f.db).unwrap();
        rusqlite::backup::Backup::new(&source, &mut target)
            .unwrap()
            .run_to_completion(1000, Duration::ZERO, None)
            .unwrap();
        insert("Other", 5);
        let (restored, version) = get_versioned(&f.router, list).await;
        let (_, tracker) = get_versioned(&f.router, "/api/tracker").await;
        assert_eq!(
            version.split('-').next(),
            live_version.split('-').next(),
            "the test needs the same sequence"
        );
        assert_eq!(restored["total"], json!(510));
        assert_ne!(version, live_version);
        assert_ne!(tracker, live_tracker);
    }

    #[tokio::test]
    async fn tracker_lists_the_same_jobs_as_the_full_scan() {
        let f = fixture(&[
            ("tracked", "pending"),
            ("applied", "applied"),
            ("dismissed", "dismissed"),
        ]);
        for id in ["tracked", "applied", "dismissed"] {
            set_url(&f, id, &format!("https://example.test/{id}?utm_source=db"));
            let url = format!("https://example.test/{id}/?utm_source=folder#top");
            applied_package(&f, &format!("copy-{id}"), &url);
        }
        applied_package(&f, "dismissed", "https://example.test/dismissed?ref=mail");
        applied_package(&f, "only-folder", "https://example.test/only?gh_src=a");
        applied_package(&f, "only-folder-2", "https://EXAMPLE.test/only");

        // One record for each canonical URL. A package of any row, whatever its status,
        // belongs to that row and is not a job of its own.
        let full_scan = |applied_only: bool| {
            let apps = list_applications(None, Some(&f.db)).unwrap();
            let owned: Vec<String> = apps.iter().map(|a| canonicalize_url(&a.job_url)).collect();
            let mut urls: Vec<String> = apps
                .into_iter()
                .filter(|app| app.status != "dismissed")
                .filter(|app| !applied_only || app.status == "applied")
                .map(|app| canonicalize_url(&app.job_url))
                .collect();
            for entry in fs::read_dir(f.dir.path().join("output/applied")).unwrap() {
                let info = parse_app_folder_info(&entry.unwrap().path());
                let url = canonicalize_url(&info.job_url);
                if !owned.contains(&url) && !urls.contains(&url) {
                    urls.push(url);
                }
            }
            urls.sort();
            urls
        };
        for (uri, applied_only, count) in [
            ("/api/tracker", false, 3),
            ("/api/tracker?status=applied", true, 2),
        ] {
            let (body, _) = get_versioned(&f.router, uri).await;
            let mut urls: Vec<String> = body["records"]
                .as_array()
                .unwrap()
                .iter()
                .map(|record| canonicalize_url(record["job_url"].as_str().unwrap()))
                .collect();
            urls.sort();
            assert_eq!(urls, full_scan(applied_only), "{uri}");
            assert_eq!(body["total"], json!(count), "{uri}");
        }
    }

    #[tokio::test]
    async fn editing_a_folder_url_updates_tracker_rows_total_and_version() {
        let f = fixture(&[("tracked", "applied")]);
        set_url(&f, "tracked", "https://example.test/tracked");
        let folder = applied_package(&f, "loose", "https://example.test/old1");
        let (before, version) = get_versioned(&f.router, "/api/tracker").await;
        assert_eq!(before["total"], json!(2));

        // Same length and same modification time: only the change time differs.
        let file = folder.join("APPLY_HERE.txt");
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "https://example.test/new1").unwrap();
        fs::File::open(&file).unwrap().set_modified(mtime).unwrap();
        let (edited, edited_version) = get_versioned(&f.router, "/api/tracker").await;
        assert_eq!(
            edited["records"][1]["job_url"],
            json!("https://example.test/new1")
        );
        assert_ne!(edited_version, version);

        fs::write(&file, "https://example.test/tracked").unwrap();
        let (merged, merged_version) = get_versioned(&f.router, "/api/tracker").await;
        assert_eq!(merged["total"], json!(1));
        assert_ne!(merged_version, edited_version);
    }

    #[tokio::test]
    async fn folder_replacement_with_same_count_advances_dataset_version() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let f = fixture(&[]);
        let version_of = |uri: &str| {
            let router = f.router.clone();
            let uri = uri.to_string();
            async move {
                let response = router
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header("host", "localhost:8000")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                response
                    .headers()
                    .get("x-dataset-version")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
                    .expect("x-dataset-version header")
            }
        };

        let legacy_a = f.dir.path().join("output/applications/folder-alpha");
        let legacy_b = f.dir.path().join("output/applications/folder-beta");
        fs::create_dir_all(&legacy_a).unwrap();
        let apps_v1 = version_of("/api/applications?queue_only=false&limit=24&offset=0").await;
        fs::remove_dir_all(&legacy_a).unwrap();
        fs::create_dir_all(&legacy_b).unwrap();
        let apps_v2 = version_of("/api/applications?queue_only=false&limit=24&offset=0").await;
        assert_ne!(
            apps_v2, apps_v1,
            "replacing one legacy folder with another must change x-dataset-version"
        );

        // Legacy folders are listed newest first, so a new mtime reorders the pages.
        let legacy_c = f.dir.path().join("output/applications/folder-gamma");
        fs::create_dir_all(&legacy_c).unwrap();
        let set_mtime = |path: &Path, secs: u64| {
            let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            fs::File::open(path).unwrap().set_modified(time).unwrap();
        };
        set_mtime(&legacy_b, 1_000);
        set_mtime(&legacy_c, 2_000);
        let apps_v3 = version_of("/api/applications?queue_only=false&limit=24&offset=0").await;
        set_mtime(&legacy_b, 3_000);
        let apps_v4 = version_of("/api/applications?queue_only=false&limit=24&offset=0").await;
        assert_ne!(
            apps_v4, apps_v3,
            "reordering legacy folders must change x-dataset-version"
        );

        let applied_a = f.dir.path().join("output/applied/applied-alpha");
        let applied_b = f.dir.path().join("output/applied/applied-beta");
        fs::create_dir_all(&applied_a).unwrap();
        fs::write(
            applied_a.join("APPLY_HERE.txt"),
            "https://example.test/jobs/alpha",
        )
        .unwrap();
        let tracker_v1 = version_of("/api/tracker?limit=150&offset=0").await;
        fs::remove_dir_all(&applied_a).unwrap();
        fs::create_dir_all(&applied_b).unwrap();
        fs::write(
            applied_b.join("APPLY_HERE.txt"),
            "https://example.test/jobs/beta",
        )
        .unwrap();
        let tracker_v2 = version_of("/api/tracker?limit=150&offset=0").await;
        assert_ne!(
            tracker_v2, tracker_v1,
            "replacing one applied folder with another must change x-dataset-version"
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

    fn app_rev(f: &Fixture, id: &str) -> i64 {
        read_app_revision_on_conn(&get_connection(Some(&f.db)).unwrap(), id)
            .unwrap()
            .unwrap()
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
        assert_eq!(
            get_automation_funnel(Some(&f.db))
                .unwrap()
                .values()
                .sum::<i64>(),
            0
        );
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
            let url = get_application(id, Some(&f.db)).unwrap().unwrap().job_url;
            fs::write(folder.join("APPLY_HERE.txt"), url).unwrap();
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
    async fn tracker_status_refreshes_csv_after_request_cancellation() {
        let f = fixture(&[("cancelled_request", "pending")]);
        let (entered, release) = arm_app_gate(&BEFORE_TRACKER_COMMIT_GATES, "cancelled_request");
        let request = tokio::spawn(post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"app_id": "cancelled_request", "status": "failed"}),
        ));
        wait_gate(entered).await;
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        let tracker = f.dir.path().join("tracker.csv");
        let refreshed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !fs::read_to_string(&tracker).is_ok_and(|csv| csv.contains(",failed,")) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(app_status(&f, "cancelled_request"), "failed");
        assert!(
            refreshed.is_ok(),
            "CSV did not reflect the committed status"
        );
    }

    #[tokio::test]
    async fn batch_apply_rejects_applied_apps_even_if_status_changes_during_check() {
        let f = fixture(&[("done", "applied"), ("later", "pending")]);
        let db = &f.db;
        let response = batch_apply_with(
            test_app_state(f.dir.path(), db),
            json!({"app_ids": ["done", "later"]}),
            |url| async move {
                assert!(url.ends_with("/later"), "{url}");
                get_connection(Some(db))
                    .unwrap()
                    .execute(
                        "UPDATE applications SET status = 'applied' WHERE id = 'later'",
                        [],
                    )
                    .unwrap();
                (true, String::new())
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            get_automation_funnel(Some(db))
                .unwrap()
                .values()
                .sum::<i64>(),
            0
        );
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
        assert_eq!(
            get_automation_funnel(Some(&f.db))
                .unwrap()
                .values()
                .sum::<i64>(),
            2
        );

        // Nothing new is left, so a second click queues nothing and says so.
        let response = batch_apply_with(state, payload, checker).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    async fn get_json(router: Router, uri: &str) -> (StatusCode, Value) {
        use tower::ServiceExt as _;
        let resp = router
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .header("host", "localhost:8000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn api_stats_includes_distinct_folder_only_records_without_double_counting_overlaps() {
        let f = fixture(&[("overlap", "applied"), ("pending_gh", "pending")]);
        // Give each SQLite row a distinct platform so per-platform counts are unambiguous.
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET platform = 'LinkedIn' WHERE id = 'overlap'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET platform = 'Greenhouse' WHERE id = 'pending_gh'",
            [],
        )
        .unwrap();
        drop(conn);

        // Create an overlapping applied folder for `overlap` (must NOT double-count)
        let overlap_dir = f.dir.path().join("output/applied/overlap");
        fs::create_dir_all(&overlap_dir).unwrap();
        fs::write(
            overlap_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/overlap",
        )
        .unwrap();

        // Create a distinct folder-only applied record not in SQLite (MUST be counted once)
        let folder_only_dir = f.dir.path().join("output/applied/FolderOnly_SRE_1");
        fs::create_dir_all(&folder_only_dir).unwrap();
        fs::write(
            folder_only_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/folder-only-1",
        )
        .unwrap();

        let (status, stats) = get_json(f.router.clone(), "/api/stats").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stats["tracker"]["total_records"], 3);
        assert_eq!(stats["tracker"]["applied"], 2);
        assert_eq!(stats["tracker"]["platforms"]["LinkedIn"], 1);
        assert_eq!(stats["tracker"]["platforms"]["Greenhouse"], 1);
        assert_eq!(stats["tracker"]["platforms"]["Generic"], 1);
    }

    #[tokio::test]
    async fn regenerate_cv_returns_cv_filename_and_url_in_state_output_dir() {
        let f = fixture(&[("regen_app", "pending")]);
        fs::create_dir_all(f.dir.path().join("data")).unwrap();
        fs::write(
            f.dir.path().join("data/master_resume.json"),
            include_str!("../../../data/master_resume.example.json"),
        )
        .unwrap();
        let regen_url = get_application("regen_app", Some(&f.db))
            .unwrap()
            .unwrap()
            .job_url;
        let app_dir = f.dir.path().join("output/applications/regen_app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("APPLY_HERE.txt"), &regen_url).unwrap();
        fs::write(app_dir.join("cover_letter.txt"), "Keep my cover letter").unwrap();

        let (status, body) = post_json(
            f.router.clone(),
            "/api/applications/regen_app/regenerate-cv",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let cv_filename = body["cv_filename"].as_str().unwrap_or("");
        let cv_pdf_url = body["cv_pdf_url"].as_str().unwrap_or("");
        assert!(!cv_filename.is_empty(), "missing cv_filename: {body}");
        assert_eq!(
            cv_pdf_url,
            format!("/files/applications/regen_app/{cv_filename}")
        );
        assert!(app_dir.join(cv_filename).is_file());

        let (detail_status, detail) =
            get_json(f.router.clone(), "/api/applications/regen_app").await;
        assert_eq!(detail_status, StatusCode::OK);
        assert_eq!(detail["cv_filename"], cv_filename);
        assert_eq!(detail["cv_pdf_url"], cv_pdf_url);
        assert_eq!(detail["cover_letter"], "Keep my cover letter");
    }

    #[tokio::test]
    async fn prune_by_region_preserves_existing_notes() {
        let f = fixture(&[("austin_notes", "pending")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET notes = 'Referred by hiring manager' WHERE id = 'austin_notes'",
            [],
        )
        .unwrap();
        drop(conn);

        let folder = f.dir.path().join("output/applications/austin_notes");
        fs::create_dir_all(&folder).unwrap();
        let url = get_application("austin_notes", Some(&f.db))
            .unwrap()
            .unwrap()
            .job_url;
        fs::write(folder.join("APPLY_HERE.txt"), url).unwrap();
        fs::write(
            folder.join("tailored_resume.json"),
            json!({"job_location": "Austin, TX"}).to_string(),
        )
        .unwrap();

        let (status, body) = post_json(
            f.router.clone(),
            "/api/applications/prune-by-region",
            json!({"region": "EMEA", "strict": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["pruned_count"], 1);
        let app = get_application("austin_notes", Some(&f.db))
            .unwrap()
            .unwrap();
        assert_eq!(app.status, "skipped");
        assert!(
            app.notes.contains("Referred by hiring manager"),
            "existing notes were overwritten: {}",
            app.notes
        );
        assert!(
            app.notes
                .contains("Pruned non-matching region (EMEA): Austin, TX"),
            "prune reason missing: {}",
            app.notes
        );
    }

    #[test]
    fn compose_initializes_ntfy_volume_ownership_for_non_root_uid() {
        let compose = include_str!("../../../compose.yaml");
        let ntfy_init_section = compose
            .split("  ntfy-init:")
            .nth(1)
            .and_then(|rest| rest.split("\n  ntfy:").next())
            .expect("compose.yaml should define an ntfy-init service before ntfy");
        assert!(
            ntfy_init_section.contains("read_only: true"),
            "ntfy-init should run with a read-only root filesystem"
        );
        assert!(
            ntfy_init_section.contains("-L"),
            "ntfy-init should refuse symlinks before modifying ownership"
        );
        assert!(
            ntfy_init_section.contains("chown -Rh 10001:10001")
                || ntfy_init_section.contains("chown -h 10001:10001"),
            "ntfy-init should use non-dereferencing chown for uid 10001"
        );
        assert!(
            ntfy_init_section.contains("symlinks=\"$$(find ")
                && ntfy_init_section.contains("if [ -n \"$$symlinks\" ]; then"),
            "ntfy-init should assign find output standalone so sh -e exits on scan failure"
        );
        assert!(
            compose.contains("service_completed_successfully"),
            "ntfy should wait for ntfy-init completion"
        );
    }

    #[tokio::test]
    async fn regenerate_cv_does_not_overwrite_another_applications_shared_folder() {
        let f = fixture(&[("applied_app", "applied"), ("pending_app", "pending")]);
        fs::create_dir_all(f.dir.path().join("data")).unwrap();
        fs::write(
            f.dir.path().join("data/master_resume.json"),
            include_str!("../../../data/master_resume.example.json"),
        )
        .unwrap();

        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'Shared_Acme', job_url = 'https://example.test/jobs/applied', cv_filename = 'CV_Applied.pdf' WHERE id = 'applied_app'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'Shared_Acme', job_url = 'https://example.test/jobs/pending' WHERE id = 'pending_app'",
            [],
        )
        .unwrap();
        drop(conn);

        let applied_dir = f.dir.path().join("output/applied/Shared_Acme");
        fs::create_dir_all(&applied_dir).unwrap();
        fs::write(
            applied_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/applied",
        )
        .unwrap();
        fs::write(applied_dir.join("CV_Applied.pdf"), b"ORIGINAL_APPLIED_PDF").unwrap();

        let (status, body) = post_json(
            f.router.clone(),
            "/api/applications/pending_app/regenerate-cv",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // The applied application's shared folder must remain completely untouched.
        assert_eq!(
            fs::read_to_string(applied_dir.join("APPLY_HERE.txt")).unwrap(),
            "https://example.test/jobs/applied"
        );
        assert_eq!(
            fs::read(applied_dir.join("CV_Applied.pdf")).unwrap(),
            b"ORIGINAL_APPLIED_PDF"
        );

        // The pending application must be placed in a disambiguated folder in output/applications.
        let pending = get_application("pending_app", Some(&f.db))
            .unwrap()
            .unwrap();
        assert_ne!(pending.folder_name, "Shared_Acme");
        let pending_dir = f
            .dir
            .path()
            .join("output/applications")
            .join(&pending.folder_name);
        assert!(pending_dir.join(&pending.cv_filename).is_file());
        assert_eq!(
            fs::read_to_string(pending_dir.join("APPLY_HERE.txt")).unwrap(),
            "https://example.test/jobs/pending"
        );
        assert_eq!(
            body["cv_pdf_url"],
            format!(
                "/files/applications/{}/{}",
                pending.folder_name, pending.cv_filename
            )
        );
    }

    #[tokio::test]
    async fn api_stats_deduplicates_applied_count_when_sqlite_has_zero_applied_rows() {
        let f = fixture(&[("owned_pending", "pending")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/jobs/owned' WHERE id = 'owned_pending'",
            [],
        )
        .unwrap();
        drop(conn);

        // Owned by a pending SQLite row (not an applied folder-only record).
        let owned_dir = f.dir.path().join("output/applied/owned_pending");
        fs::create_dir_all(&owned_dir).unwrap();
        fs::write(
            owned_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/owned",
        )
        .unwrap();

        // Markerless empty directory (not a valid applied package).
        fs::create_dir_all(f.dir.path().join("output/applied/empty_dir")).unwrap();

        // One genuine unowned applied folder.
        let unowned_dir = f.dir.path().join("output/applied/Unowned_Role_1");
        fs::create_dir_all(&unowned_dir).unwrap();
        fs::write(
            unowned_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/unowned",
        )
        .unwrap();

        let (status, stats) = get_json(f.router.clone(), "/api/stats").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stats["applied"], 1);
        assert_eq!(stats["applied_folders"], 1);
        assert_eq!(stats["tracker"]["applied"], 1);
        assert_eq!(stats["tracker"]["total_records"], 2);
    }

    #[test]
    fn prune_pending_application_is_conditional_and_appends_current_notes() {
        let f = fixture(&[("concurrent", "pending"), ("already_applied", "applied")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET notes = 'initial + concurrent' WHERE id = 'concurrent'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET notes = 'done' WHERE id = 'already_applied'",
            [],
        )
        .unwrap();

        let changed_applied = prune_pending_application(
            &conn,
            "already_applied",
            "Pruned non-matching region (EMEA): Austin, TX",
        )
        .unwrap();
        assert!(!changed_applied);
        assert_eq!(app_status(&f, "already_applied"), "applied");

        let changed_pending = prune_pending_application(
            &conn,
            "concurrent",
            "Pruned non-matching region (EMEA): Austin, TX",
        )
        .unwrap();
        assert!(changed_pending);
        let row = get_application("concurrent", Some(&f.db)).unwrap().unwrap();
        assert_eq!(row.status, "skipped");
        assert_eq!(
            row.notes,
            "initial + concurrent\nPruned non-matching region (EMEA): Austin, TX"
        );
    }

    #[tokio::test]
    async fn detail_get_and_cover_letter_save_stay_isolated_on_shared_folder() {
        let f = fixture(&[("app_a", "pending"), ("app_b", "applied")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'Shared_Acme', job_url = 'https://example.test/jobs/a', cv_filename = 'CV_Shared.pdf' WHERE id = 'app_a'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'Shared_Acme', job_url = 'https://example.test/jobs/b', cv_filename = 'CV_Shared.pdf' WHERE id = 'app_b'",
            [],
        )
        .unwrap();
        drop(conn);

        let shared_dir = f.dir.path().join("output/applications/Shared_Acme");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::write(
            shared_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/b",
        )
        .unwrap();
        fs::write(shared_dir.join("CV_Shared.pdf"), b"PDF_B").unwrap();
        fs::write(shared_dir.join("cover_letter.txt"), "Letter B").unwrap();

        let (status_a, detail_a) = get_json(f.router.clone(), "/api/applications/app_a").await;
        assert_eq!(status_a, StatusCode::OK);
        assert_eq!(detail_a["has_artifacts"], false);
        assert_eq!(detail_a["cv_filename"], "");
        assert_eq!(detail_a["cv_pdf_url"], "");
        assert_eq!(detail_a["cover_letter"], "");

        let (status_b, detail_b) = get_json(f.router.clone(), "/api/applications/app_b").await;
        assert_eq!(status_b, StatusCode::OK);
        assert_eq!(detail_b["cv_filename"], "CV_Shared.pdf");
        assert_eq!(
            detail_b["cv_pdf_url"],
            "/files/applications/Shared_Acme/CV_Shared.pdf"
        );
        assert_eq!(detail_b["cover_letter"], "Letter B");

        let (save_status, save_body) = post_json(
            f.router.clone(),
            "/api/applications/app_a/update-cover-letter",
            json!({"cover_letter": "Letter A"}),
        )
        .await;
        assert_eq!(save_status, StatusCode::OK, "{save_body}");

        assert_eq!(
            fs::read_to_string(shared_dir.join("cover_letter.txt")).unwrap(),
            "Letter B"
        );
        let row_a = get_application("app_a", Some(&f.db)).unwrap().unwrap();
        assert_ne!(row_a.folder_name, "Shared_Acme");

        let (status_a_after, detail_a_after) =
            get_json(f.router.clone(), "/api/applications/app_a").await;
        assert_eq!(status_a_after, StatusCode::OK);
        assert_eq!(detail_a_after["cover_letter"], "Letter A");

        let (status_b_after, detail_b_after) =
            get_json(f.router.clone(), "/api/applications/app_b").await;
        assert_eq!(status_b_after, StatusCode::OK);
        assert_eq!(detail_b_after["cover_letter"], "Letter B");
    }

    #[tokio::test]
    async fn regenerate_cv_and_prune_by_region_return_500_on_sqlite_write_failure() {
        let f_regen = fixture(&[("regen_fail", "pending")]);
        fs::create_dir_all(f_regen.dir.path().join("data")).unwrap();
        fs::write(
            f_regen.dir.path().join("data/master_resume.json"),
            include_str!("../../../data/master_resume.example.json"),
        )
        .unwrap();
        let conn = get_connection(Some(&f_regen.db)).unwrap();
        conn.execute(
            "CREATE TRIGGER fail_regen_update BEFORE UPDATE ON applications BEGIN SELECT RAISE(ABORT, 'forced regen update failure'); END;",
            [],
        )
        .unwrap();
        drop(conn);

        let (regen_status, _) = post_json(
            f_regen.router.clone(),
            "/api/applications/regen_fail/regenerate-cv",
            json!({}),
        )
        .await;
        assert_eq!(regen_status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!f_regen
            .dir
            .path()
            .join("output/applications/regen_fail")
            .exists());
        drop(f_regen);

        let f_prune = fixture(&[("prune_ok", "pending"), ("prune_fail", "pending")]);
        for id in ["prune_ok", "prune_fail"] {
            let folder = f_prune.dir.path().join("output/applications").join(id);
            fs::create_dir_all(&folder).unwrap();
            let url = get_application(id, Some(&f_prune.db))
                .unwrap()
                .unwrap()
                .job_url;
            fs::write(folder.join("APPLY_HERE.txt"), url).unwrap();
            fs::write(
                folder.join("tailored_resume.json"),
                json!({"job_location": "Austin, TX"}).to_string(),
            )
            .unwrap();
        }
        let conn = get_connection(Some(&f_prune.db)).unwrap();
        conn.execute(
            "CREATE TRIGGER fail_prune_update BEFORE UPDATE ON applications WHEN NEW.id = 'prune_fail' BEGIN SELECT RAISE(ABORT, 'forced prune update failure'); END;",
            [],
        )
        .unwrap();
        drop(conn);

        let (prune_status, _) = post_json(
            f_prune.router.clone(),
            "/api/applications/prune-by-region",
            json!({"region": "EMEA", "strict": true}),
        )
        .await;
        assert_eq!(prune_status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(app_status(&f_prune, "prune_ok"), "pending");
        assert_eq!(app_status(&f_prune, "prune_fail"), "pending");
    }

    #[tokio::test]
    async fn shared_folder_isolates_list_files_prune_and_dismiss() {
        let f = fixture(&[("app_a", "pending"), ("app_b", "pending")]);
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'Shared', job_url = 'https://example.test/jobs/a', cv_filename = 'CV_Shared.pdf' WHERE id = 'app_a'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = 'Shared', job_url = 'https://example.test/jobs/b', cv_filename = 'CV_Shared.pdf' WHERE id = 'app_b'",
            [],
        )
        .unwrap();
        drop(conn);

        let shared_dir = f.dir.path().join("output/applications/Shared");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::write(
            shared_dir.join("APPLY_HERE.txt"),
            "https://example.test/jobs/b",
        )
        .unwrap();
        fs::write(shared_dir.join("CV_Shared.pdf"), b"%PDF-B").unwrap();
        fs::write(shared_dir.join("cover_letter.txt"), "Letter B").unwrap();
        fs::write(
            shared_dir.join("tailored_resume.json"),
            json!({"job_location": "Austin, TX"}).to_string(),
        )
        .unwrap();

        // List must not expose B's artifacts or folder name on A.
        let (list_status, list_body) =
            get_json(f.router.clone(), "/api/applications?filter=all").await;
        assert_eq!(list_status, StatusCode::OK);
        let items = list_body["items"].as_array().unwrap();
        let item_a = items.iter().find(|i| i["id"] == "app_a").unwrap();
        let item_b = items.iter().find(|i| i["id"] == "app_b").unwrap();
        assert_eq!(item_a["has_artifacts"], false);
        assert_eq!(item_a["pdf_url"], "");
        assert_eq!(item_a["cover_letter_preview"], "");
        assert_eq!(item_a["folder_name"], "");
        assert_eq!(item_b["has_artifacts"], true);
        assert_eq!(
            item_b["pdf_url"],
            "/files/applications/Shared/CV_Shared.pdf"
        );
        assert_eq!(item_b["cover_letter_preview"], "Letter B...");
        assert_eq!(item_b["folder_name"], "Shared");

        // ID-based file lookup must not serve B's file through A's ID.
        let send = |method: &str, uri: &str| {
            let router = f.router.clone();
            let req = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "localhost:8000")
                .body(axum::body::Body::empty())
                .unwrap();
            async move {
                let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, bytes)
            }
        };
        let (file_a_status, _) = send("GET", "/files/by-id/app_a/CV_Shared.pdf").await;
        assert_eq!(file_a_status, StatusCode::NOT_FOUND);
        let (file_b_status, file_b_bytes) = send("GET", "/files/by-id/app_b/CV_Shared.pdf").await;
        assert_eq!(file_b_status, StatusCode::OK);
        assert_eq!(file_b_bytes.as_ref(), b"%PDF-B");

        // Region prune must skip B (Austin, TX) and keep A pending.
        let (prune_status, prune_body) = post_json(
            f.router.clone(),
            "/api/applications/prune-by-region",
            json!({"region": "EMEA", "strict": true}),
        )
        .await;
        assert_eq!(prune_status, StatusCode::OK);
        assert_eq!(prune_body["pruned_count"], 1);
        assert_eq!(app_status(&f, "app_a"), "pending");
        assert_eq!(app_status(&f, "app_b"), "skipped");

        // Dismissing A must keep B's Shared folder intact; dismissing B removes it.
        let (del_a_status, _) = send("DELETE", "/api/applications/app_a").await;
        assert_eq!(del_a_status, StatusCode::OK);
        assert_eq!(app_status(&f, "app_a"), "dismissed");
        assert_eq!(
            fs::read(shared_dir.join("CV_Shared.pdf")).unwrap(),
            b"%PDF-B"
        );
        assert_eq!(
            fs::read_to_string(shared_dir.join("APPLY_HERE.txt")).unwrap(),
            "https://example.test/jobs/b"
        );

        let (del_b_status, _) = send("DELETE", "/api/applications/app_b").await;
        assert_eq!(del_b_status, StatusCode::OK);
        assert_eq!(app_status(&f, "app_b"), "dismissed");
        assert!(!shared_dir.exists());
    }

    #[tokio::test]
    async fn regenerate_cv_sqlite_failure_preserves_existing_package_files() {
        let f = fixture(&[("regen_existing", "pending")]);
        fs::create_dir_all(f.dir.path().join("data")).unwrap();
        fs::write(
            f.dir.path().join("data/master_resume.json"),
            include_str!("../../../data/master_resume.example.json"),
        )
        .unwrap();
        let app = get_application("regen_existing", Some(&f.db))
            .unwrap()
            .unwrap();
        let output_dir = f.dir.path().join("output");
        let pkg_dir = output_dir.join("applications/regen_existing");
        fs::create_dir_all(&pkg_dir).unwrap();
        let orig_pdf = b"%PDF-ORIGINAL-BYTES";
        let orig_json = br#"{"original":true,"job_location":"Berlin"}"#;
        let orig_letter = b"Original letter";
        fs::write(pkg_dir.join("APPLY_HERE.txt"), &app.job_url).unwrap();
        fs::write(pkg_dir.join("CV_Example.pdf"), orig_pdf).unwrap();
        fs::write(pkg_dir.join("tailored_resume.json"), orig_json).unwrap();
        fs::write(pkg_dir.join("cover_letter.txt"), orig_letter).unwrap();

        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET cv_filename = 'CV_Example.pdf' WHERE id = 'regen_existing'",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TRIGGER fail_existing_regen BEFORE UPDATE ON applications BEGIN SELECT RAISE(ABORT, 'forced regen failure'); END;",
            [],
        )
        .unwrap();
        drop(conn);

        let has_staging = || {
            fs::read_dir(&output_dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".regen-stage-"))
        };

        let (fail_status, _) = post_json(
            f.router.clone(),
            "/api/applications/regen_existing/regenerate-cv",
            json!({}),
        )
        .await;
        assert_eq!(fail_status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(fs::read(pkg_dir.join("CV_Example.pdf")).unwrap(), orig_pdf);
        assert_eq!(
            fs::read(pkg_dir.join("tailored_resume.json")).unwrap(),
            orig_json
        );
        assert_eq!(
            fs::read(pkg_dir.join("cover_letter.txt")).unwrap(),
            orig_letter
        );
        assert_eq!(
            fs::read_to_string(pkg_dir.join("APPLY_HERE.txt")).unwrap(),
            app.job_url
        );
        assert!(!has_staging(), "staging dir must be cleaned up on failure");

        // Once the DB accepts writes, regeneration publishes to the live folder and cleans staging.
        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute("DROP TRIGGER fail_existing_regen;", [])
            .unwrap();
        drop(conn);

        let (ok_status, ok_body) = post_json(
            f.router.clone(),
            "/api/applications/regen_existing/regenerate-cv",
            json!({}),
        )
        .await;
        assert_eq!(ok_status, StatusCode::OK, "{ok_body}");
        assert_eq!(
            ok_body["pdf_path"].as_str().unwrap(),
            pkg_dir.join("CV_Example.pdf").to_str().unwrap()
        );
        let new_pdf = fs::read(pkg_dir.join("CV_Example.pdf")).unwrap();
        assert!(new_pdf.starts_with(b"%PDF"));
        assert_ne!(new_pdf.as_slice(), orig_pdf);
        assert!(!has_staging(), "staging dir must be cleaned up on success");

        // Also verify post-install rollback (used on COMMIT failure) restores replaced
        // files, removes newly added files, and keeps a concurrently saved cover letter.
        let stage = tempfile::tempdir_in(&output_dir).unwrap();
        let gen = stage.path().join("new");
        let bak = stage.path().join("backup");
        fs::create_dir(&gen).unwrap();
        fs::create_dir(&bak).unwrap();
        fs::write(gen.join("CV_Example.pdf"), b"%PDF-REPLACEMENT").unwrap();
        fs::write(gen.join("CV_Extra.pdf"), b"%PDF-EXTRA").unwrap();
        fs::write(gen.join("cover_letter.txt"), b"Stale generated letter").unwrap();
        fs::write(pkg_dir.join("cover_letter.txt"), b"Concurrent saved letter").unwrap();
        let mut publish = StagedPublish {
            folder: pkg_dir.clone(),
            created_new: false,
            installed: Vec::new(),
        };
        let kept = publish
            .install_from(
                &gen,
                &bak,
                CoverLetterBaseline::ExactBytes(Some(orig_letter)),
            )
            .unwrap();
        assert!(kept);
        assert_eq!(
            fs::read(pkg_dir.join("cover_letter.txt")).unwrap(),
            b"Concurrent saved letter"
        );
        publish.rollback().unwrap();
        assert_eq!(fs::read(pkg_dir.join("CV_Example.pdf")).unwrap(), new_pdf);
        assert!(!pkg_dir.join("CV_Extra.pdf").exists());
    }

    fn arm_app_gate(
        gates: &Mutex<Option<HashMap<String, CleanupGate>>>,
        id: &str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let ((etx, erx), (rtx, rrx)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        gates
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(id.into(), (etx, rrx));
        (erx, rtx)
    }

    async fn wait_gate(rx: std::sync::mpsc::Receiver<()>) {
        tokio::task::spawn_blocking(move || rx.recv_timeout(std::time::Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("reached gate");
    }

    async fn send_req(router: &Router, method: &str, uri: &str) -> (StatusCode, Vec<u8>) {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost:8000")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router.clone(), req)
            .await
            .unwrap();
        let status = resp.status();
        (
            status,
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
    }

    #[tokio::test]
    async fn update_status_by_app_id_isolates_url_variants_and_dismissed_sibling() {
        let f = fixture(&[
            ("var_a", "pending"),
            ("var_b", "pending"),
            ("var_d", "dismissed"),
        ]);
        let conn = get_connection(Some(&f.db)).unwrap();
        for (id, q) in [
            ("var_a", "ref=a"),
            ("var_b", "ref=b"),
            ("var_d", "utm_source=c"),
        ] {
            let url = format!("https://example.test/job?{q}");
            conn.execute(
                "UPDATE applications SET job_url = ?1 WHERE id = ?2",
                [&url, id],
            )
            .unwrap();
        }
        drop(conn);
        let (st, _) = post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"app_id": "var_a", "job_url": "https://example.test/job?ref=a", "status": "interviewing", "notes": ""}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            (
                app_status(&f, "var_a").as_str(),
                app_status(&f, "var_b").as_str(),
                app_status(&f, "var_d").as_str()
            ),
            ("interviewing", "pending", "dismissed")
        );
    }

    #[tokio::test]
    async fn regenerate_cv_preserves_letter_saved_before_server_captures_baseline() {
        let f = fixture(&[("regen_race", "pending")]);
        fs::create_dir_all(f.dir.path().join("data")).unwrap();
        fs::write(
            f.dir.path().join("data/master_resume.json"),
            include_str!("../../../data/master_resume.example.json"),
        )
        .unwrap();
        let pkg = f.dir.path().join("output/applications/regen_race");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("APPLY_HERE.txt"),
            get_application("regen_race", Some(&f.db))
                .unwrap()
                .unwrap()
                .job_url,
        )
        .unwrap();
        fs::write(pkg.join("cover_letter.txt"), "Initial letter\n").unwrap();

        let (enter_rx, rel_tx) = arm_app_gate(&BEFORE_REGEN_BASELINE_GATES, "regen_race");
        REGEN_TEST_COVER_LETTERS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert("regen_race".into(), "Generated".into());
        let router = f.router.clone();
        let task = tokio::spawn(async move {
            post_json(
                router,
                "/api/applications/regen_race/regenerate-cv",
                json!({"expected_cover_letter": "Initial letter"}),
            )
            .await
        });
        wait_gate(enter_rx).await;
        assert_eq!(
            post_json(
                f.router.clone(),
                "/api/applications/regen_race/update-cover-letter",
                json!({"cover_letter": "Saved early"})
            )
            .await
            .0,
            StatusCode::OK
        );
        let _ = rel_tx.send(());
        let (st, body) = task.await.unwrap();
        assert_eq!(
            (st, body["cover_letter"].as_str()),
            (StatusCode::OK, Some(""))
        );
        assert_eq!(
            fs::read_to_string(pkg.join("cover_letter.txt")).unwrap(),
            "Saved early"
        );

        REGEN_TEST_COVER_LETTERS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert("regen_race".into(), "Fresh".into());
        let (st, body) = post_json(
            f.router.clone(),
            "/api/applications/regen_race/regenerate-cv",
            json!({"expected_cover_letter": "Saved early"}),
        )
        .await;
        assert_eq!(
            (st, body["cover_letter"].as_str()),
            (StatusCode::OK, Some("Fresh"))
        );
        assert_eq!(
            fs::read_to_string(pkg.join("cover_letter.txt")).unwrap(),
            "Fresh"
        );
    }

    #[tokio::test]
    async fn files_and_diagnostics_separate_id_and_folder_lookups_across_roots() {
        let f = fixture(&[
            ("app_a", "applied"),
            ("app_q", "pending"),
            ("Shared", "pending"),
        ]);
        let conn = get_connection(Some(&f.db)).unwrap();
        for (id, u) in [
            ("app_a", "https://example.test/a"),
            ("app_q", "https://example.test/q"),
            ("Shared", "https://example.test/u"),
        ] {
            conn.execute(
                "UPDATE applications SET folder_name = 'Shared', job_url = ?1 WHERE id = ?2",
                [u, id],
            )
            .unwrap();
        }
        drop(conn);
        for (root, u, tag, pdf) in [
            ("applied", "https://example.test/a", "applied", b"%PDF-A"),
            (
                "applications",
                "https://example.test/q",
                "queued",
                b"%PDF-Q",
            ),
        ] {
            let d = f.dir.path().join("output").join(root).join("Shared");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("APPLY_HERE.txt"), u).unwrap();
            fs::write(d.join("CV.pdf"), pdf).unwrap();
            fs::write(
                d.join("diagnostics.json"),
                format!(r#"{{"owner":"{tag}"}}"#),
            )
            .unwrap();
        }
        let (sa, ba) = get_json(f.router.clone(), "/api/applications/app_a/diagnostics").await;
        let (sq, bq) = get_json(f.router.clone(), "/api/applications/app_q/diagnostics").await;
        assert_eq!(
            (sa, ba["diagnostics"]["owner"].as_str()),
            (StatusCode::OK, Some("applied"))
        );
        assert_eq!(
            (sq, bq["diagnostics"]["owner"].as_str()),
            (StatusCode::OK, Some("queued"))
        );
        assert_eq!(
            get_json(f.router.clone(), "/api/applications/Shared/diagnostics")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get_json(f.router.clone(), "/api/folders/applied/Shared/diagnostics")
                .await
                .1["diagnostics"]["owner"],
            "applied"
        );
        assert_eq!(
            get_json(
                f.router.clone(),
                "/api/folders/applications/Shared/diagnostics"
            )
            .await
            .1["diagnostics"]["owner"],
            "queued"
        );

        assert_eq!(
            send_req(&f.router, "GET", "/files/by-id/app_a/CV.pdf").await,
            (StatusCode::OK, b"%PDF-A".to_vec())
        );
        assert_eq!(
            send_req(&f.router, "GET", "/files/by-id/app_q/CV.pdf").await,
            (StatusCode::OK, b"%PDF-Q".to_vec())
        );
        assert_eq!(
            send_req(&f.router, "GET", "/files/by-id/Shared/CV.pdf")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send_req(&f.router, "GET", "/files/applied/Shared/CV.pdf").await,
            (StatusCode::OK, b"%PDF-A".to_vec())
        );
        assert_eq!(
            send_req(&f.router, "GET", "/files/applications/Shared/CV.pdf").await,
            (StatusCode::OK, b"%PDF-Q".to_vec())
        );
    }

    #[tokio::test]
    async fn cover_letter_save_rechecks_row_under_lock_and_restores_on_db_failure() {
        let f = fixture(&[
            ("cl_dis", "pending"),
            ("cl_url", "pending"),
            ("cl_fail", "pending"),
        ]);
        let out = f.dir.path().join("output");
        for id in ["cl_dis", "cl_url", "cl_fail"] {
            let d = out.join("applications").join(id);
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join("APPLY_HERE.txt"),
                get_application(id, Some(&f.db)).unwrap().unwrap().job_url,
            )
            .unwrap();
            fs::write(d.join("cover_letter.txt"), "Original").unwrap();
        }
        let (erx, rtx) = arm_app_gate(&BEFORE_COVER_SAVE_LOCK_GATES, "cl_dis");
        let r = f.router.clone();
        let t1 = tokio::spawn(async move {
            post_json(
                r,
                "/api/applications/cl_dis/update-cover-letter",
                json!({"cover_letter": "No"}),
            )
            .await
        });
        wait_gate(erx).await;
        assert_eq!(
            send_req(&f.router, "DELETE", "/api/applications/cl_dis")
                .await
                .0,
            StatusCode::OK
        );
        let _ = rtx.send(());
        assert_eq!(t1.await.unwrap().0, StatusCode::CONFLICT);
        assert!(!out.join("applications/cl_dis").exists());

        let (erx, rtx) = arm_app_gate(&BEFORE_COVER_SAVE_LOCK_GATES, "cl_url");
        let r = f.router.clone();
        let t2 = tokio::spawn(async move {
            post_json(
                r,
                "/api/applications/cl_url/update-cover-letter",
                json!({"cover_letter": "No"}),
            )
            .await
        });
        wait_gate(erx).await;
        get_connection(Some(&f.db)).unwrap().execute("UPDATE applications SET job_url = 'https://example.test/changed' WHERE id = 'cl_url'", []).unwrap();
        let _ = rtx.send(());
        assert_eq!(t2.await.unwrap().0, StatusCode::CONFLICT);
        assert_eq!(
            fs::read_to_string(out.join("applications/cl_url/cover_letter.txt")).unwrap(),
            "Original"
        );

        let conn = get_connection(Some(&f.db)).unwrap();
        conn.execute(
            "UPDATE applications SET folder_name = '' WHERE id = 'cl_fail'",
            [],
        )
        .unwrap();
        conn.execute("CREATE TRIGGER fail_cl BEFORE UPDATE ON applications WHEN NEW.id = 'cl_fail' BEGIN SELECT RAISE(ABORT, 'fail'); END;", []).unwrap();
        drop(conn);
        assert_eq!(
            post_json(
                f.router.clone(),
                "/api/applications/cl_fail/update-cover-letter",
                json!({"cover_letter": "No"})
            )
            .await
            .0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            fs::read_to_string(out.join("applications/cl_fail/cover_letter.txt")).unwrap(),
            "Original"
        );
        assert!(!fs::read_dir(&out)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".cover-stage-")));
    }

    #[tokio::test]
    async fn publish_rejects_ambiguous_identical_job_url_without_orphan_folders() {
        let f = fixture(&[
            ("dup_a", "pending"),
            ("dup_b", "pending"),
            ("race_a", "pending"),
        ]);
        let out = f.dir.path().join("output");
        let apps_dir = out.join("applications");
        fs::create_dir_all(f.dir.path().join("data")).unwrap();
        fs::write(
            f.dir.path().join("data/master_resume.json"),
            include_str!("../../../data/master_resume.example.json"),
        )
        .unwrap();
        let conn = get_connection(Some(&f.db)).unwrap();
        for id in ["dup_a", "dup_b"] {
            conn.execute(
                "UPDATE applications SET job_url = 'https://example.test/jobs/same', folder_name = ?1 WHERE id = ?1",
                [id],
            )
            .unwrap();
            let d = apps_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("APPLY_HERE.txt"), "https://example.test/jobs/same").unwrap();
            fs::write(d.join("cover_letter.txt"), "Before").unwrap();
        }
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/jobs/race', folder_name = 'race_a' WHERE id = 'race_a'",
            [],
        )
        .unwrap();
        drop(conn);

        let list_names = |dir: &Path| -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let has_stage = |prefix: &str| list_names(&out).iter().any(|n| n.starts_with(prefix));
        let before_apps = list_names(&apps_dir);

        let (save_st, _) = post_json(
            f.router.clone(),
            "/api/applications/dup_a/update-cover-letter",
            json!({"cover_letter": "Lost letter"}),
        )
        .await;
        assert_eq!(save_st, StatusCode::CONFLICT);
        assert_eq!(list_names(&apps_dir), before_apps);
        assert!(!has_stage(".cover-stage-"));
        assert_eq!(
            fs::read_to_string(apps_dir.join("dup_a/cover_letter.txt")).unwrap(),
            "Before"
        );
        let row_a = get_application("dup_a", Some(&f.db)).unwrap().unwrap();
        assert_eq!(row_a.folder_name, "dup_a");
        let (det_st, det) = get_json(f.router.clone(), "/api/applications/dup_a").await;
        assert_eq!(
            (det_st, det["cover_letter"].as_str()),
            (StatusCode::OK, Some(""))
        );

        let orig_cv = row_a.cv_filename.clone();
        let (regen_st, _) = post_json(
            f.router.clone(),
            "/api/applications/dup_a/regenerate-cv",
            json!({}),
        )
        .await;
        assert_eq!(regen_st, StatusCode::CONFLICT);
        assert_eq!(list_names(&apps_dir), before_apps);
        assert!(!has_stage(".regen-stage-"));
        let row_a = get_application("dup_a", Some(&f.db)).unwrap().unwrap();
        assert_eq!(
            (row_a.folder_name, row_a.cv_filename),
            ("dup_a".into(), orig_cv)
        );

        // A concurrent duplicate inserted before the publish lock must also yield 409.
        let (erx, rtx) = arm_app_gate(&BEFORE_COVER_SAVE_LOCK_GATES, "race_a");
        let router = f.router.clone();
        let task = tokio::spawn(async move {
            post_json(
                router,
                "/api/applications/race_a/update-cover-letter",
                json!({"cover_letter": "Late dup"}),
            )
            .await
        });
        wait_gate(erx).await;
        let conn = get_connection(Some(&f.db)).unwrap();
        let now = now_local_str();
        conn.execute(
            "INSERT INTO applications (id, company, title, job_url, platform, status, submission_type, folder_name, cv_filename, has_cover_letter, proof_screenshot, notes, has_artifacts, created_at, updated_at)
             VALUES ('race_b', 'Acme', 'SWE', 'https://example.test/jobs/race', 'Generic', 'pending', 'manual', 'race_b', '', 0, '', '', 0, ?1, ?1)",
            [&now],
        )
        .unwrap();
        drop(conn);
        let _ = rtx.send(());
        assert_eq!(task.await.unwrap().0, StatusCode::CONFLICT);
        assert_eq!(list_names(&apps_dir), before_apps);
        assert!(!has_stage(".cover-stage-"));
    }

    #[tokio::test]
    async fn update_status_rejects_malformed_id_ambiguous_url_and_preserves_opaque_id() {
        let f = fixture(&[
            ("one", "pending"),
            ("one ", "pending"),
            ("var_a", "pending"),
            ("var_d", "dismissed"),
            ("solo", "pending"),
        ]);
        let conn = get_connection(Some(&f.db)).unwrap();
        for (id, url) in [
            ("one", "https://example.test/u/1"),
            ("one ", "https://example.test/u/2"),
            ("var_a", "https://example.test/shared?ref=a"),
            ("var_d", "https://example.test/shared?utm_source=d"),
            ("solo", "https://example.test/solo"),
        ] {
            conn.execute(
                "UPDATE applications SET job_url = ?1 WHERE id = ?2",
                [url, id],
            )
            .unwrap();
        }
        drop(conn);

        for bad in [
            json!(""),
            json!("   "),
            Value::Null,
            json!(123),
            json!(true),
            json!([]),
            json!({}),
        ] {
            let (st, _) = post_json(
                f.router.clone(),
                "/api/tracker/update-status",
                json!({"app_id": bad, "job_url": "https://example.test/solo", "status": "applied"}),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "app_id={bad}");
        }
        assert_eq!(app_status(&f, "solo"), "pending");

        for url in [
            "https://example.test/shared",
            "https://example.test/shared?ref=a",
        ] {
            let (st, _) = post_json(
                f.router.clone(),
                "/api/tracker/update-status",
                json!({"job_url": url, "status": "applied"}),
            )
            .await;
            assert_eq!(st, StatusCode::CONFLICT, "url={url}");
        }
        assert_eq!(
            (
                app_status(&f, "var_a").as_str(),
                app_status(&f, "var_d").as_str()
            ),
            ("pending", "dismissed")
        );

        let (st, _) = post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"job_url": "https://example.test/solo", "status": "applied"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(app_status(&f, "solo"), "applied");

        let (st, _) = post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"app_id": "one ", "job_url": "https://example.test/u/2", "status": "interviewing"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            (
                app_status(&f, "one").as_str(),
                app_status(&f, "one ").as_str()
            ),
            ("pending", "interviewing")
        );

        let (st, _) = post_json(
            f.router.clone(),
            "/api/tracker/update-status",
            json!({"app_id": "one  ", "job_url": "https://example.test/u/1", "status": "rejected"}),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(
            RequeueTarget::from_value(&json!({"app_id": "one "}))
                .unwrap()
                .unwrap()
                .app_id,
            "one "
        );
        assert!(RequeueTarget::from_value(&json!({"app_id": "   "})).is_err());
    }
}
