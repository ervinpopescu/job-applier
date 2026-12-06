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
    for p in ["linkedin", "bestjobs", "ejobs", "google", "indeed"] {
        platforms.insert(p.to_string(), false);
    }

    if cookies_db.is_file() {
        if let Ok(conn) = rusqlite::Connection::open_with_flags(
            &cookies_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            for (platform, domain) in [
                ("linkedin", "%linkedin.com%"),
                ("bestjobs", "%bestjobs.eu%"),
                ("ejobs", "%ejobs.ro%"),
                ("google", "%google.com%"),
                ("indeed", "%indeed.com%"),
            ] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM cookies WHERE host_key LIKE ?1;",
                        [domain],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                platforms.insert(platform.to_string(), count > 0);
            }
        }
    }

    AuthStatus {
        profile_dir: dir.display().to_string(),
        profile_exists: dir.is_dir(),
        platforms,
    }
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
        launch_login_browser_with_proxy, protected_chromium_arg_pairs, protected_chromium_args,
    };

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
