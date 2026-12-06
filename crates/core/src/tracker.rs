use crate::db::{list_applications, ApplicationRecord, DbError};
use crate::utils::get_project_root;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn get_tracker_path(custom_path: Option<&Path>) -> PathBuf {
    if let Some(p) = custom_path {
        return p.to_path_buf();
    }
    if let Ok(env_p) = env::var("JOB_APPLIER_TRACKER_PATH") {
        return PathBuf::from(env_p);
    }
    get_project_root()
        .join("data")
        .join("applications_tracker.csv")
}

/// Writes the current SQLite applications table out to `applications_tracker.csv` for full CSV dual-write parity.
pub fn sync_tracker_csv(
    custom_db_path: Option<&Path>,
    custom_tracker_path: Option<&Path>,
) -> Result<PathBuf, DbError> {
    let apps = list_applications(None, custom_db_path)?;
    let csv_path = get_tracker_path(custom_tracker_path);
    let parent = csv_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let csv_content = render_tracker_csv(&apps)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".applications_tracker.")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    temp.write_all(csv_content.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&csv_path).map_err(|err| err.error)?;
    Ok(csv_path)
}

pub fn render_tracker_export_csv(apps: &[ApplicationRecord]) -> Result<String, DbError> {
    let mut wtr = csv::WriterBuilder::new()
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(Vec::new());
    wtr.write_record([
        "timestamp",
        "company",
        "title",
        "job_url",
        "platform",
        "status",
        "submission_type",
        "cv_path",
        "proof_path",
        "notes",
        "folder_name",
        "id",
    ])
    .map_err(|e| DbError::Coordination(e.to_string()))?;

    for app in apps
        .iter()
        .filter(|app| !app.status.eq_ignore_ascii_case("dismissed"))
    {
        wtr.write_record([
            app.updated_at.as_str(),
            app.company.as_str(),
            app.title.as_str(),
            app.job_url.as_str(),
            app.platform.as_str(),
            app.status.as_str(),
            app.submission_type.as_str(),
            app.cv_filename.as_str(),
            app.proof_screenshot.as_str(),
            app.notes.as_str(),
            app.folder_name.as_str(),
            app.id.as_str(),
        ])
        .map_err(|e| DbError::Coordination(e.to_string()))?;
    }

    let bytes = wtr
        .into_inner()
        .map_err(|e| DbError::Coordination(e.to_string()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn render_tracker_csv(apps: &[ApplicationRecord]) -> Result<String, DbError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "id",
        "company",
        "title",
        "job_url",
        "platform",
        "status",
        "submission_type",
        "folder_name",
        "cv_filename",
        "has_cover_letter",
        "proof_screenshot",
        "notes",
        "created_at",
        "updated_at",
    ])
    .map_err(|e| DbError::Coordination(e.to_string()))?;

    for app in apps {
        wtr.write_record([
            app.id.as_str(),
            app.company.as_str(),
            app.title.as_str(),
            app.job_url.as_str(),
            app.platform.as_str(),
            app.status.as_str(),
            app.submission_type.as_str(),
            app.folder_name.as_str(),
            app.cv_filename.as_str(),
            if app.has_cover_letter { "Yes" } else { "No" },
            app.proof_screenshot.as_str(),
            app.notes.as_str(),
            app.created_at.as_str(),
            app.updated_at.as_str(),
        ])
        .map_err(|e| DbError::Coordination(e.to_string()))?;
    }

    let bytes = wtr
        .into_inner()
        .map_err(|e| DbError::Coordination(e.to_string()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::sync_tracker_csv;
    use crate::db::{init_db, upsert_application, ApplicationRecord};
    use crate::utils::now_local_str;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn sync_tracker_csv_writes_atomically_without_leaving_temp_files() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let csv_path = dir.path().join("applications_tracker.csv");
        init_db(Some(&db_path)).unwrap();
        let now = now_local_str();
        upsert_application(
            &ApplicationRecord {
                id: "app-1".into(),
                company: "Acme".into(),
                title: "Engineer".into(),
                job_url: "https://example.test/1".into(),
                platform: "generic".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "Acme_1".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&db_path),
        )
        .unwrap();

        sync_tracker_csv(Some(&db_path), Some(&csv_path)).unwrap();
        let content = fs::read_to_string(&csv_path).unwrap();
        assert!(content.contains("app-1"));

        let leftover_tmps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".applications_tracker.")
            })
            .collect();
        assert!(leftover_tmps.is_empty(), "{leftover_tmps:?}");
    }
}
