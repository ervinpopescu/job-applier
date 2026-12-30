use crate::db::{
    backup_db, canonicalize_url, get_schema_version, list_applications, run_migrations,
    validate_supported_schema, CURRENT_SCHEMA_VERSION,
};
use crate::utils::{get_project_root, now_utc_str};
use anyhow::{bail, Context, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use thiserror::Error;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

pub const MAX_IMPORT_REQUEST_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_IMPORT_MEMBERS: usize = 10_000;
pub const MAX_IMPORT_EXPANDED_BYTES: u64 = 500 * 1024 * 1024;
pub const MAX_IMPORT_MEMBER_BYTES: u64 = 100 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static FAIL_IMPORT_ROLLBACK_RENAME_TO: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[derive(Debug, Error, Clone)]
#[error("rollback incomplete; recovery needed: {details}")]
pub struct IncompleteRollback {
    details: String,
}

impl IncompleteRollback {
    pub fn new(details: String) -> Self {
        Self { details }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncManifest {
    pub version: String,
    pub exported_at: String,
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub files_count: usize,
    #[serde(default)]
    pub applications_count: usize,
    #[serde(default)]
    pub applied_count: usize,
    #[serde(default)]
    pub include_profile: bool,
    #[serde(default)]
    pub db_sha256: String,
    pub schema_version: i64,
}

pub const PENDING_FOLDER_ID_PREFIX: &str = "folder:pending:";
pub const APPLIED_FOLDER_ID_PREFIX: &str = "folder:applied:";

pub fn is_reserved_folder_record_id(id: &str) -> bool {
    id.starts_with(PENDING_FOLDER_ID_PREFIX) || id.starts_with(APPLIED_FOLDER_ID_PREFIX)
}

/// Validates a persisted artifact directory name as one portable path component.
pub fn validate_folder_name(folder_name: &str) -> Result<()> {
    if folder_name.is_empty()
        || folder_name
            .chars()
            .any(|character| matches!(character, '/' | '\\' | '\0'))
        || folder_name == "."
        || folder_name == ".."
        || folder_name
            .as_bytes()
            .get(1)
            .is_some_and(|byte| *byte == b':' && folder_name.as_bytes()[0].is_ascii_alphabetic())
    {
        bail!("Unsafe artifact folder name");
    }
    let mut components = Path::new(folder_name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("Unsafe artifact folder name");
    }
    Ok(())
}

/// Reject a path if any existing component, including an ancestor, is a symlink.
pub fn ensure_no_symlink_components(path: &Path) -> Result<()> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("Path contains a symlink");
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Resolve an existing or prospective artifact directory without accepting symlinks.
pub fn safe_artifact_folder(root: &Path, folder_name: &str) -> Result<PathBuf> {
    validate_folder_name(folder_name)?;
    ensure_no_symlink_components(root)?;
    let canonical_root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = root.parent().context("artifact root has no parent")?;
            parent
                .canonicalize()?
                .join(root.file_name().context("artifact root has no name")?)
        }
        Err(error) => return Err(error.into()),
    };
    let folder = root.join(folder_name);
    match fs::symlink_metadata(&folder) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("Artifact folder must not be a symlink")
        }
        Ok(_) => {
            if !folder.canonicalize()?.starts_with(&canonical_root) {
                bail!("Artifact folder escapes its root");
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(folder)
}

/// Resolve a direct artifact filename while rejecting symlinks and escapes.
pub fn safe_artifact_file(folder: &Path, file_name: &str) -> Result<PathBuf> {
    if file_name.is_empty()
        || file_name
            .chars()
            .any(|character| matches!(character, '/' | '\\' | '\0'))
        || file_name == "."
        || file_name == ".."
    {
        bail!("Unsafe artifact filename");
    }
    let mut components = Path::new(file_name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("Unsafe artifact filename");
    }
    ensure_no_symlink_components(folder)?;
    let canonical_folder = folder.canonicalize()?;
    let path = folder.join(file_name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("Artifact file must not be a symlink")
        }
        Ok(metadata) if !metadata.is_file() => bail!("Artifact path is not a regular file"),
        Ok(_) if !path.canonicalize()?.starts_with(&canonical_folder) => {
            bail!("Artifact file escapes its folder")
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(path)
}

/// Validates a zip member path against path traversal before extracting under `dest_root`.
pub fn safe_join_zip_path(dest_root: &Path, member_name: &str) -> Result<PathBuf> {
    if member_name.starts_with('/') || member_name.starts_with('\\') || member_name.contains('\\') {
        bail!("Unsafe archive member path: {member_name}");
    }
    let safe_name = member_name.strip_suffix('/').unwrap_or(member_name);
    if safe_name.is_empty()
        || safe_name
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        bail!("Unsafe archive member component in: {member_name}");
    }
    let rel = Path::new(safe_name);
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => bail!("Unsafe archive member component in: {member_name}"),
        }
    }
    Ok(dest_root.join(rel))
}

fn child_directories(directory: &Path) -> Result<Vec<PathBuf>> {
    let directory_metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("Cannot export through artifact-root symlink");
        }
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if !directory_metadata.is_dir() {
        return Ok(Vec::new());
    }
    let mut directories = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_symlink() && metadata.is_dir() {
            directories.push(path);
        }
    }
    directories.sort();
    Ok(directories)
}

fn direct_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_symlink() && metadata.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Exports SQLite snapshot, application artifacts, and manifest into a portable `.zip` bundle.
pub fn export_bundle(
    output_zip: &Path,
    custom_db_path: Option<&Path>,
    base_dir: Option<&Path>,
) -> Result<SyncManifest> {
    let root = base_dir.map(PathBuf::from).unwrap_or_else(get_project_root);
    let output_parent = output_zip
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent)?;

    let staging = tempfile::Builder::new()
        .prefix("job-applier-export-")
        .tempdir_in(output_parent)?;
    let schema_version = get_schema_version(custom_db_path)?;
    let tmp_db = staging.path().join("snapshot.db");
    backup_db(&tmp_db, custom_db_path)?;
    let db_bytes = fs::read(&tmp_db)?;

    let applications_root = archive_target(&root, "output/applications")?;
    let applied_root = archive_target(&root, "output/applied")?;
    let app_dirs = child_directories(&applications_root)?;
    let applied_dirs = child_directories(&applied_root)?;
    let mut artifact_files = Vec::new();
    for directory_root in [&applications_root, &applied_root] {
        for directory in child_directories(directory_root)? {
            artifact_files.extend(direct_files(&directory)?);
        }
    }
    let mut data_files = Vec::new();
    for name in [
        "applications_tracker.csv",
        "processed_jobs.txt",
        "master_resume.json",
        "candidate_profile.json",
    ] {
        let relative = format!("data/{name}");
        let path = archive_target(&root, &relative)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {}
            Ok(metadata) if metadata.is_file() => data_files.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let manifest = SyncManifest {
        version: "1.0.0".to_string(),
        exported_at: now_utc_str(),
        machine: std::env::var("HOSTNAME").unwrap_or_default(),
        os: match std::env::consts::OS {
            "linux" => "Linux",
            "macos" => "Darwin",
            "windows" => "Windows",
            other => other,
        }
        .to_string(),
        files_count: 1 + data_files.len() + artifact_files.len(),
        applications_count: app_dirs.len(),
        applied_count: applied_dirs.len(),
        include_profile: true,
        db_sha256: format!("{:x}", Sha256::digest(&db_bytes)),
        schema_version,
    };

    let staged_zip = staging.path().join("export.zip");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&staged_zip)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    zip.start_file("manifest.json", options)?;
    zip.write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;

    zip.start_file("data/job_applier.db", options)?;
    zip.write_all(&db_bytes)?;

    for path in data_files.into_iter().chain(artifact_files) {
        let rel = path.strip_prefix(&root)?;
        let name = rel.to_string_lossy().replace('\\', "/");
        archive_target(&root, &name)?;
        zip.start_file(name, options)?;
        let mut f = File::open(path)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        zip.write_all(&buf)?;
    }

    zip.finish()?.sync_all()?;
    fs::rename(&staged_zip, output_zip)?;
    File::open(output_parent)?.sync_all()?;
    Ok(manifest)
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportBundleReport {
    pub status: String,
    pub imported_applications: usize,
    pub imported_applied: usize,
    pub merged_db_records: usize,
    pub manifest: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn copy_import_member<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    total_expanded: &mut u64,
    member_limit: u64,
    total_limit: u64,
) -> Result<u64> {
    let mut member_bytes = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        member_bytes = member_bytes
            .checked_add(count as u64)
            .context("import member size overflow")?;
        *total_expanded = total_expanded
            .checked_add(count as u64)
            .context("import expansion size overflow")?;
        if member_bytes > member_limit {
            bail!("Bundle member exceeds the expanded size limit");
        }
        if *total_expanded > total_limit {
            bail!("Bundle exceeds the total expanded size limit");
        }
        writer.write_all(&buffer[..count])?;
    }
    Ok(member_bytes)
}

fn archive_target(root: &Path, name: &str) -> Result<PathBuf> {
    let target = safe_join_zip_path(root, name)?;
    ensure_no_symlink_components(root).context("Unsafe archive member root")?;
    let canonical_root = root.canonicalize().context("resolving project root")?;
    let relative = target
        .strip_prefix(root)
        .context("archive target escaped project root")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            bail!("Unsafe archive member path: {name}");
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("Unsafe archive member path: {name}");
            }
            Ok(_) if !current.canonicalize()?.starts_with(&canonical_root) => {
                bail!("Unsafe archive member path: {name}");
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(target)
}

fn validate_import_database(path: &Path) -> Result<i64> {
    let schema_version = get_schema_version(Some(path))?;
    if schema_version > CURRENT_SCHEMA_VERSION {
        bail!(
            "Imported database schema {schema_version} is newer than supported schema {CURRENT_SCHEMA_VERSION}"
        );
    }
    validate_supported_schema(path).context("Imported database schema is invalid")?;
    let connection = rusqlite::Connection::open(path)?;
    let integrity: String =
        connection.query_row("PRAGMA integrity_check;", [], |row| row.get(0))?;
    if integrity != "ok" {
        bail!("Imported database failed integrity check");
    }
    let has_required_tables: bool = connection.query_row(
        "SELECT COUNT(*) = 2 FROM sqlite_master WHERE type = 'table' AND name IN ('applications', 'processed_jobs');",
        [],
        |row| row.get(0),
    )?;
    if !has_required_tables {
        bail!("Imported database is missing required tables");
    }
    let mut apps =
        connection.prepare("SELECT id, status, job_url, folder_name FROM applications;")?;
    let rows = apps.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut folder_owners = std::collections::HashMap::new();
    for row in rows {
        let (id, status, job_url, folder_name) = row?;
        if id.trim().is_empty() {
            bail!("Imported applications contains an invalid ID");
        }
        if status.trim().is_empty() {
            bail!("Imported applications contains an invalid status");
        }
        validate_folder_name(&folder_name)
            .context("Imported application has an unsafe folder_name")?;
        if let Some(owner) = folder_owners.insert(folder_name.clone(), id.clone()) {
            if owner != id {
                bail!("Imported applications share artifact folder {folder_name}");
            }
        }
        if canonicalize_url(&job_url).is_empty() {
            bail!("Imported application contains an invalid job URL");
        }
    }
    let mut processed = connection.prepare("SELECT job_url, app_id FROM processed_jobs;")?;
    for row in processed.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })? {
        let (url, _app_id) = row?;
        if url.trim().is_empty() {
            bail!("Imported processed_jobs contains an invalid job URL");
        }
    }
    Ok(schema_version)
}

struct PublishedFile {
    target: PathBuf,
    backup: Option<PathBuf>,
    transaction_dir: PathBuf,
    installed: bool,
}

fn begin_import_publication(
    connection: &mut rusqlite::Connection,
) -> Result<rusqlite::Transaction<'_>> {
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if crate::queue::browser_job_active_on_connection(&transaction)? {
        bail!("Refusing import while a browser job or lease is active");
    }
    Ok(transaction)
}

pub fn write_recovery_manifest(transaction_dir: &Path, error: &str) -> Result<()> {
    let manifest = transaction_dir.join("recovery-manifest.json");
    fs::write(
        &manifest,
        serde_json::to_vec_pretty(&serde_json::json!({
            "status": "recovery needed",
            "error": error,
        }))?,
    )?;
    File::open(manifest)?.sync_all()?;
    Ok(())
}

fn rollback_published_files(published: &mut [PublishedFile]) -> Result<()> {
    rollback_published_files_with(published, |from, to| {
        #[cfg(test)]
        if FAIL_IMPORT_ROLLBACK_RENAME_TO.with(|target| target.borrow().as_deref() == Some(to)) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        fs::rename(from, to)
    })
}

fn rollback_published_files_with(
    published: &mut [PublishedFile],
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let mut failures = Vec::new();
    for file in published.iter_mut().rev() {
        if file.installed {
            if let Err(error) = fs::remove_file(&file.target) {
                failures.push(format!("remove {}: {error}", file.target.display()));
            }
        }
        if let Some(backup) = &file.backup {
            if backup.exists() {
                if let Err(error) = rename(backup, &file.target) {
                    failures.push(format!("restore {}: {error}", file.target.display()));
                }
            }
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    let reason = failures.join("; ");
    for transaction_dir in published
        .iter()
        .map(|file| &file.transaction_dir)
        .collect::<std::collections::HashSet<_>>()
    {
        if let Err(error) = write_recovery_manifest(transaction_dir, &reason) {
            failures.push(format!("write recovery manifest: {error}"));
        }
    }
    Err(IncompleteRollback::new(failures.join("; ")).into())
}

fn rollback_published_error(
    published: &mut [PublishedFile],
    cause: anyhow::Error,
) -> anyhow::Error {
    match rollback_published_files(published) {
        Ok(()) => cause,
        Err(error) => error.context(format!("publication failed: {cause}")),
    }
}

fn import_transaction_dir<'a>(
    root: &Path,
    target: &Path,
    data: &'a Path,
    output: &'a Path,
) -> Result<&'a Path> {
    let relative = target
        .strip_prefix(root)
        .context("import target escaped root")?;
    match relative.components().next() {
        Some(Component::Normal(name)) if name == "data" => Ok(data),
        Some(Component::Normal(name)) if name == "output" => Ok(output),
        _ => bail!("Unexpected import destination: {}", target.display()),
    }
}

fn publish_files(
    files: &[(PathBuf, PathBuf)],
    root: &Path,
    data_transaction: &Path,
    output_transaction: &Path,
) -> Result<Vec<PublishedFile>> {
    fs::create_dir_all(data_transaction.join("old"))?;
    fs::create_dir_all(output_transaction.join("old"))?;
    fs::write(
        data_transaction.join("publication-in-progress"),
        b"publishing",
    )?;
    fs::write(
        output_transaction.join("publication-in-progress"),
        b"publishing",
    )?;
    let mut published = Vec::new();
    for (index, (staged, target)) in files.iter().enumerate() {
        let transaction_dir =
            import_transaction_dir(root, target, data_transaction, output_transaction)?;
        if !staged.starts_with(transaction_dir) {
            bail!("Import staging file is outside its destination mount");
        }
        let backup_dir = transaction_dir.join("old");
        if let Some(parent) = target.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                return Err(rollback_published_error(&mut published, error.into()));
            }
        }
        let backup = match fs::symlink_metadata(target) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(rollback_published_error(
                    &mut published,
                    anyhow::anyhow!("Import destination is not a regular file"),
                ));
            }
            Ok(_) => Some(backup_dir.join(index.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(rollback_published_error(&mut published, error.into()));
            }
        };
        published.push(PublishedFile {
            target: target.clone(),
            backup: backup.clone(),
            transaction_dir: transaction_dir.to_path_buf(),
            installed: false,
        });
        let current = published.last_mut().expect("publication entry inserted");
        let result = (|| -> Result<()> {
            if let Some(backup) = &backup {
                fs::rename(target, backup)?;
            }
            fs::rename(staged, target)?;
            current.installed = true;
            Ok(())
        })();
        if let Err(error) = result {
            return Err(rollback_published_error(&mut published, error));
        }
    }
    Ok(published)
}

struct ImportPublication<'a> {
    root: &'a Path,
    custom_db_path: Option<&'a Path>,
    pending_files: &'a [(PathBuf, PathBuf)],
    data_transaction: tempfile::TempDir,
    output_transaction: tempfile::TempDir,
    records: &'a [crate::db::ApplicationRecord],
    processed_records: &'a [(String, Option<String>)],
    artifact_folders: &'a std::collections::HashSet<String>,
    manifest: serde_json::Value,
    imported_applications: usize,
    imported_applied: usize,
}

fn commit_import_publication(publication: ImportPublication<'_>) -> Result<ImportBundleReport> {
    let ImportPublication {
        root,
        custom_db_path,
        pending_files,
        data_transaction,
        output_transaction,
        records,
        processed_records,
        artifact_folders,
        manifest,
        imported_applications,
        imported_applied,
    } = publication;
    let mut connection = crate::db::get_connection(custom_db_path)?;
    cleanup_stale_destination_staging(root)?;
    let transaction = begin_import_publication(&mut connection)?;
    let mut imported_folders = std::collections::HashSet::new();
    for record in records {
        if !imported_folders.insert(record.folder_name.clone()) {
            bail!(
                "Imported applications share artifact folder {}",
                record.folder_name
            );
        }
        let existing_owner: Option<String> = transaction
            .query_row(
                "SELECT id FROM applications WHERE folder_name = ?1 AND id != ?2 LIMIT 1;",
                rusqlite::params![record.folder_name, record.id],
                |row| row.get(0),
            )
            .optional()?;
        if existing_owner.is_some() {
            bail!(
                "Artifact folder {} is already owned by another application",
                record.folder_name
            );
        }
        let existing: Option<(String, String)> = transaction
            .query_row(
                "SELECT job_url, folder_name FROM applications WHERE id = ?1;",
                [&record.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((existing_url, existing_folder)) = existing {
            if existing_folder != record.folder_name
                || canonicalize_url(&existing_url) != canonicalize_url(&record.job_url)
            {
                bail!("Import cannot retarget existing application {}", record.id);
            }
        }
        if artifact_folders.contains(&record.folder_name) {
            let mut markers = Vec::new();
            for kind in ["applications", "applied"] {
                let marker = root
                    .join("output")
                    .join(kind)
                    .join(&record.folder_name)
                    .join("APPLY_HERE.txt");
                if let Some((staged, _)) =
                    pending_files.iter().find(|(_, target)| *target == marker)
                {
                    markers.push(staged.clone());
                } else if marker.is_file() {
                    markers.push(marker);
                }
            }
            if markers.is_empty() {
                bail!(
                    "Artifacts for folder {} require APPLY_HERE.txt URL binding",
                    record.folder_name
                );
            }
            for marker in markers {
                let artifact_url = fs::read_to_string(marker)?;
                if canonicalize_url(artifact_url.trim()) != canonicalize_url(&record.job_url) {
                    bail!(
                        "Artifact URL does not match application URL for folder {}",
                        record.folder_name
                    );
                }
            }
        }
    }
    for record in records {
        transaction.execute(
            "INSERT INTO applications (
                id, company, title, job_url, platform, status, submission_type,
                folder_name, cv_filename, has_cover_letter, proof_screenshot,
                notes, has_artifacts, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(id) DO UPDATE SET
                company = excluded.company, title = excluded.title, job_url = excluded.job_url,
                platform = excluded.platform, status = excluded.status,
                submission_type = excluded.submission_type, folder_name = excluded.folder_name,
                cv_filename = excluded.cv_filename, has_cover_letter = excluded.has_cover_letter,
                proof_screenshot = excluded.proof_screenshot, notes = excluded.notes,
                has_artifacts = excluded.has_artifacts, updated_at = excluded.updated_at;",
            rusqlite::params![
                record.id,
                record.company,
                record.title,
                record.job_url,
                record.platform,
                record.status,
                record.submission_type,
                record.folder_name,
                record.cv_filename,
                i64::from(record.has_cover_letter),
                record.proof_screenshot,
                record.notes,
                i64::from(record.has_artifacts),
                record.created_at,
                record.updated_at,
            ],
        )?;
    }
    for (url, app_id) in processed_records {
        transaction.execute(
            "INSERT OR IGNORE INTO processed_jobs (job_url, app_id, processed_at) VALUES (?1, ?2, ?3);",
            rusqlite::params![url, app_id, now_utc_str()],
        )?;
    }
    let mut published = match publish_files(
        pending_files,
        root,
        data_transaction.path(),
        output_transaction.path(),
    ) {
        Ok(published) => published,
        Err(error) => {
            if error.downcast_ref::<IncompleteRollback>().is_some() {
                let _ = data_transaction.keep();
                let _ = output_transaction.keep();
            }
            return Err(error);
        }
    };
    if let Err(error) = transaction.commit() {
        let error = rollback_published_error(&mut published, error.into());
        if error.downcast_ref::<IncompleteRollback>().is_some() {
            let _ = data_transaction.keep();
            let _ = output_transaction.keep();
        }
        return Err(error);
    }
    drop(connection);
    let cleanup = (|| -> Result<()> {
        for file in &published {
            if let Some(backup) = &file.backup {
                match fs::remove_file(backup) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        for directory in [data_transaction.path(), output_transaction.path()] {
            match fs::remove_dir(directory.join("old")) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            match fs::remove_file(directory.join("publication-in-progress")) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        let _ = data_transaction.keep();
        let _ = output_transaction.keep();
        return Err(error);
    }
    drop((data_transaction, output_transaction));

    Ok(ImportBundleReport {
        status: "success".to_string(),
        imported_applications,
        imported_applied,
        merged_db_records: records.len(),
        manifest,
        warnings: Vec::new(),
    })
}

/// Validates and merges a portable `.zip` bundle into the local database and artifact folders.
pub fn import_bundle_report(
    input_zip: &Path,
    custom_db_path: Option<&Path>,
    base_dir: Option<&Path>,
) -> Result<ImportBundleReport> {
    let root = base_dir.map(PathBuf::from).unwrap_or_else(get_project_root);
    fs::create_dir_all(&root)?;
    if fs::metadata(input_zip)?.len() > MAX_IMPORT_REQUEST_BYTES as u64 {
        bail!("Bundle exceeds the compressed size limit");
    }
    let file = File::open(input_zip).context("opening sync bundle")?;
    let mut archive = ZipArchive::new(file).context("reading sync bundle")?;
    if archive.len() > MAX_IMPORT_MEMBERS {
        bail!("Bundle exceeds the archive member count limit");
    }
    let mut expanded_bytes = 0u64;
    let mut names = std::collections::HashSet::new();
    let mut manifest = serde_json::Value::Object(Default::default());
    let mut database_member = false;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("Bundle archive must not contain symlinks");
        }
        if entry.size() > MAX_IMPORT_MEMBER_BYTES {
            bail!("Bundle member exceeds the expanded size limit");
        }
        let name = entry.name().to_string();
        if !names.insert(name.clone()) {
            bail!("Bundle contains duplicate archive members");
        }
        if name == "manifest.json" {
            if entry.size() > 1024 * 1024 {
                bail!("Bundle manifest exceeds the size limit");
            }
            let mut raw = Vec::new();
            copy_import_member(
                &mut entry,
                &mut raw,
                &mut expanded_bytes,
                MAX_IMPORT_MEMBER_BYTES,
                MAX_IMPORT_EXPANDED_BYTES,
            )?;
            let parsed: serde_json::Value = serde_json::from_slice(&raw)?;
            if !parsed.is_object() {
                bail!("Bundle manifest must be an object");
            }
            manifest = parsed;
        } else if name == "data/job_applier.db" {
            database_member = true;
        } else if name == "data/applications_tracker.csv"
            || name == "data/candidate_profile.json"
            || name == "data/master_resume.json"
            || name == "data/processed_jobs.txt"
            || name.starts_with("output/applications/")
            || name.starts_with("output/applied/")
        {
            if entry.is_dir() {
                safe_join_zip_path(&root, &name)?;
            } else {
                archive_target(&root, &name)?;
            }
        } else {
            bail!("Unexpected archive member: {name}");
        }
        if name != "manifest.json" {
            copy_import_member(
                &mut entry,
                &mut std::io::sink(),
                &mut expanded_bytes,
                MAX_IMPORT_MEMBER_BYTES,
                MAX_IMPORT_EXPANDED_BYTES,
            )?;
        }
    }
    if !database_member {
        bail!("Bundle database member is missing");
    }

    let tmp_dir = tempfile::tempdir()?;
    let mut staged = std::collections::HashMap::new();
    let mut staged_expanded_bytes = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry.size() > MAX_IMPORT_MEMBER_BYTES {
            bail!("Bundle member exceeds the expanded size limit");
        }
        let name = entry.name().to_string();
        if entry.is_dir() || name == "manifest.json" {
            continue;
        }
        let path = safe_join_zip_path(tmp_dir.path(), &name)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = File::create(&path)?;
        copy_import_member(
            &mut entry,
            &mut output,
            &mut staged_expanded_bytes,
            MAX_IMPORT_MEMBER_BYTES,
            MAX_IMPORT_EXPANDED_BYTES,
        )?;
        staged.insert(name, path);
    }

    let imported_db = staged
        .get("data/job_applier.db")
        .context("Bundle database member is missing")?;
    if let Some(expected_hash) = manifest
        .get("db_sha256")
        .and_then(serde_json::Value::as_str)
    {
        let actual_hash = format!("{:x}", Sha256::digest(fs::read(imported_db)?));
        if actual_hash != expected_hash {
            bail!("Bundle database checksum does not match its manifest");
        }
    }
    let database_schema = validate_import_database(imported_db)?;
    if let Some(schema) = manifest.get("schema_version") {
        let manifest_schema = schema
            .as_i64()
            .or_else(|| schema.as_str().and_then(|value| value.parse().ok()))
            .context("Bundle schema version is invalid")?;
        if manifest_schema > CURRENT_SCHEMA_VERSION {
            bail!(
                "Imported database schema {manifest_schema} is newer than supported schema {CURRENT_SCHEMA_VERSION}"
            );
        }
        if manifest_schema != database_schema {
            bail!("Bundle manifest schema does not match database schema");
        }
    }
    for name in ["data/candidate_profile.json", "data/master_resume.json"] {
        if let Some(path) = staged.get(name) {
            let _: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        }
    }

    run_migrations(Some(imported_db)).context("Imported database migrations failed")?;
    validate_supported_schema(imported_db).context("Migrated import database schema is invalid")?;
    let records = list_applications(None, Some(imported_db))?;
    let owned_folders = records
        .iter()
        .map(|record| record.folder_name.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut artifact_folders = std::collections::HashSet::new();
    for name in staged.keys().filter(|name| {
        name.starts_with("output/applications/") || name.starts_with("output/applied/")
    }) {
        let components = name.split('/').collect::<Vec<_>>();
        if components.len() < 4 || !owned_folders.contains(components[2]) {
            bail!("Artifact archive member is not owned by an imported application: {name}");
        }
        artifact_folders.insert(components[2].to_string());
    }
    let _queue_guard = crate::queue::queue_lock().lock().unwrap();
    if crate::queue::browser_job_active(custom_db_path)? {
        bail!("Refusing import while a browser job or lease is active");
    }
    let processed_records = {
        let imported = rusqlite::Connection::open(imported_db)?;
        let mut statement = imported.prepare("SELECT job_url, app_id FROM processed_jobs;")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    fs::create_dir_all(&root)?;
    ensure_no_symlink_components(&root).context("Import root must not contain symlinks")?;
    let data_root = root.join("data");
    let output_root = root.join("output");
    fs::create_dir_all(&data_root)?;
    fs::create_dir_all(&output_root)?;
    let data_transaction = tempfile::Builder::new()
        .prefix("job-applier-import-")
        .tempdir_in(&data_root)?;
    let output_transaction = tempfile::Builder::new()
        .prefix("job-applier-import-")
        .tempdir_in(&output_root)?;
    let data_new = data_transaction.path().join("new");
    let output_new = output_transaction.path().join("new");
    fs::create_dir(&data_new)?;
    fs::create_dir(&output_new)?;
    let mut pending_files = Vec::new();
    let mut imported_applications = 0;
    let mut imported_applied = 0;
    let mut names = staged.keys().cloned().collect::<Vec<_>>();
    names.sort();
    for (index, name) in names.iter().enumerate() {
        if name == "data/job_applier.db" {
            continue;
        }
        let source = &staged[name];
        let target =
            if name.starts_with("output/applications/") || name.starts_with("output/applied/") {
                if name.starts_with("output/applications/") {
                    imported_applications += 1;
                } else {
                    imported_applied += 1;
                }
                archive_target(&root, name)?
            } else if name == "data/processed_jobs.txt" {
                let target = archive_target(&root, name)?;
                let mut urls = std::collections::BTreeSet::new();
                if target.is_file() {
                    urls.extend(fs::read_to_string(&target)?.lines().map(str::to_owned));
                }
                urls.extend(fs::read_to_string(source)?.lines().map(str::to_owned));
                urls.retain(|url| !url.trim().is_empty());
                let staged_path = data_new.join(index.to_string());
                fs::write(
                    &staged_path,
                    format!("{}\n", urls.into_iter().collect::<Vec<_>>().join("\n")),
                )?;
                pending_files.push((staged_path, target));
                continue;
            } else if name == "data/applications_tracker.csv" {
                // Regenerated from merged SQLite rows after commit so bundle CSV never overwrites local rows.
                continue;
            } else if name.starts_with("data/") {
                let target = archive_target(&root, name)?;
                if matches!(
                    name.as_str(),
                    "data/candidate_profile.json" | "data/master_resume.json"
                ) && target.exists()
                {
                    continue;
                }
                target
            } else {
                continue;
            };
        let transaction = import_transaction_dir(
            &root,
            &target,
            data_transaction.path(),
            output_transaction.path(),
        )?;
        let staged_path = transaction.join("new").join(index.to_string());
        fs::copy(source, &staged_path)?;
        pending_files.push((staged_path, target));
    }

    let publication = crate::db::exclusive_db_operation(
        custom_db_path,
        std::time::Duration::from_secs(10),
        || {
            commit_import_publication(ImportPublication {
                root: &root,
                custom_db_path,
                pending_files: &pending_files,
                data_transaction,
                output_transaction,
                records: &records,
                processed_records: &processed_records,
                artifact_folders: &artifact_folders,
                manifest,
                imported_applications,
                imported_applied,
            })
            .map_err(|error| {
                if let Some(incomplete) = error.downcast_ref::<IncompleteRollback>() {
                    crate::db::DbError::IncompleteRollback(incomplete.clone())
                } else {
                    crate::db::DbError::Coordination(format!("{error:#}"))
                }
            })
        },
    );
    match publication {
        Ok(mut report) => {
            if let Err(error) = crate::tracker::sync_tracker_csv(
                custom_db_path,
                Some(&root.join("data").join("applications_tracker.csv")),
            ) {
                let warning =
                    format!("Failed to regenerate applications_tracker.csv after import: {error}");
                tracing::warn!(%error, "Failed to regenerate applications_tracker.csv after committed import");
                report.warnings.push(warning);
            }
            Ok(report)
        }
        Err(crate::db::DbError::IncompleteRollback(error)) => Err(anyhow::Error::new(error)),
        Err(error) => Err(error.into()),
    }
}

pub fn ensure_publication_recovery_complete(root: &Path) -> Result<()> {
    ensure_publication_recovery_complete_for_database(root, &root.join("data"))
}

pub fn ensure_publication_recovery_complete_for_database(
    root: &Path,
    database_parent: &Path,
) -> Result<()> {
    let mounts = [
        root.join("data"),
        root.join("output"),
        root.join(".browser_profile"),
        database_parent.to_path_buf(),
    ];
    let mut checked = std::collections::HashSet::new();
    for mount in mounts {
        if !checked.insert(mount.clone()) {
            continue;
        }
        let entries = match fs::read_dir(&mount) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reading recovery mount {}", mount.display()))
            }
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("job-applier-import-")
                || name.starts_with("job-applier-restore-"))
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            let path = entry.path();
            let has_marker = |name: &str| -> Result<bool> {
                match fs::symlink_metadata(path.join(name)) {
                    Ok(_) => Ok(true),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(error.into()),
                }
            };
            let has_rollback_files = match fs::read_dir(path.join("old")) {
                Ok(mut files) => files.next().transpose()?.is_some(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if has_marker("recovery-manifest.json")?
                || has_marker("publication-in-progress")?
                || has_rollback_files
            {
                bail!(
                    "recovery needed: inspect publication staging at {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

pub fn cleanup_stale_destination_staging(root: &Path) -> Result<()> {
    ensure_publication_recovery_complete(root)?;
    for mount in [
        root.join("data"),
        root.join("output"),
        root.join(".browser_profile"),
    ] {
        let Ok(entries) = fs::read_dir(mount) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("job-applier-import-")
                || name.starts_with("job-applier-restore-"))
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                continue;
            }
            let has_rollback_files = match fs::read_dir(path.join("old")) {
                Ok(mut files) => files.next().transpose()?.is_some(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if has_rollback_files {
                tracing::warn!(path = %path.display(), "Interrupted publication has rollback files; recovery needed, leaving staging directory");
                continue;
            }
            if entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    SystemTime::now()
                        .duration_since(modified)
                        .is_ok_and(|age| age > Duration::from_secs(24 * 60 * 60))
                })
            {
                fs::remove_dir_all(path)?;
            }
        }
    }
    Ok(())
}

/// Imports a portable bundle and returns the number of merged database records.
pub fn import_bundle(
    input_zip: &Path,
    custom_db_path: Option<&Path>,
    base_dir: Option<&Path>,
) -> Result<usize> {
    Ok(import_bundle_report(input_zip, custom_db_path, base_dir)?.merged_db_records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{init_db, upsert_application, ApplicationRecord};
    use crate::utils::now_local_str;
    use std::io::Cursor;

    fn write_test_bundle(path: &Path, database: &Path, manifest: &str, members: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        zip.start_file("manifest.json", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.start_file("data/job_applier.db", options).unwrap();
        zip.write_all(&fs::read(database).unwrap()).unwrap();
        for (name, bytes) in members {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn import_limits_compressed_size_member_count_and_stream_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let oversized = dir.path().join("oversized.zip");
        File::create(&oversized)
            .unwrap()
            .set_len(MAX_IMPORT_REQUEST_BYTES as u64 + 1)
            .unwrap();
        let error = import_bundle_report(&oversized, None, Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("compressed size limit"), "{error}");

        let too_many = dir.path().join("too-many.zip");
        let file = File::create(&too_many).unwrap();
        let mut archive = ZipWriter::new(file);
        for index in 0..=MAX_IMPORT_MEMBERS {
            archive
                .start_file(format!("member-{index}"), SimpleFileOptions::default())
                .unwrap();
        }
        archive.finish().unwrap();
        let error = import_bundle_report(&too_many, None, Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("member count limit"), "{error}");

        let mut member_total = 0;
        let mut output = Vec::new();
        let error = copy_import_member(
            &mut Cursor::new(b"12345"),
            &mut output,
            &mut member_total,
            4,
            8,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("member exceeds"), "{error}");
        let mut total = 7;
        let error = copy_import_member(&mut Cursor::new(b"12"), &mut output, &mut total, 4, 8)
            .unwrap_err()
            .to_string();
        assert!(error.contains("total expanded size limit"), "{error}");
    }

    #[test]
    fn import_rejects_newer_manifest_schema_without_mutating_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        let bundle = dir.path().join("newer.zip");
        write_test_bundle(
            &bundle,
            &source_db,
            &format!("{{\"schema_version\":{}}}", CURRENT_SCHEMA_VERSION + 1),
            &[],
        );
        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("newer than supported"), "{error}");
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn import_rejects_artifact_symlink_escape_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        let root = dir.path().join("restore");
        fs::create_dir_all(root.join("output")).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("output/applications")).unwrap();
        let bundle = dir.path().join("escape.zip");
        write_test_bundle(
            &bundle,
            &source_db,
            &format!("{{\"schema_version\":{CURRENT_SCHEMA_VERSION}}}"),
            &[("output/applications/escaped.txt", b"outside")],
        );

        let error = import_bundle_report(&bundle, Some(&destination_db), Some(&root))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Unsafe archive member path"), "{error}");
        assert!(!outside.join("escaped.txt").exists());
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn import_rejects_archive_symlink_members() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        let bundle = dir.path().join("symlink-member.zip");
        let mut archive = ZipWriter::new(File::create(&bundle).unwrap());
        let options = SimpleFileOptions::default();
        archive.start_file("manifest.json", options).unwrap();
        archive.write_all(b"{}").unwrap();
        archive.start_file("data/job_applier.db", options).unwrap();
        archive.write_all(&fs::read(&source_db).unwrap()).unwrap();
        archive
            .start_file(
                "output/applications/folder/link",
                options.unix_permissions(0o120777),
            )
            .unwrap();
        archive.write_all(b"../../outside").unwrap();
        archive.finish().unwrap();
        let mut bytes = fs::read(&bundle).unwrap();
        let position = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, window)| *window == b"PK\x01\x02")
            .find_map(|(position, _)| {
                let name_len =
                    u16::from_le_bytes([bytes[position + 28], bytes[position + 29]]) as usize;
                let name_start = position + 46;
                (bytes.get(name_start..name_start + name_len)
                    == Some(b"output/applications/folder/link"))
                .then_some(position)
            })
            .unwrap();
        bytes[position + 5] = 3;
        bytes[position + 38..position + 42].copy_from_slice(&(0o120777u32 << 16).to_le_bytes());
        fs::write(&bundle, bytes).unwrap();

        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("must not contain symlinks"), "{error}");
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
        assert!(!dir.path().join("outside").exists());
    }

    #[cfg(unix)]
    #[test]
    fn safe_artifact_file_rejects_symlinked_file() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("application");
        fs::create_dir_all(&folder).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("resume.pdf")).unwrap();

        let error = safe_artifact_file(&folder, "resume.pdf")
            .unwrap_err()
            .to_string();
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(fs::read(outside).unwrap(), b"secret");
    }

    #[cfg(unix)]
    #[test]
    fn safe_artifact_folder_rejects_symlinked_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let real_parent = dir.path().join("real");
        fs::create_dir_all(&real_parent).unwrap();
        let linked_parent = dir.path().join("linked");
        std::os::unix::fs::symlink(&real_parent, &linked_parent).unwrap();

        let error = safe_artifact_folder(&linked_parent.join("output/applications"), "app")
            .unwrap_err()
            .to_string();
        assert!(error.contains("symlink"), "{error}");
    }

    #[test]
    fn import_rejects_parent_traversal_and_bad_manifest_hash() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        let traversal = dir.path().join("traversal.zip");
        write_test_bundle(
            &traversal,
            &source_db,
            &format!("{{\"schema_version\":{CURRENT_SCHEMA_VERSION}}}"),
            &[("output/applications/../escaped.txt", b"outside")],
        );
        let error = import_bundle_report(&traversal, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Unsafe archive member"), "{error}");

        let bad_hash = dir.path().join("bad-hash.zip");
        write_test_bundle(
            &bad_hash,
            &source_db,
            &format!("{{\"schema_version\":{CURRENT_SCHEMA_VERSION},\"db_sha256\":\"bad\"}}"),
            &[],
        );
        let error = import_bundle_report(&bad_hash, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("checksum does not match"), "{error}");
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
    }

    fn test_application(id: &str, folder_name: &str) -> ApplicationRecord {
        ApplicationRecord {
            id: id.into(),
            company: "Acme".into(),
            title: "Rust Engineer".into(),
            job_url: "https://example.com/job/1".into(),
            platform: "example".into(),
            status: "pending".into(),
            submission_type: "manual".into(),
            folder_name: folder_name.into(),
            cv_filename: String::new(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now_local_str(),
            updated_at: now_local_str(),
        }
    }

    #[test]
    fn import_rejects_unreferenced_artifact_folder_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("owned", "Owned"), Some(&source_db)).unwrap();
        let target = dir.path().join("output/applications/Unowned/resume.pdf");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"local artifact").unwrap();
        let bundle = dir.path().join("unowned.zip");
        write_test_bundle(
            &bundle,
            &source_db,
            "{}",
            &[("output/applications/Unowned/resume.pdf", b"overwrite")],
        );

        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("not owned by an imported application"),
            "{error}"
        );
        assert_eq!(fs::read(target).unwrap(), b"local artifact");
    }

    #[test]
    fn import_rejects_same_id_job_or_folder_retargeting() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("same", "Original"), Some(&destination_db)).unwrap();
        let mut retargeted = test_application("same", "Replacement");
        retargeted.job_url = "https://example.com/job/2".into();
        upsert_application(&retargeted, Some(&source_db)).unwrap();
        let bundle = dir.path().join("retarget.zip");
        write_test_bundle(&bundle, &source_db, "{}", &[]);

        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot retarget existing application"),
            "{error}"
        );
        let existing = list_applications(None, Some(&destination_db)).unwrap();
        assert_eq!(existing[0].folder_name, "Original");
        assert_eq!(existing[0].job_url, "https://example.com/job/1");
    }

    #[test]
    fn import_rejects_unsafe_persisted_folder_name() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("bad", "../outside"), Some(&source_db)).unwrap();
        let bundle = dir.path().join("unsafe-folder.zip");
        write_test_bundle(&bundle, &source_db, "{}", &[]);

        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("unsafe folder_name"), "{error}");
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
        assert!(!dir.path().join("outside").exists());
    }

    #[test]
    fn import_rejects_shared_folder_ownership_and_mismatched_artifact_urls() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("a", "Shared"), Some(&source_db)).unwrap();
        upsert_application(&test_application("b", "Shared"), Some(&source_db)).unwrap();
        let bundle = dir.path().join("shared-folder.zip");
        write_test_bundle(&bundle, &source_db, "{}", &[]);
        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("share artifact folder"), "{error}");
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());

        let source_db = dir.path().join("marker-source.db");
        init_db(Some(&source_db)).unwrap();
        upsert_application(&test_application("marker", "Marker"), Some(&source_db)).unwrap();
        let marker_bundle = dir.path().join("marker-mismatch.zip");
        write_test_bundle(
            &marker_bundle,
            &source_db,
            "{}",
            &[(
                "output/applications/Marker/APPLY_HERE.txt",
                b"https://example.com/job/other",
            )],
        );
        let error = import_bundle_report(&marker_bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Artifact URL does not match"), "{error}");
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn import_rejects_existing_folder_owned_by_different_application() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("incoming", "Shared"), Some(&source_db)).unwrap();
        upsert_application(
            &test_application("existing", "Shared"),
            Some(&destination_db),
        )
        .unwrap();
        let bundle = dir.path().join("existing-folder.zip");
        write_test_bundle(&bundle, &source_db, "{}", &[]);

        let error = import_bundle_report(&bundle, Some(&destination_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("already owned by another application"),
            "{error}"
        );
        assert_eq!(
            list_applications(None, Some(&destination_db))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn import_rolls_back_published_files_and_database_on_publish_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("a", "A"), Some(&source_db)).unwrap();
        let root = dir.path().join("restore");
        let old_target = root.join("output/applications/A/first.txt");
        fs::create_dir_all(old_target.parent().unwrap()).unwrap();
        fs::write(&old_target, b"only old copy").unwrap();
        fs::write(
            root.join("output/applications/A/APPLY_HERE.txt"),
            "https://example.com/job/1",
        )
        .unwrap();
        fs::create_dir_all(root.join("output/applications/A/zz-block/collision")).unwrap();
        let bundle = dir.path().join("partial.zip");
        write_test_bundle(
            &bundle,
            &source_db,
            "{}",
            &[
                ("output/applications/A/first.txt", b"publish then rollback"),
                (
                    "output/applications/A/zz-block/collision",
                    b"not a regular destination",
                ),
            ],
        );

        FAIL_IMPORT_ROLLBACK_RENAME_TO
            .with(|target| *target.borrow_mut() = Some(old_target.clone()));
        let result = import_bundle_report(&bundle, Some(&destination_db), Some(&root));
        FAIL_IMPORT_ROLLBACK_RENAME_TO.with(|target| target.borrow_mut().take());
        let error = result.unwrap_err();
        assert!(error.downcast_ref::<IncompleteRollback>().is_some());
        assert!(!old_target.exists());
        let transaction = fs::read_dir(root.join("output"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("job-applier-import-")
            })
            .unwrap();
        assert_eq!(
            fs::read(transaction.join("old/0")).unwrap(),
            b"only old copy"
        );
        assert!(transaction.join("recovery-manifest.json").is_file());
        assert!(list_applications(None, Some(&destination_db))
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn sync_export_skips_symlinked_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        init_db(Some(&source_db)).unwrap();
        let root = dir.path().join("root");
        let artifact_dir = root.join("output/applications/normal");
        fs::create_dir_all(&artifact_dir).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, artifact_dir.join("linked.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("output/applications/external-dir"))
            .unwrap();

        let bundle = dir.path().join("export.zip");
        export_bundle(&bundle, Some(&source_db), Some(&root)).unwrap();
        let mut archive = ZipArchive::new(File::open(bundle).unwrap()).unwrap();
        assert!(archive
            .by_name("output/applications/normal/linked.txt")
            .is_err());
        assert!(archive
            .by_name("output/applications/external-dir/outside.txt")
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sync_export_is_private_and_cleans_staging_after_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        init_db(Some(&source_db)).unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let bundle = dir.path().join("private.zip");
        export_bundle(&bundle, Some(&source_db), Some(&root)).unwrap();
        assert_eq!(
            fs::metadata(&bundle).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("output")).unwrap();
        let failed_bundle = dir.path().join("failed.zip");
        assert!(export_bundle(&failed_bundle, Some(&source_db), Some(&root)).is_err());
        assert!(!failed_bundle.exists());
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("job-applier-export-")));
    }

    #[cfg(unix)]
    #[test]
    fn import_merges_without_replacing_live_database_file() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let root = dir.path().join("project");
        let live_db = root.join("data/job_applier.db");
        fs::create_dir_all(live_db.parent().unwrap()).unwrap();
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application("incoming", "incoming"), Some(&source_db)).unwrap();
        upsert_application(&test_application("existing", "existing"), Some(&live_db)).unwrap();
        let bundle = dir.path().join("merge.zip");
        write_test_bundle(&bundle, &source_db, "{}", &[]);
        let inode = fs::metadata(&live_db).unwrap().ino();

        let report = import_bundle_report(&bundle, Some(&live_db), Some(&root)).unwrap();

        let imported = list_applications(None, Some(&live_db)).unwrap();
        assert_eq!(report.merged_db_records, 1);
        assert_eq!(imported.len(), 2);
        assert_eq!(fs::metadata(&live_db).unwrap().ino(), inode);
    }

    #[cfg(unix)]
    #[test]
    fn import_stages_on_data_and_output_mounts_without_writing_project_root() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let destination_db = dir.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        upsert_application(&test_application("app", "app"), Some(&source_db)).unwrap();
        let root = dir.path().join("readonly-root");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("output")).unwrap();
        let bundle = dir.path().join("mounts.zip");
        write_test_bundle(
            &bundle,
            &source_db,
            "{}",
            &[
                ("data/applications_tracker.csv", b"tracker"),
                (
                    "output/applications/app/APPLY_HERE.txt",
                    b"https://example.com/job/1",
                ),
                ("output/applications/app/resume.pdf", b"resume"),
            ],
        );
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();

        import_bundle_report(&bundle, Some(&destination_db), Some(&root)).unwrap();

        let regenerated_csv =
            fs::read_to_string(root.join("data/applications_tracker.csv")).unwrap();
        assert!(regenerated_csv.starts_with("id,company,title,"));
        assert!(!regenerated_csv.contains("tracker"));
        assert_eq!(
            fs::read(root.join("output/applications/app/resume.pdf")).unwrap(),
            b"resume"
        );
        let data_entries = fs::read_dir(root.join("data"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        let output_entries = fs::read_dir(root.join("output"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(data_entries.len(), 1, "{data_entries:?}");
        assert!(data_entries.contains(&"applications_tracker.csv".into()));
        assert_eq!(output_entries.len(), 1, "{output_entries:?}");
        assert!(import_transaction_dir(
            &root,
            &root.join("data/applications_tracker.csv"),
            &root.join("data/stage"),
            &root.join("output/stage")
        )
        .unwrap()
        .starts_with(root.join("data")));
        assert!(import_transaction_dir(
            &root,
            &root.join("output/applications/app/resume.pdf"),
            &root.join("data/stage"),
            &root.join("output/stage")
        )
        .unwrap()
        .starts_with(root.join("output")));
    }

    #[test]
    fn import_publication_reservation_blocks_worker_writes_on_second_connection() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("publication.db");
        init_db(Some(&db_path)).unwrap();
        let mut importer = crate::db::get_connection(Some(&db_path)).unwrap();
        let transaction = begin_import_publication(&mut importer).unwrap();

        let worker = rusqlite::Connection::open(&db_path).unwrap();
        worker.busy_timeout(Duration::from_millis(10)).unwrap();
        let blocked = worker.execute(
            "UPDATE runtime_control SET is_paused = is_paused WHERE id = 1;",
            [],
        );
        assert!(
            matches!(blocked, Err(rusqlite::Error::SqliteFailure(ref error, _)) if error.code == rusqlite::ErrorCode::DatabaseBusy)
        );

        transaction.commit().unwrap();
        assert_eq!(
            worker
                .execute(
                    "UPDATE runtime_control SET is_paused = is_paused WHERE id = 1;",
                    [],
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn import_refuses_to_change_applications_during_browser_job() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        let root = dir.path().join("project");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application("incoming", "incoming"), Some(&source_db)).unwrap();
        upsert_application(&test_application("active", "active"), Some(&live_db)).unwrap();
        crate::queue::enqueue_job("active", "generic", 0, Some(&live_db)).unwrap();
        crate::queue::claim_next_job("worker", 60, Some(&live_db))
            .unwrap()
            .unwrap();
        let bundle = dir.path().join("active-job.zip");
        write_test_bundle(&bundle, &source_db, "{}", &[]);

        let error = import_bundle_report(&bundle, Some(&live_db), Some(&root)).unwrap_err();

        assert!(error.to_string().contains("browser job or lease is active"));
        assert_eq!(list_applications(None, Some(&live_db)).unwrap().len(), 1);
    }

    #[test]
    fn failed_import_rollback_preserves_old_copy_and_marks_recovery_needed() {
        let dir = tempfile::tempdir().unwrap();
        let transaction_dir = dir.path().join("data/job-applier-import-interrupted");
        fs::create_dir_all(transaction_dir.join("old")).unwrap();
        let target = dir.path().join("target.txt");
        let backup = transaction_dir.join("old/0");
        fs::write(&target, b"new data").unwrap();
        fs::write(&backup, b"only old copy").unwrap();
        let mut published = [PublishedFile {
            target: target.clone(),
            backup: Some(backup.clone()),
            transaction_dir: transaction_dir.clone(),
            installed: true,
        }];

        let error = rollback_published_files_with(&mut published, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();

        assert!(error.downcast_ref::<IncompleteRollback>().is_some());
        assert_eq!(fs::read(&backup).unwrap(), b"only old copy");
        assert!(transaction_dir.join("recovery-manifest.json").is_file());
        assert!(ensure_publication_recovery_complete(dir.path()).is_err());
    }

    #[test]
    fn stale_staging_with_rollback_files_is_retained_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("data/job-applier-import-interrupted");
        fs::create_dir_all(staging.join("old")).unwrap();
        fs::create_dir_all(staging.join("new")).unwrap();
        fs::write(staging.join("old/0"), b"previous live file").unwrap();
        File::open(&staging)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        let error = cleanup_stale_destination_staging(dir.path()).unwrap_err();
        assert!(error.to_string().contains("recovery needed"));
        assert_eq!(
            fs::read(staging.join("old/0")).unwrap(),
            b"previous live file"
        );
    }

    #[test]
    fn sync_export_import_roundtrip_preserves_application_and_artifact() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let source_db = source.path().join("source.db");
        let destination_db = destination.path().join("destination.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        let now = now_local_str();
        let record = ApplicationRecord {
            id: "sync-roundtrip".into(),
            company: "Acme".into(),
            title: "Rust Engineer".into(),
            job_url: "https://example.com/job/1".into(),
            platform: "example".into(),
            status: "pending".into(),
            submission_type: "manual".into(),
            folder_name: "Acme_Rust_1".into(),
            cv_filename: "resume.pdf".into(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now.clone(),
            updated_at: now,
        };
        upsert_application(&record, Some(&source_db)).unwrap();
        let source_artifact = source
            .path()
            .join("output/applications/Acme_Rust_1/resume.pdf");
        fs::create_dir_all(source_artifact.parent().unwrap()).unwrap();
        fs::write(
            source_artifact.parent().unwrap().join("APPLY_HERE.txt"),
            &record.job_url,
        )
        .unwrap();
        fs::write(&source_artifact, b"sample pdf").unwrap();

        let bundle = source.path().join("export.zip");
        let manifest = export_bundle(&bundle, Some(&source_db), Some(source.path())).unwrap();
        assert_eq!(manifest.applications_count, 1);
        assert_eq!(
            import_bundle(&bundle, Some(&destination_db), Some(destination.path())).unwrap(),
            1
        );
        let imported = list_applications(None, Some(&destination_db)).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].id, record.id);
        assert_eq!(imported[0].status, record.status);
        assert_eq!(
            fs::read(
                destination
                    .path()
                    .join("output/applications/Acme_Rust_1/resume.pdf")
            )
            .unwrap(),
            b"sample pdf"
        );
    }

    #[test]
    fn import_succeeds_with_warning_when_tracker_csv_sync_fails_post_commit() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let source_db = source.path().join("data/job_applier.db");
        let destination_db = destination.path().join("data/job_applier.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&destination_db)).unwrap();
        let now = now_local_str();
        upsert_application(
            &ApplicationRecord {
                id: "warn-app".into(),
                company: "Acme".into(),
                title: "Engineer".into(),
                job_url: "https://example.com/job/warn".into(),
                platform: "example".into(),
                status: "pending".into(),
                submission_type: "manual".into(),
                folder_name: "Acme_Warn".into(),
                cv_filename: String::new(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: now.clone(),
                updated_at: now,
            },
            Some(&source_db),
        )
        .unwrap();
        let bundle = source.path().join("export.zip");
        export_bundle(&bundle, Some(&source_db), Some(source.path())).unwrap();

        // Pre-create applications_tracker.csv as a directory so post-commit CSV write fails.
        fs::create_dir_all(destination.path().join("data/applications_tracker.csv")).unwrap();

        let report =
            import_bundle_report(&bundle, Some(&destination_db), Some(destination.path())).unwrap();
        assert_eq!(report.status, "success");
        assert_eq!(report.merged_db_records, 1);
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert!(
            report.warnings[0].contains("applications_tracker.csv"),
            "{:?}",
            report.warnings
        );
        assert_eq!(
            list_applications(None, Some(&destination_db))
                .unwrap()
                .len(),
            1
        );
    }
}
