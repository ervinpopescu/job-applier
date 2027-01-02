use anyhow::{bail, Result};
use chrono::{Local, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Retrieves a secret value, preferring `/run/secrets/` over environment variables.
pub fn get_secret(name: &str, default: &str) -> String {
    let secret_dir = Path::new("/run/secrets");
    for variant in [name.to_string(), name.to_lowercase(), name.to_uppercase()] {
        let secret_file = secret_dir.join(&variant);
        if secret_file.is_file() {
            if let Ok(content) = fs::read_to_string(&secret_file) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }

    for env_var in [name.to_string(), name.to_uppercase(), name.to_lowercase()] {
        if let Ok(val) = env::var(&env_var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    default.to_string()
}

/// Sanitizes a string for use as a directory or file name.
pub fn sanitize_name(name: &str) -> String {
    static NON_ALNUM: OnceLock<Regex> = OnceLock::new();
    static MULTI_UNDER: OnceLock<Regex> = OnceLock::new();

    let non_alnum = NON_ALNUM.get_or_init(|| Regex::new(r"[^a-zA-Z0-9_\-]").unwrap());
    let multi_under = MULTI_UNDER.get_or_init(|| Regex::new(r"_+").unwrap());

    let replaced = non_alnum.replace_all(name, "_");
    let collapsed = multi_under.replace_all(&replaced, "_");
    collapsed.trim_matches('_').trim_matches('-').to_string()
}

/// Resolves the project root directory.
/// Honors `JOB_APPLIER_ROOT` if set; otherwise walks up from current dir to find
/// `data/` or `Cargo.toml`, falling back to current working directory.
pub fn get_project_root() -> PathBuf {
    if let Ok(root) = env::var("JOB_APPLIER_ROOT") {
        let p = PathBuf::from(root);
        if p.exists() {
            return p;
        }
    }

    if let Ok(cwd) = env::current_dir() {
        let mut cur = cwd.as_path();
        loop {
            if cur.join("data").is_dir() || cur.join("Cargo.toml").is_file() {
                return cur.to_path_buf();
            }
            match cur.parent() {
                Some(parent) => cur = parent,
                None => break,
            }
        }
        return cwd;
    }

    PathBuf::from("/app")
}

pub fn now_local_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn now_utc_str() -> String {
    Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn require_matching_artifact_url(app_folder: &Path, job_url: &str) -> Result<()> {
    let marker = crate::sync::safe_artifact_file(app_folder, "APPLY_HERE.txt")?;
    let artifact_url = fs::read_to_string(marker)?;
    if crate::db::canonicalize_url(artifact_url.trim()) != crate::db::canonicalize_url(job_url)
        || crate::db::canonicalize_url(job_url).is_empty()
    {
        bail!("Application artifact URL does not match the database job URL");
    }
    Ok(())
}

pub fn persisted_cv_path(app_folder: &Path, cv_filename: &str) -> Result<Option<PathBuf>> {
    if cv_filename.trim().is_empty() {
        return Ok(None);
    }
    let path = crate::sync::safe_artifact_file(app_folder, cv_filename)?;
    if !path.is_file() {
        bail!("Persisted CV artifact is missing");
    }
    Ok(Some(path))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppFolderInfo {
    pub company: String,
    pub title: String,
    pub job_url: String,
    pub cv_path: String,
    pub cv_name: String,
    pub has_cover_letter: String,
    pub cover_letter_text: String,
    pub cover_letter_preview: String,
}

/// Extracts application details while honoring the database's selected CV filename.
pub fn parse_app_folder_info_with_cv(app_folder: &Path, cv_filename: &str) -> AppFolderInfo {
    let mut info = parse_app_folder_info(app_folder);
    info.cv_name = "None".to_string();
    info.cv_path.clear();
    if let Ok(Some(path)) = persisted_cv_path(app_folder, cv_filename) {
        info.cv_name = cv_filename.to_string();
        info.cv_path = path.to_string_lossy().to_string();
    }
    info
}

/// Extracts company, title, URL, CV, and cover letter from an application folder.
pub fn parse_app_folder_info(app_folder: &Path) -> AppFolderInfo {
    let folder_name = app_folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Unknown");

    let folder_prefix = match folder_name.rsplit_once('_') {
        Some((prefix, _)) => prefix,
        None => folder_name,
    };

    let (company, title) = match folder_prefix.split_once('_') {
        Some((c, t)) => (c.replace('-', " "), t.replace('_', " ")),
        None => (folder_prefix.replace('-', " "), "Position".to_string()),
    };

    let job_url = crate::sync::safe_artifact_file(app_folder, "APPLY_HERE.txt")
        .and_then(|path| fs::read_to_string(path).map_err(anyhow::Error::from))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "URL not found".to_string());

    let mut cv_path = String::new();
    let mut cv_name = "None".to_string();
    if let Ok(entries) = fs::read_dir(app_folder) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("CV_") && name_str.ends_with(".pdf") {
                if let Ok(path) = crate::sync::safe_artifact_file(app_folder, &name_str) {
                    cv_name = name_str.to_string();
                    cv_path = path.to_string_lossy().to_string();
                    break;
                }
            }
        }
    }

    let cover_letter_text = crate::sync::safe_artifact_file(app_folder, "cover_letter.txt")
        .and_then(|path| fs::read_to_string(path).map_err(anyhow::Error::from))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let has_cover_letter = if cover_letter_text.is_empty() {
        "No".to_string()
    } else {
        "Yes".to_string()
    };

    AppFolderInfo {
        company,
        title,
        job_url,
        cv_path,
        cv_name,
        has_cover_letter,
        cover_letter_preview: cover_letter_text.clone(),
        cover_letter_text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_details_use_the_persisted_cv_filename() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("CV_old.pdf"), b"old").unwrap();
        fs::write(dir.path().join("CV_selected.pdf"), b"selected").unwrap();
        let info = parse_app_folder_info_with_cv(dir.path(), "CV_selected.pdf");
        assert_eq!(info.cv_name, "CV_selected.pdf");
        assert_eq!(
            info.cv_path,
            dir.path().join("CV_selected.pdf").to_string_lossy()
        );
        let missing = parse_app_folder_info_with_cv(dir.path(), "missing.pdf");
        assert_eq!(missing.cv_name, "None");
        assert!(missing.cv_path.is_empty());
        let unselected = parse_app_folder_info_with_cv(dir.path(), "");
        assert_eq!(unselected.cv_name, "None");
        assert!(unselected.cv_path.is_empty());
    }

    #[test]
    fn application_artifacts_require_matching_url_and_persisted_cv_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("APPLY_HERE.txt"),
            "https://example.test/jobs/1",
        )
        .unwrap();
        fs::write(dir.path().join("CV_other.pdf"), b"wrong cv").unwrap();
        fs::write(dir.path().join("CV_selected.pdf"), b"selected cv").unwrap();

        require_matching_artifact_url(dir.path(), "https://example.test/jobs/1/").unwrap();
        assert!(require_matching_artifact_url(dir.path(), "https://example.test/jobs/2").is_err());
        fs::write(
            dir.path().join("APPLY_HERE.txt"),
            "https://example.test/jobs/1/?jid=1",
        )
        .unwrap();
        require_matching_artifact_url(dir.path(), "https://example.test/jobs/1?jid=1").unwrap();
        assert!(
            require_matching_artifact_url(dir.path(), "https://example.test/jobs/1?jid=2").is_err()
        );
        assert_eq!(
            persisted_cv_path(dir.path(), "CV_selected.pdf")
                .unwrap()
                .unwrap(),
            dir.path().join("CV_selected.pdf")
        );
        assert!(persisted_cv_path(dir.path(), "CV_missing.pdf").is_err());
    }

    #[test]
    fn test_sanitize_name() {
        assert_eq!(
            sanitize_name("Acme Corp! / Senior Dev"),
            "Acme_Corp_Senior_Dev"
        );
        assert_eq!(sanitize_name("__hello--world__"), "hello--world");
        assert_eq!(sanitize_name("-leading-"), "leading");
    }
}
