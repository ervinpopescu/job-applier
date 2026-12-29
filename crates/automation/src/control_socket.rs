use crate::auth_manager::{
    check_auth_status, clear_platform_cookies, CookieClearError, PLATFORM_COOKIE_DOMAINS,
};
use anyhow::{bail, Context, Result};
use job_applier_core::locks::{LockError, ProfileOwnershipLock};
use job_applier_core::queue::{get_existing_runtime_control, queue_lock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

pub const DEFAULT_CONTROL_SOCKET_PATH: &str = "/run/job-applier-viewer/control.sock";
pub const MAX_CONTROL_REQUEST_BYTES: usize = 256;
pub const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRequest {
    pub op: String,
    #[serde(default)]
    pub platform: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleared_cookies: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platforms: Option<HashMap<String, Value>>,
}

impl ControlResponse {
    fn err(code: &str, retryable: bool, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            code: Some(code.to_string()),
            retryable: Some(retryable),
            error: Some(message.into()),
            platform: None,
            cleared_cookies: None,
            profile_dir: None,
            platforms: None,
        }
    }
}

pub fn configured_control_socket_path() -> PathBuf {
    std::env::var("RUNTIME_CONTROL_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_CONTROL_SOCKET_PATH))
}

fn validate_platform(raw: &str) -> std::result::Result<(Option<String>, String), &'static str> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("'platform' must not be empty");
    }
    if normalized == "all" {
        return Ok((None, "all".to_string()));
    }
    if PLATFORM_COOKIE_DOMAINS
        .iter()
        .any(|(p, _)| *p == normalized)
    {
        return Ok((Some(normalized.clone()), normalized));
    }
    Err("Unsupported logout platform")
}

fn platform_status_map(profile_dir: &Path) -> (String, HashMap<String, Value>) {
    let auth = check_auth_status(Some(profile_dir));
    let mut platforms = HashMap::new();
    for (name, login_url) in [
        ("linkedin", "https://www.linkedin.com/login"),
        ("bestjobs", "https://www.bestjobs.eu/login"),
        ("ejobs", "https://www.ejobs.ro/login"),
        ("google", "https://accounts.google.com"),
    ] {
        let configured = auth.platforms.get(name).copied().unwrap_or(false);
        platforms.insert(
            name.to_string(),
            json!({
                "configured": configured,
                "login_url": login_url,
                "status": if configured { "logged_in" } else { "not_logged_in" }
            }),
        );
    }
    (auth.profile_dir, platforms)
}

/// Refuses symlinks in any existing ancestor component of `dir`.
fn ensure_no_symlink_ancestors(dir: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    for component in dir.components() {
        current.push(component);
        if matches!(component, Component::RootDir | Component::CurDir) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err).context("inspecting control socket parent component"),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing symlink in control socket parent path {}",
                        current.display()
                    );
                }
            }
        }
    }
    Ok(())
}

/// Decides whether an existing Unix socket file may be removed based on a
/// `UnixStream::connect` probe result. Only `ErrorKind::ConnectionRefused`
/// proves the socket is stale; all other errors preserve the socket file.
fn handle_existing_socket_probe(socket_path: &Path, probe: std::io::Result<()>) -> Result<()> {
    match probe {
        Ok(()) => bail!(
            "control socket {} already has a live listener",
            socket_path.display()
        ),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
            fs::remove_file(socket_path).context("removing stale control socket")
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "probing existing control socket {}; refusing to remove socket on non-refused error",
                socket_path.display()
            )
        }),
    }
}

/// Safely removes a stale Unix domain socket without following symlinks or stealing a live listener.
fn prepare_control_socket_path(socket_path: &Path) -> Result<()> {
    let parent = socket_path
        .parent()
        .context("control socket path has no parent directory")?;
    ensure_no_symlink_ancestors(parent)?;
    fs::create_dir_all(parent)?;
    ensure_no_symlink_ancestors(parent)?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;

    match fs::symlink_metadata(socket_path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).context("inspecting existing control socket path"),
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to follow or remove symlink at control socket path {}",
                    socket_path.display()
                );
            }
            if !meta.file_type().is_socket() {
                bail!(
                    "refusing to overwrite non-socket file at control socket path {}",
                    socket_path.display()
                );
            }
            // Only remove the socket when connect explicitly returns ConnectionRefused.
            let probe = std::os::unix::net::UnixStream::connect(socket_path).map(|_| ());
            handle_existing_socket_probe(socket_path, probe)
        }
    }
}

pub fn bind_control_socket(socket_path: &Path) -> Result<UnixListener> {
    prepare_control_socket_path(socket_path)?;
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("binding control socket {}", socket_path.display()))?;
    // Both web and runtime run as UID/GID 10001:10001; 0600 is the tightest working mode.
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 mode on {}", socket_path.display()))?;
    Ok(listener)
}

fn execute_clear_cookies(
    platform_raw: &str,
    profile_dir: &Path,
    db_path: Option<&Path>,
    profile_lock_already_held: bool,
) -> ControlResponse {
    let (platform_opt, target_label) = match validate_platform(platform_raw) {
        Ok(v) => v,
        Err(msg) => return ControlResponse::err("bad_request", false, msg),
    };

    // Hold the same queue lock used by publish_worker_browser_snapshot so a claimed
    // job cannot mark browser_active=1 and launch Chromium mid-logout.
    let _queue_guard = match queue_lock().lock() {
        Ok(guard) => guard,
        Err(err) => {
            return ControlResponse::err(
                "locked",
                true,
                format!("Worker queue lock is unavailable; retry shortly ({err})"),
            );
        }
    };

    let mut temp_profile_lock = None;
    if !profile_lock_already_held {
        let mut lock = ProfileOwnershipLock::new(profile_dir, "control-socket");
        match lock.acquire() {
            Ok(()) => temp_profile_lock = Some(lock),
            Err(LockError::ProfileOwned(_)) => {
                return ControlResponse::err(
                    "browser_active",
                    true,
                    "Browser profile is currently in use; retry after the active job finishes.",
                );
            }
            Err(err) => {
                return ControlResponse::err(
                    "locked",
                    true,
                    format!("Could not acquire browser profile lock; retry shortly ({err})"),
                );
            }
        }
    }

    // Fail closed if the runtime DB file or runtime_control row is missing or unreadable.
    let rc = match get_existing_runtime_control(db_path) {
        Ok(rc) => rc,
        Err(err) => {
            if let Some(mut lock) = temp_profile_lock.take() {
                lock.release();
            }
            return ControlResponse::err(
                "unavailable",
                true,
                format!("Runtime state is unavailable; refusing to clear cookies ({err})"),
            );
        }
    };
    if rc.browser_active || !rc.browser_is_closed {
        if let Some(mut lock) = temp_profile_lock.take() {
            lock.release();
        }
        return ControlResponse::err(
            "browser_active",
            true,
            "Browser is currently running; retry cookie logout after the active browser closes.",
        );
    }

    let result = clear_platform_cookies(platform_opt.as_deref(), Some(profile_dir));
    let response = match result {
        Ok(cleared_cookies) => {
            let (dir, platforms) = platform_status_map(profile_dir);
            ControlResponse {
                ok: true,
                code: None,
                retryable: None,
                error: None,
                platform: Some(target_label),
                cleared_cookies: Some(cleared_cookies),
                profile_dir: Some(dir),
                platforms: Some(platforms),
            }
        }
        Err(CookieClearError::UnsupportedPlatform(name)) => ControlResponse::err(
            "bad_request",
            false,
            format!("Unsupported logout platform: {name}"),
        ),
        Err(CookieClearError::Locked) => ControlResponse::err(
            "locked",
            true,
            "Browser cookie store is locked by a running process; retry after closing it.",
        ),
        Err(err) => ControlResponse::err("unavailable", true, err.to_string()),
    };

    if let Some(mut lock) = temp_profile_lock.take() {
        lock.release();
    }
    response
}

fn execute_auth_status(profile_dir: &Path) -> ControlResponse {
    let (dir, platforms) = platform_status_map(profile_dir);
    ControlResponse {
        ok: true,
        code: None,
        retryable: None,
        error: None,
        platform: None,
        cleared_cookies: None,
        profile_dir: Some(dir),
        platforms: Some(platforms),
    }
}

pub async fn handle_control_connection(
    stream: UnixStream,
    profile_dir: PathBuf,
    db_path: Option<PathBuf>,
    profile_lock_already_held: bool,
    io_timeout: Duration,
) {
    let (reader, mut writer) = stream.into_split();
    let mut buf = Vec::with_capacity(MAX_CONTROL_REQUEST_BYTES + 1);
    let mut limited = BufReader::new(reader).take((MAX_CONTROL_REQUEST_BYTES + 1) as u64);

    let read_res = tokio::time::timeout(io_timeout, limited.read_until(b'\n', &mut buf)).await;
    let resp = match read_res {
        Err(_) => ControlResponse::err("timeout", true, "Control request timed out"),
        Ok(Err(err)) => {
            ControlResponse::err("bad_request", false, format!("Control read error: {err}"))
        }
        Ok(Ok(0)) => ControlResponse::err("bad_request", false, "Empty control request"),
        Ok(Ok(_)) if buf.len() > MAX_CONTROL_REQUEST_BYTES => {
            ControlResponse::err("bad_request", false, "Control request exceeds size limit")
        }
        Ok(Ok(_)) if !buf.ends_with(b"\n") => {
            ControlResponse::err("bad_request", false, "Incomplete control request line")
        }
        Ok(Ok(_)) => match serde_json::from_slice::<ControlRequest>(&buf) {
            Err(_) => ControlResponse::err("bad_request", false, "Malformed control request JSON"),
            Ok(req) if req.op == "auth_status" => {
                if req.platform.is_some() {
                    ControlResponse::err(
                        "bad_request",
                        false,
                        "auth_status does not accept 'platform'",
                    )
                } else {
                    let profile = profile_dir.clone();
                    match tokio::task::spawn_blocking(move || execute_auth_status(&profile)).await {
                        Ok(r) => r,
                        Err(err) => {
                            warn!(error = %err, "control auth_status task panicked");
                            ControlResponse::err("unavailable", true, "Runtime status task failed")
                        }
                    }
                }
            }
            Ok(req) if req.op == "clear_cookies" => match req.platform {
                None => {
                    ControlResponse::err("bad_request", false, "clear_cookies requires 'platform'")
                }
                Some(platform) => {
                    let profile = profile_dir.clone();
                    let db = db_path.clone();
                    match tokio::task::spawn_blocking(move || {
                        execute_clear_cookies(
                            &platform,
                            &profile,
                            db.as_deref(),
                            profile_lock_already_held,
                        )
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(err) => {
                            warn!(error = %err, "control socket worker task panicked");
                            ControlResponse::err("unavailable", true, "Runtime control task failed")
                        }
                    }
                }
            },
            Ok(_) => ControlResponse::err("bad_request", false, "Unsupported control operation"),
        },
    };

    if let Ok(mut line) = serde_json::to_vec(&resp) {
        line.push(b'\n');
        let _ = tokio::time::timeout(io_timeout, writer.write_all(&line)).await;
        let _ = tokio::time::timeout(io_timeout, writer.flush()).await;
    }
}

pub async fn serve_control_socket(
    listener: UnixListener,
    profile_dir: PathBuf,
    db_path: Option<PathBuf>,
    profile_lock_already_held: bool,
    io_timeout: Duration,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let profile = profile_dir.clone();
                let db = db_path.clone();
                tokio::spawn(async move {
                    handle_control_connection(
                        stream,
                        profile,
                        db,
                        profile_lock_already_held,
                        io_timeout,
                    )
                    .await;
                });
            }
            Err(err) => {
                warn!(error = %err, "control socket accept error");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn send_control_request(
    socket_path: &Path,
    req: &ControlRequest,
    io_timeout: Duration,
) -> ControlResponse {
    let connect_res = tokio::time::timeout(io_timeout, UnixStream::connect(socket_path)).await;
    let stream = match connect_res {
        Err(_) => {
            return ControlResponse::err(
                "unavailable",
                true,
                "Runtime control socket timed out while connecting; retry when runtime is ready.",
            );
        }
        Ok(Err(_)) => {
            return ControlResponse::err(
                "unavailable",
                true,
                "Runtime control socket is unavailable. Ensure the runtime service is running a compatible version.",
            );
        }
        Ok(Ok(s)) => s,
    };

    let mut line = match serde_json::to_vec(req) {
        Ok(bytes) => bytes,
        Err(err) => return ControlResponse::err("bad_request", false, err.to_string()),
    };
    line.push(b'\n');

    let (reader, mut writer) = stream.into_split();
    if tokio::time::timeout(io_timeout, writer.write_all(&line))
        .await
        .is_err()
        || tokio::time::timeout(io_timeout, writer.flush())
            .await
            .is_err()
    {
        return ControlResponse::err(
            "unavailable",
            true,
            "Failed to send request to runtime control socket; retry shortly.",
        );
    }

    let mut resp_buf = Vec::new();
    let mut limited = BufReader::new(reader).take(16 * 1024);
    match tokio::time::timeout(io_timeout, limited.read_until(b'\n', &mut resp_buf)).await {
        Err(_) => ControlResponse::err(
            "unavailable",
            true,
            "Runtime control socket timed out waiting for confirmation.",
        ),
        Ok(Err(_)) => ControlResponse::err(
            "unavailable",
            true,
            "Runtime control socket closed unexpectedly; operation was not confirmed.",
        ),
        Ok(Ok(0)) => ControlResponse::err(
            "unavailable",
            true,
            "Runtime returned an empty response; operation was not confirmed.",
        ),
        // Require a complete newline-terminated response frame (reject truncated/unterminated JSON).
        Ok(Ok(_)) if !resp_buf.ends_with(b"\n") => ControlResponse::err(
            "unavailable",
            true,
            "Runtime returned an incomplete control response; operation was not confirmed.",
        ),
        Ok(Ok(_)) => match serde_json::from_slice::<ControlResponse>(&resp_buf) {
            Ok(resp) => resp,
            Err(_) => ControlResponse::err(
                "unavailable",
                true,
                "Runtime returned an invalid control response; operation was not confirmed.",
            ),
        },
    }
}

/// Client used by the web service to ask the runtime service to clear cookies.
pub async fn send_clear_cookies_request(
    socket_path: &Path,
    platform: &str,
    io_timeout: Duration,
) -> ControlResponse {
    if let Err(msg) = validate_platform(platform) {
        return ControlResponse::err("bad_request", false, msg);
    }
    let req = ControlRequest {
        op: "clear_cookies".to_string(),
        platform: Some(platform.trim().to_ascii_lowercase()),
    };
    let resp = send_control_request(socket_path, &req, io_timeout).await;
    if resp.ok
        && (resp.platform.is_none() || resp.cleared_cookies.is_none() || resp.platforms.is_none())
    {
        return ControlResponse::err(
            "unavailable",
            true,
            "Runtime logout response omitted required verification fields; cookie deletion was not confirmed.",
        );
    }
    resp
}

/// Client used by the web service to read platform login booleans from the runtime profile.
pub async fn send_auth_status_request(socket_path: &Path, io_timeout: Duration) -> ControlResponse {
    let req = ControlRequest {
        op: "auth_status".to_string(),
        platform: None,
    };
    let resp = send_control_request(socket_path, &req, io_timeout).await;
    if resp.ok && resp.platforms.is_none() {
        return ControlResponse::err(
            "unavailable",
            true,
            "Runtime auth status response omitted platform statuses.",
        );
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_applier_core::db::{get_connection, init_db};

    fn seed_cookies(profile_dir: &Path, rows: &[(&str, &str)]) -> PathBuf {
        let default_dir = profile_dir.join("Default");
        fs::create_dir_all(&default_dir).unwrap();
        let db = default_dir.join("Cookies");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE cookies (host_key TEXT NOT NULL, name TEXT NOT NULL);",
            [],
        )
        .unwrap();
        for (host, name) in rows {
            conn.execute(
                "INSERT INTO cookies (host_key, name) VALUES (?1, ?2);",
                [*host, *name],
            )
            .unwrap();
        }
        db
    }

    #[tokio::test]
    async fn control_socket_permissions_stale_live_and_symlink_guards() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("viewer/control.sock");

        // Bind creates 0700 parent and 0600 socket.
        let listener = bind_control_socket(&sock).unwrap();
        assert_eq!(
            fs::symlink_metadata(sock.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Live listener MUST NOT be replaced/unlinked.
        assert!(bind_control_socket(&sock).is_err());
        drop(listener);

        // Stale socket is removed and rebound cleanly.
        assert!(sock.exists());
        let listener = bind_control_socket(&sock).unwrap();
        drop(listener);
        fs::remove_file(&sock).unwrap();

        // Symlink at socket path MUST be refused without deleting its target.
        let target = dir.path().join("victim.txt");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &sock).unwrap();
        assert!(bind_control_socket(&sock).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        fs::remove_file(&sock).unwrap();

        // Symlink in parent directory component MUST be refused.
        let real_parent = dir.path().join("real_parent");
        fs::create_dir_all(&real_parent).unwrap();
        let sym_parent = dir.path().join("sym_parent");
        std::os::unix::fs::symlink(&real_parent, &sym_parent).unwrap();
        assert!(bind_control_socket(&sym_parent.join("control.sock")).is_err());
    }

    #[tokio::test]
    async fn control_socket_fails_closed_on_missing_runtime_control_and_unterminated_reply() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_profile = dir.path().join("runtime_profile");
        seed_cookies(&runtime_profile, &[(".linkedin.com", "li_at")]);

        let db_path = dir.path().join("missing_rc.db");
        init_db(Some(&db_path)).unwrap();
        {
            let conn = get_connection(Some(&db_path)).unwrap();
            conn.execute("DELETE FROM runtime_control WHERE id = 1;", [])
                .unwrap();
        }
        let sock = dir.path().join("viewer/control.sock");
        let listener = bind_control_socket(&sock).unwrap();
        let server = tokio::spawn(serve_control_socket(
            listener,
            runtime_profile.clone(),
            Some(db_path),
            true,
            CONTROL_IO_TIMEOUT,
        ));

        let resp = send_clear_cookies_request(&sock, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(
            !resp.ok,
            "must fail closed when runtime_control row missing"
        );
        assert_eq!(resp.code.as_deref(), Some("unavailable"));
        assert_eq!(resp.retryable, Some(true));
        assert_eq!(
            check_auth_status(Some(&runtime_profile))
                .platforms
                .get("linkedin"),
            Some(&true)
        );
        server.abort();

        // Unterminated JSON {"ok":true} without newline MUST be rejected as unavailable.
        let bad_sock = dir.path().join("viewer/bad.sock");
        let listener = bind_control_socket(&bad_sock).unwrap();
        let bad_srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf).await;
            stream.write_all(br#"{"ok":true}"#).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let resp = send_clear_cookies_request(&bad_sock, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("unavailable"));
        bad_srv.await.unwrap();

        // Newline-terminated {"ok":true} missing verification fields MUST also be rejected.
        let bad_sock2 = dir.path().join("viewer/bad2.sock");
        let listener = bind_control_socket(&bad_sock2).unwrap();
        let bad_srv2 = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf).await;
            stream.write_all(b"{\"ok\":true}\n").await.unwrap();
        });
        let resp = send_clear_cookies_request(&bad_sock2, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("unavailable"));
        bad_srv2.await.unwrap();
    }

    #[tokio::test]
    async fn control_socket_clears_only_runtime_profile_and_guards_running_browser_and_locks() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_profile = dir.path().join("runtime_profile");
        let web_profile = dir.path().join("web_profile");
        let cookies_db = seed_cookies(
            &runtime_profile,
            &[(".linkedin.com", "li_at"), (".bestjobs.eu", "bj")],
        );
        seed_cookies(&web_profile, &[(".linkedin.com", "web_li")]);

        let db_path = dir.path().join("job_applier.db");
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

        // auth_status returns runtime profile status without cookie values.
        let st = send_auth_status_request(&sock, CONTROL_IO_TIMEOUT).await;
        assert!(st.ok);
        assert_eq!(
            st.platforms.unwrap()["linkedin"]["status"],
            json!("logged_in")
        );

        // 1. Running browser blocks deletion with retryable error.
        {
            let conn = get_connection(Some(&db_path)).unwrap();
            conn.execute(
                "UPDATE runtime_control SET browser_active = 1, browser_is_closed = 0 WHERE id = 1;",
                [],
            )
            .unwrap();
        }
        let resp = send_clear_cookies_request(&sock, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("browser_active"));
        assert_eq!(resp.retryable, Some(true));
        assert_eq!(
            check_auth_status(Some(&runtime_profile))
                .platforms
                .get("linkedin"),
            Some(&true)
        );

        // Mark browser closed.
        {
            let conn = get_connection(Some(&db_path)).unwrap();
            conn.execute(
                "UPDATE runtime_control SET browser_active = 0, browser_is_closed = 1 WHERE id = 1;",
                [],
            )
            .unwrap();
        }

        // 2. Locked cookie store returns retryable locked error.
        let lock_conn = rusqlite::Connection::open(&cookies_db).unwrap();
        lock_conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let resp = send_clear_cookies_request(&sock, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("locked"));
        assert_eq!(resp.retryable, Some(true));
        lock_conn.execute_batch("ROLLBACK;").unwrap();
        drop(lock_conn);

        // 3. Valid logout clears runtime's LinkedIn cookie and leaves web's + BestJobs intact.
        let resp = send_clear_cookies_request(&sock, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(resp.ok, "{resp:?}");
        assert_eq!(resp.cleared_cookies, Some(1));
        assert_eq!(
            check_auth_status(Some(&runtime_profile))
                .platforms
                .get("linkedin"),
            Some(&false)
        );
        assert_eq!(
            check_auth_status(Some(&runtime_profile))
                .platforms
                .get("bestjobs"),
            Some(&true)
        );
        assert_eq!(
            check_auth_status(Some(&web_profile))
                .platforms
                .get("linkedin"),
            Some(&true)
        );

        // 4. Unknown platform returns bad_request.
        let resp = send_clear_cookies_request(&sock, "unknown", CONTROL_IO_TIMEOUT).await;
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("bad_request"));

        // 5. Oversized request rejected cleanly.
        let mut s = UnixStream::connect(&sock).await.unwrap();
        let big = format!(
            "{{\"op\":\"clear_cookies\",\"platform\":\"{}\"}}\n",
            "a".repeat(400)
        );
        s.write_all(big.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("\"bad_request\""), "got {out}");

        // 6. Partial request (no newline) rejected cleanly.
        let mut s = UnixStream::connect(&sock).await.unwrap();
        s.write_all(b"{\"op\":\"clear_cookies\"").await.unwrap();
        s.shutdown().await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("\"bad_request\""), "got {out}");

        // 7. Timeout on stalled client returns timeout error cleanly.
        server.abort();
        let timeout_sock = dir.path().join("viewer/timeout.sock");
        let listener = bind_control_socket(&timeout_sock).unwrap();
        let server2 = tokio::spawn(serve_control_socket(
            listener,
            runtime_profile,
            Some(db_path),
            true,
            Duration::from_millis(80),
        ));
        let mut s = UnixStream::connect(&timeout_sock).await.unwrap();
        let mut out = String::new();
        tokio::time::sleep(Duration::from_millis(120)).await;
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("\"timeout\""), "got {out}");
        server2.abort();

        // 8. Absent runtime socket returns retryable unavailable error.
        let missing = dir.path().join("does-not-exist.sock");
        let resp = send_clear_cookies_request(&missing, "linkedin", CONTROL_IO_TIMEOUT).await;
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("unavailable"));
        assert_eq!(resp.retryable, Some(true));
    }

    #[tokio::test]
    async fn control_socket_fails_closed_when_runtime_db_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_profile = dir.path().join("runtime_profile");
        seed_cookies(&runtime_profile, &[(".linkedin.com", "li_at")]);

        let missing_db = dir.path().join("missing_runtime_dir/job_applier.db");
        let sock = dir.path().join("viewer/control.sock");
        let listener = bind_control_socket(&sock).unwrap();
        let server = tokio::spawn(serve_control_socket(
            listener,
            runtime_profile.clone(),
            Some(missing_db.clone()),
            true,
            CONTROL_IO_TIMEOUT,
        ));

        let resp = send_clear_cookies_request(&sock, "linkedin", CONTROL_IO_TIMEOUT).await;
        server.abort();

        assert!(!resp.ok, "missing runtime DB must fail closed: {resp:?}");
        assert_eq!(resp.code.as_deref(), Some("unavailable"));
        assert_eq!(resp.retryable, Some(true));
        assert!(
            !missing_db.exists(),
            "logout must not create a brand-new SQLite DB when missing"
        );
        assert_eq!(
            check_auth_status(Some(&runtime_profile))
                .platforms
                .get("linkedin"),
            Some(&true),
            "seeded cookie must be preserved when runtime DB is missing"
        );
    }

    #[test]
    fn control_socket_probe_preserves_socket_on_non_refused_connect_errors() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("viewer/control.sock");
        fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        drop(listener);

        // Non-ConnectionRefused probe errors must preserve the socket file.
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
            ErrorKind::Interrupted,
        ] {
            let res = handle_existing_socket_probe(&sock, Err(std::io::Error::new(kind, "probe")));
            assert!(res.is_err(), "error kind {kind:?} must fail");
            assert!(
                fs::symlink_metadata(&sock).is_ok(),
                "socket must remain on disk after {kind:?}"
            );
        }

        // Verify real OS PermissionDenied preserves the socket when running unprivileged.
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o000)).unwrap();
        let real_probe = std::os::unix::net::UnixStream::connect(&sock);
        if matches!(real_probe, Err(ref e) if e.kind() == ErrorKind::PermissionDenied) {
            assert!(
                bind_control_socket(&sock).is_err(),
                "PermissionDenied on socket probe must not unlink or rebind"
            );
            assert!(
                fs::symlink_metadata(&sock).is_ok(),
                "socket must be preserved on real PermissionDenied"
            );
        }
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

        // Only ConnectionRefused unlinks the stale socket.
        handle_existing_socket_probe(
            &sock,
            Err(std::io::Error::new(ErrorKind::ConnectionRefused, "stale")),
        )
        .unwrap();
        assert!(fs::symlink_metadata(&sock).is_err());
    }
}
