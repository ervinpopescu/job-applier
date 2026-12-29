use crate::network_security::{configured_proxy_port, ensure_proxy_listening_sync};
use anyhow::{bail, Context, Result};
use job_applier_core::utils::get_project_root;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthStatus {
    pub profile_dir: String,
    pub profile_exists: bool,
    pub platforms: HashMap<String, bool>,
}

pub fn protected_chromium_arg_pairs(port: u16) -> [(&'static str, String); 2] {
    [
        ("proxy-server", format!("http://127.0.0.1:{port}")),
        ("proxy-bypass-list", "<-loopback>".to_string()),
    ]
}

pub fn protected_chromium_args(port: u16) -> [String; 2] {
    protected_chromium_arg_pairs(port).map(|(key, value)| format!("--{key}={value}"))
}

pub const PLATFORM_COOKIE_DOMAINS: &[(&str, &str)] = &[
    ("linkedin", "linkedin.com"),
    ("bestjobs", "bestjobs.eu"),
    ("ejobs", "ejobs.ro"),
    ("google", "google.com"),
    ("indeed", "indeed.com"),
];

// Match exact domain or a dot-boundary subdomain only (never `notlinkedin.com` or `linkedin.com.evil.test`).
const COOKIE_DOMAIN_MATCH_SQL: &str = "(LOWER(host_key) = ?1 OR LOWER(host_key) LIKE ('%.' || ?1))";

pub fn get_default_profile_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("JOB_APPLIER_PROFILE_DIR") {
        return PathBuf::from(env_dir);
    }
    get_project_root().join(".browser_profile")
}

/// Inspects the browser profile Cookies SQLite DB for active sessions across major platforms.
pub fn check_auth_status(profile_dir: Option<&Path>) -> AuthStatus {
    let dir = profile_dir
        .map(PathBuf::from)
        .unwrap_or_else(get_default_profile_dir);
    let cookies_db = dir.join("Default").join("Cookies");
    let mut platforms = HashMap::new();
    for (p, _) in PLATFORM_COOKIE_DOMAINS {
        platforms.insert((*p).to_string(), false);
    }

    if cookies_db.is_file() {
        if let Ok(conn) = rusqlite::Connection::open_with_flags(
            &cookies_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            let sql = format!("SELECT COUNT(*) FROM cookies WHERE {COOKIE_DOMAIN_MATCH_SQL};");
            for (platform, domain) in PLATFORM_COOKIE_DOMAINS {
                let count: i64 = conn.query_row(&sql, [domain], |r| r.get(0)).unwrap_or(0);
                platforms.insert((*platform).to_string(), count > 0);
            }
        }
    }

    AuthStatus {
        profile_dir: dir.display().to_string(),
        profile_exists: dir.is_dir(),
        platforms,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CookieClearError {
    #[error("Unsupported logout platform: {0}")]
    UnsupportedPlatform(String),
    #[error("Browser cookie store is locked by a running browser process; retry after closing it")]
    Locked,
    #[error("Browser cookie store could not be verified clear for {0} ({1} cookies remain)")]
    VerificationFailed(String, i64),
    #[error("Cookie store error: {0}")]
    Other(String),
}

/// Clears stored session cookies for one supported platform or all known platforms.
pub fn clear_platform_cookies(
    platform: Option<&str>,
    profile_dir: Option<&Path>,
) -> std::result::Result<usize, CookieClearError> {
    let normalized = platform
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let (target_label, targets): (&str, Vec<&str>) = match normalized.as_deref() {
        None | Some("all") => (
            "all",
            PLATFORM_COOKIE_DOMAINS
                .iter()
                .map(|(_, domain)| *domain)
                .collect(),
        ),
        Some(name) => {
            let Some((_, domain)) = PLATFORM_COOKIE_DOMAINS.iter().find(|(p, _)| *p == name) else {
                return Err(CookieClearError::UnsupportedPlatform(name.to_string()));
            };
            (name, vec![*domain])
        }
    };

    let dir = profile_dir
        .map(PathBuf::from)
        .unwrap_or_else(get_default_profile_dir);
    let cookies_db = dir.join("Default").join("Cookies");
    if !cookies_db.is_file() {
        return Ok(0);
    }

    let map_sqlite_err = |err: rusqlite::Error| match err {
        rusqlite::Error::SqliteFailure(ffi, _)
            if matches!(
                ffi.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            CookieClearError::Locked
        }
        other => CookieClearError::Other(other.to_string()),
    };

    let mut conn = rusqlite::Connection::open(&cookies_db).map_err(map_sqlite_err)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    let delete_sql = format!("DELETE FROM cookies WHERE {COOKIE_DOMAIN_MATCH_SQL};");
    let count_sql = format!("SELECT COUNT(*) FROM cookies WHERE {COOKIE_DOMAIN_MATCH_SQL};");
    let tx = conn.transaction().map_err(map_sqlite_err)?;
    let mut cleared = 0usize;
    for domain in &targets {
        cleared += tx.execute(&delete_sql, [domain]).map_err(map_sqlite_err)?;
    }
    tx.commit().map_err(map_sqlite_err)?;

    for domain in &targets {
        let remaining: i64 = conn
            .query_row(&count_sql, [domain], |r| r.get(0))
            .map_err(map_sqlite_err)?;
        if remaining > 0 {
            return Err(CookieClearError::VerificationFailed(
                target_label.to_string(),
                remaining,
            ));
        }
    }
    Ok(cleared)
}

/// Copies the desktop Chrome Cookies database from `~/.config/google-chrome` (Profile 5 or Default)
/// into the managed `.browser_profile/Default/Cookies`.
pub fn sync_chrome_cookies(target_profile_dir: Option<&Path>) -> Result<String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let chrome_base = PathBuf::from(&home).join(".config").join("google-chrome");
    let candidates = [
        chrome_base.join("Profile 5").join("Cookies"),
        chrome_base.join("Default").join("Cookies"),
    ];
    let Some(src) = candidates.into_iter().find(|p| p.is_file()) else {
        bail!(
            "Desktop Chrome Cookies file not found under {}",
            chrome_base.display()
        );
    };

    let dst_dir = target_profile_dir
        .map(PathBuf::from)
        .unwrap_or_else(get_default_profile_dir)
        .join("Default");
    fs::create_dir_all(&dst_dir)?;
    let dst = dst_dir.join("Cookies");
    fs::copy(&src, &dst)?;
    Ok(format!(
        "Synced cookies from {} to {}",
        src.display(),
        dst.display()
    ))
}

/// Launches Chromium/Chrome with the managed profile pointing at the platform login URL.
pub fn launch_login_browser(platform: &str, profile_dir: Option<&Path>) -> Result<()> {
    launch_login_browser_with_proxy(platform, profile_dir, configured_proxy_port())
}

fn launch_login_browser_with_proxy(
    platform: &str,
    profile_dir: Option<&Path>,
    proxy_port: u16,
) -> Result<()> {
    let url = match platform.to_lowercase().as_str() {
        "linkedin" => "https://www.linkedin.com/login",
        "bestjobs" => "https://www.bestjobs.eu/ro/login",
        "ejobs" => "https://www.ejobs.ro/login",
        "google" => "https://accounts.google.com/",
        other => bail!("Unsupported login platform: {other}"),
    };
    ensure_proxy_listening_sync(proxy_port).with_context(|| {
        format!(
            "outbound security proxy is not listening on 127.0.0.1:{proxy_port}; retry once the runtime proxy is started"
        )
    })?;

    let dir = profile_dir
        .map(PathBuf::from)
        .unwrap_or_else(get_default_profile_dir);
    fs::create_dir_all(&dir)?;

    let browser = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    ]
    .into_iter()
    .find(|bin| {
        Command::new("which")
            .arg(bin)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
    .unwrap_or("chromium");

    let mut command = Command::new(browser);
    command.arg(format!("--user-data-dir={}", dir.display()));
    command.args(protected_chromium_args(proxy_port));
    command.arg(url).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        check_auth_status, clear_platform_cookies, launch_login_browser_with_proxy,
        protected_chromium_arg_pairs, protected_chromium_args,
    };

    #[test]
    fn clear_platform_cookies_removes_single_and_all_platform_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let default_dir = dir.path().join("Default");
        std::fs::create_dir_all(&default_dir).unwrap();
        let cookies_db = default_dir.join("Cookies");
        let conn = rusqlite::Connection::open(&cookies_db).unwrap();
        conn.execute(
            "CREATE TABLE cookies (host_key TEXT NOT NULL, name TEXT NOT NULL);",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cookies (host_key, name) VALUES ('.linkedin.com', 'li_at'), ('.bestjobs.eu', 'bj_sess'), ('.google.com', 'SID');",
            [],
        )
        .unwrap();
        drop(conn);

        let before = check_auth_status(Some(dir.path()));
        assert_eq!(before.platforms.get("linkedin"), Some(&true));
        assert_eq!(before.platforms.get("bestjobs"), Some(&true));
        assert_eq!(before.platforms.get("google"), Some(&true));

        let removed = clear_platform_cookies(Some("linkedin"), Some(dir.path())).unwrap();
        assert_eq!(removed, 1);
        let after_one = check_auth_status(Some(dir.path()));
        assert_eq!(after_one.platforms.get("linkedin"), Some(&false));
        assert_eq!(after_one.platforms.get("bestjobs"), Some(&true));

        let removed_all = clear_platform_cookies(Some("all"), Some(dir.path())).unwrap();
        assert_eq!(removed_all, 2);
        let after_all = check_auth_status(Some(dir.path()));
        assert_eq!(after_all.platforms.get("bestjobs"), Some(&false));
        assert_eq!(after_all.platforms.get("google"), Some(&false));

        assert!(clear_platform_cookies(Some("unknown"), Some(dir.path())).is_err());
    }

    #[test]
    fn clear_platform_cookies_uses_exact_dot_boundary_matching() {
        let dir = tempfile::tempdir().unwrap();
        let default_dir = dir.path().join("Default");
        std::fs::create_dir_all(&default_dir).unwrap();
        let cookies_db = default_dir.join("Cookies");
        let conn = rusqlite::Connection::open(&cookies_db).unwrap();
        conn.execute(
            "CREATE TABLE cookies (host_key TEXT NOT NULL, name TEXT NOT NULL);",
            [],
        )
        .unwrap();
        for host in [
            "linkedin.com",
            ".linkedin.com",
            "www.linkedin.com",
            "notlinkedin.com",
            "linkedin.com.evil.test",
        ] {
            conn.execute(
                "INSERT INTO cookies (host_key, name) VALUES (?1, 'tok');",
                [host],
            )
            .unwrap();
        }
        drop(conn);

        let removed = clear_platform_cookies(Some("linkedin"), Some(dir.path())).unwrap();
        assert_eq!(
            removed, 3,
            "should remove only exact/subdomain linkedin.com rows"
        );

        let conn = rusqlite::Connection::open(&cookies_db).unwrap();
        let mut stmt = conn
            .prepare("SELECT host_key FROM cookies ORDER BY host_key;")
            .unwrap();
        let remaining: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining, vec!["linkedin.com.evil.test", "notlinkedin.com"]);
        assert_eq!(
            check_auth_status(Some(dir.path()))
                .platforms
                .get("linkedin"),
            Some(&false)
        );
    }

    #[test]
    fn clear_platform_cookies_returns_locked_error_when_db_is_exclusively_locked() {
        let dir = tempfile::tempdir().unwrap();
        let default_dir = dir.path().join("Default");
        std::fs::create_dir_all(&default_dir).unwrap();
        let cookies_db = default_dir.join("Cookies");
        let conn = rusqlite::Connection::open(&cookies_db).unwrap();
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
        // Hold an exclusive write lock on the cookie DB.
        conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let err = clear_platform_cookies(Some("linkedin"), Some(dir.path())).unwrap_err();
        assert!(
            matches!(err, super::CookieClearError::Locked),
            "got {err:?}"
        );

        conn.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(
            clear_platform_cookies(Some("linkedin"), Some(dir.path())).unwrap(),
            1
        );
    }

    #[test]
    fn clear_platform_cookies_is_idempotent_without_cookie_db() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            clear_platform_cookies(Some("linkedin"), Some(dir.path())).unwrap(),
            0
        );
    }

    #[test]
    fn auth_browser_uses_the_protected_proxy_and_bypass_list() {
        let pairs = protected_chromium_arg_pairs(8899);
        for (key, _) in &pairs {
            assert!(
                !key.starts_with('-'),
                "chromiumoxide arg key must not start with '-': {key}"
            );
        }
        assert_eq!(
            pairs,
            [
                ("proxy-server", "http://127.0.0.1:8899".to_string()),
                ("proxy-bypass-list", "<-loopback>".to_string()),
            ]
        );
        assert_eq!(
            protected_chromium_args(8899),
            [
                "--proxy-server=http://127.0.0.1:8899",
                "--proxy-bypass-list=<-loopback>"
            ]
        );
    }

    #[test]
    fn launch_login_browser_fails_when_proxy_is_not_listening() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let dir = tempfile::tempdir().unwrap();

        let err = launch_login_browser_with_proxy("linkedin", Some(dir.path()), closed_port)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outbound security proxy is not listening"),
            "{err}"
        );
    }
}
