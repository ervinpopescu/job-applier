use anyhow::{bail, Context, Result};
use chrono::{Datelike, NaiveDate, Utc};
use job_applier_core::db::{
    backup_db, canonicalize_url, get_db_path, get_schema_version, list_applications,
    run_migrations, validate_supported_schema, CURRENT_SCHEMA_VERSION,
};
use job_applier_core::locks::{
    ProfileOwnershipLock, RuntimeSingletonLock, CHROMIUM_SINGLETON_LOCKS,
};
use job_applier_core::queue::record_event;
use job_applier_core::sync::{
    cleanup_stale_destination_staging, ensure_no_symlink_components, safe_join_zip_path,
    validate_folder_name,
};
use job_applier_core::tracker::render_tracker_csv;
use job_applier_core::utils::{get_project_root, get_secret, now_utc_str};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

#[cfg(test)]
thread_local! {
    static FAIL_RESTORE_ROLLBACK_RENAME_TO: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

const PROFILE_EXCLUDES: &[&str] = &[".profile_ownership.lock", "lockfile"];

fn is_profile_excluded(name: &str) -> bool {
    PROFILE_EXCLUDES.contains(&name) || CHROMIUM_SINGLETON_LOCKS.contains(&name)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub version: String,
    pub exported_at: String,
    pub machine: String,
    pub os: String,
    pub schema_version: i64,
    pub files_count: usize,
    pub applications_count: usize,
    pub applied_count: usize,
    pub include_profile: bool,
    pub db_sha256: String,
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn encrypt_with_age(
    plaintext_path: &Path,
    output_path: &Path,
    recipient: &str,
) -> Result<PathBuf> {
    let recipient_clean = recipient.trim();
    if recipient_clean.is_empty() {
        bail!("Recipient public key cannot be empty");
    }

    let parsed: Box<dyn age::Recipient> = if recipient_clean.starts_with("ssh-") {
        Box::new(
            recipient_clean
                .parse::<age::ssh::Recipient>()
                .map_err(|e| anyhow::anyhow!("Invalid SSH age recipient: {e:?}"))?,
        )
    } else {
        Box::new(
            recipient_clean
                .parse::<age::x25519::Recipient>()
                .map_err(|e| anyhow::anyhow!("Invalid X25519 age recipient: {e}"))?,
        )
    };

    let plaintext = fs::read(plaintext_path)?;
    let encryptor = age::Encryptor::with_recipients(std::iter::once(parsed.as_ref()))
        .map_err(|e| anyhow::anyhow!("age encryptor init failed: {e}"))?;

    let parent = output_path
        .parent()
        .context("encrypted output has no parent")?;
    let (out_file, temp_path) = tempfile::Builder::new()
        .prefix(".backup-encrypt-")
        .tempfile_in(parent)?
        .into_parts();
    let mut writer = encryptor.wrap_output(out_file)?;
    writer.write_all(&plaintext)?;
    writer.finish()?;
    File::open(&temp_path)?.sync_all()?;
    temp_path.persist(output_path)?;
    File::open(parent)?.sync_all()?;
    Ok(output_path.to_path_buf())
}

pub fn decrypt_with_age(
    encrypted_path: &Path,
    output_path: &Path,
    identity_str: &str,
) -> Result<PathBuf> {
    let trimmed = identity_str.trim();
    let identities: Vec<Box<dyn age::Identity>> = if trimmed.contains("PRIVATE KEY") {
        let identity =
            age::ssh::Identity::from_buffer(std::io::BufReader::new(trimmed.as_bytes()), None)
                .map_err(|error| anyhow::anyhow!("Invalid SSH age identity: {error}"))?;
        vec![Box::new(identity)]
    } else {
        age::IdentityFile::from_buffer(std::io::BufReader::new(trimmed.as_bytes()))?
            .into_identities()?
    };
    if identities.is_empty() {
        bail!("Age identity file contains no identity keys");
    }

    let enc_file = File::open(encrypted_path)?;
    let decryptor = age::Decryptor::new(enc_file)?;
    let identity_refs = identities
        .iter()
        .map(|identity| identity.as_ref() as &dyn age::Identity);
    let mut reader = decryptor.decrypt(identity_refs)?;
    let mut out_file = File::create(output_path)?;
    std::io::copy(&mut reader, &mut out_file)?;
    Ok(output_path.to_path_buf())
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

fn artifact_allowed_in_backup(path: &Path, include_profile: bool) -> bool {
    include_profile || path.file_name().and_then(|name| name.to_str()) == Some("APPLY_HERE.txt")
}

fn plaintext_backup_forbidden(
    runtime_mode: &str,
    has_recipient: bool,
    allow_plaintext: bool,
) -> bool {
    runtime_mode.eq_ignore_ascii_case("service") && !has_recipient && !allow_plaintext
}

pub fn create_backup(
    output_dir: &Path,
    include_profile: bool,
    recipient: Option<&str>,
    custom_db_path: Option<&Path>,
    base_dir: Option<&Path>,
) -> Result<PathBuf> {
    let root = base_dir.map(PathBuf::from).unwrap_or_else(get_project_root);
    let profile_dir = root.join(".browser_profile");
    let _profile_lock = if include_profile {
        let mut lock = ProfileOwnershipLock::new(&profile_dir, "backup");
        lock.acquire().context(
            "Browser profile is actively locked; stop runtime before backing up profile",
        )?;
        Some(lock)
    } else {
        None
    };
    let final_recipient = recipient
        .map(str::to_string)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            ["BACKUP_AGE_RECIPIENT", "AGE_RECIPIENT"]
                .into_iter()
                .map(|name| get_secret(name, ""))
                .find(|value| !value.trim().is_empty())
        });
    let env_override = std::env::var("JOB_APPLIER_ALLOW_UNENCRYPTED_BACKUP")
        .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let runtime_mode = std::env::var("JOB_APPLIER_RUNTIME_MODE").unwrap_or_default();
    if plaintext_backup_forbidden(&runtime_mode, final_recipient.is_some(), env_override) {
        bail!("Service mode backup requires an age recipient unless plaintext backup is explicitly allowed");
    }

    fs::create_dir_all(output_dir)?;

    let tmp_dir = tempfile::Builder::new()
        .prefix("job-applier-backup-")
        .tempdir_in(output_dir)?;
    let db_snap = tmp_dir.path().join("job_applier.db");
    // SQLite online backup already captures a transactionally consistent snapshot
    // without mutating runtime_control pause state or racing concurrent pauses.
    backup_db(&db_snap, custom_db_path)?;

    if !include_profile {
        let connection = Connection::open(&db_snap)?;
        // Note: job_url in applications/processed_jobs, processed_jobs.txt, and APPLY_HERE.txt
        // are kept as-is so sync import ownership checks (canonicalize_url equality) and
        // APPLY_HERE.txt binding checks do not break for URLs with non-tracking query parameters.
        connection.execute_batch(
            "PRAGMA journal_mode=DELETE;
             BEGIN IMMEDIATE;
             UPDATE application_attempts
                SET profile_snapshot = '{}', resume_snapshot = '', artifact_revisions = NULL,
                    confirmation_evidence = NULL, error_details = NULL, worker_id = NULL,
                    browser_job_id = NULL;
             UPDATE approved_answers SET answer_value = '';
             UPDATE adapter_canaries SET approved_by = '', confirmation_evidence = '';
             UPDATE notifications
                SET title = '', message = '', url = NULL, details_json = NULL;
             UPDATE notification_outbox
                SET title = '', message = '', url = NULL, payload_json = NULL,
                    last_error = NULL, dedup_key = NULL;
             UPDATE runtime_control
                SET pending_verification_code = NULL, browser_url = NULL,
                    browser_page_text = NULL, manual_takeover_owner = NULL,
                    browser_worker_session_id = NULL, pause_request_id = NULL;
             UPDATE applications SET notes = '';
             UPDATE automation_jobs
                SET error_message = NULL, checkpoint = NULL, lease_owner = NULL;
             UPDATE automation_job_status
                SET step = '', worker_id = NULL, browser_job_id = NULL;
             UPDATE automation_events
                SET step = '', message = '[redacted]', details_json = NULL,
                    worker_id = NULL, browser_job_id = NULL;
             COMMIT;
             VACUUM;",
        )?;
        drop(connection);
    }

    let schema_version = get_schema_version(Some(&db_snap))?;
    let apps = list_applications(None, Some(&db_snap))?;
    let applied_count = apps.iter().filter(|a| a.status == "applied").count();
    let db_sha = sha256_file(&db_snap)?;

    let stamp = Utc::now().format("%Y%m%d_%H%M%S");
    let zip_name = format!("job_applier_backup_{stamp}.zip");
    let zip_path = tmp_dir.path().join(&zip_name);
    let file = File::create(&zip_path)?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let mut files_count = 1usize;
    zip.start_file("data/job_applier.db", opts)?;
    zip.write_all(&fs::read(&db_snap)?)?;

    let tracker_path = root.join("data").join("applications_tracker.csv");
    if tracker_path.is_file() {
        zip.start_file("data/applications_tracker.csv", opts)?;
        if include_profile {
            zip.write_all(&fs::read(tracker_path)?)?;
        } else {
            // Regenerate from the already-redacted snapshot so stale live CSV notes never leak.
            let redacted_csv = render_tracker_csv(&apps)?;
            zip.write_all(redacted_csv.as_bytes())?;
        }
        files_count += 1;
    }
    let processed_path = root.join("data").join("processed_jobs.txt");
    if processed_path.is_file() {
        zip.start_file("data/processed_jobs.txt", opts)?;
        zip.write_all(&fs::read(processed_path)?)?;
        files_count += 1;
    }
    if include_profile {
        for name in ["candidate_profile.json", "master_resume.json"] {
            let path = root.join("data").join(name);
            if path.is_file() {
                zip.start_file(format!("data/{name}"), opts)?;
                zip.write_all(&fs::read(path)?)?;
                files_count += 1;
            }
        }
    }

    for sub in ["output/applications", "output/applied"] {
        let p = root.join(sub);
        if !p.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&p).into_iter().flatten() {
            if entry.file_type().is_file()
                && artifact_allowed_in_backup(entry.path(), include_profile)
            {
                let rel = entry.path().strip_prefix(&root)?;
                zip.start_file(rel.to_string_lossy().replace('\\', "/"), opts)?;
                zip.write_all(&fs::read(entry.path())?)?;
                files_count += 1;
            }
        }
    }

    if include_profile && profile_dir.is_dir() {
        for entry in WalkDir::new(&profile_dir).into_iter().flatten() {
            if entry.file_type().is_file() {
                let fname = entry.file_name().to_string_lossy();
                if is_profile_excluded(&fname) {
                    continue;
                }
                let rel = entry.path().strip_prefix(&profile_dir)?;
                if let Ok(bytes) = fs::read(entry.path()) {
                    zip.start_file(
                        format!("profile/{}", rel.to_string_lossy().replace('\\', "/")),
                        opts,
                    )?;
                    zip.write_all(&bytes)?;
                    files_count += 1;
                }
            }
        }
    }

    let manifest = BackupManifest {
        version: "1.0.0".to_string(),
        exported_at: now_utc_str(),
        machine: std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string()),
        os: std::env::consts::OS.to_string(),
        schema_version,
        files_count,
        applications_count: apps.len(),
        applied_count,
        include_profile,
        db_sha256: db_sha,
    };

    zip.start_file("manifest.json", opts)?;
    zip.write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;
    zip.finish()?.sync_all()?;
    if final_recipient.is_none() {
        set_owner_only_permissions(&zip_path)?;
    }

    let final_path = if let Some(recipient) = final_recipient {
        let encrypted_path = output_dir.join(format!("{zip_name}.age"));
        encrypt_with_age(&zip_path, &encrypted_path, &recipient)?;
        encrypted_path
    } else {
        let final_path = output_dir.join(&zip_name);
        fs::rename(&zip_path, &final_path)?;
        File::open(output_dir)?.sync_all()?;
        final_path
    };

    let _ = record_event(
        None,
        None,
        "backup_created",
        "INFO",
        "ops_backup",
        &format!("Created backup {}", final_path.display()),
        None,
        custom_db_path,
    );
    Ok(final_path)
}

struct RestoreFile {
    staged: Option<PathBuf>,
    target: PathBuf,
    transaction_dir: PathBuf,
    directory: bool,
}

struct PublishedRestoreFile {
    target: PathBuf,
    backup: Option<PathBuf>,
    transaction_dir: PathBuf,
    directory: bool,
    target_created: bool,
    installed: bool,
    installed_paths: Vec<PathBuf>,
}

fn reject_symlinked_restore_path(root: &Path, target: &Path) -> Result<()> {
    ensure_no_symlink_components(root).context("Restore destination root contains a symlink")?;
    let canonical_root = root.canonicalize()?;
    let relative = target
        .strip_prefix(root)
        .context("restore path escapes root")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            bail!("Unsafe restore destination path");
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("Restore destination contains a symlink")
            }
            Ok(_) if !current.canonicalize()?.starts_with(&canonical_root) => {
                bail!("Restore destination escapes its root")
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn rollback_restore_files(files: &mut [PublishedRestoreFile]) -> Result<()> {
    rollback_restore_files_with(files, |from, to| {
        #[cfg(test)]
        if FAIL_RESTORE_ROLLBACK_RENAME_TO.with(|target| target.borrow().as_deref() == Some(to)) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        fs::rename(from, to)
    })
}

fn rollback_restore_files_with(
    files: &mut [PublishedRestoreFile],
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let mut failures = Vec::new();
    for file in files.iter_mut().rev() {
        if file.directory {
            for path in file.installed_paths.iter().rev() {
                let result = match fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
                    Ok(_) => fs::remove_file(path),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    failures.push(format!("remove {}: {error}", path.display()));
                }
            }
            if let Some(backup) = &file.backup {
                match fs::read_dir(backup) {
                    Ok(entries) => {
                        for entry in entries {
                            match entry {
                                Ok(entry) => {
                                    let target = file.target.join(entry.file_name());
                                    if let Err(error) = rename(&entry.path(), &target) {
                                        failures
                                            .push(format!("restore {}: {error}", target.display()));
                                    }
                                }
                                Err(error) => {
                                    failures.push(format!("read {}: {error}", backup.display()))
                                }
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => failures.push(format!("read {}: {error}", backup.display())),
                }
            }
            if file.target_created {
                if let Err(error) = fs::remove_dir(&file.target) {
                    failures.push(format!("remove {}: {error}", file.target.display()));
                }
            }
        } else {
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
    }
    if failures.is_empty() {
        return Ok(());
    }
    let reason = failures.join("; ");
    for transaction_dir in files
        .iter()
        .map(|file| &file.transaction_dir)
        .collect::<HashSet<_>>()
    {
        if let Err(error) =
            job_applier_core::sync::write_recovery_manifest(transaction_dir, &reason)
        {
            failures.push(format!("write recovery manifest: {error}"));
        }
    }
    Err(job_applier_core::sync::IncompleteRollback::new(failures.join("; ")).into())
}

fn rollback_restore_error(
    files: &mut [PublishedRestoreFile],
    cause: anyhow::Error,
) -> anyhow::Error {
    match rollback_restore_files(files) {
        Ok(()) => cause,
        Err(error) => error.context(format!("publication failed: {cause}")),
    }
}

fn publish_restore_files(files: &[RestoreFile], root: &Path) -> Result<()> {
    for file in files {
        fs::create_dir_all(file.transaction_dir.join("old"))?;
        if file
            .staged
            .as_ref()
            .is_some_and(|staged| !staged.starts_with(&file.transaction_dir))
        {
            bail!("Restore staging file is outside its destination mount");
        }
        if file.target.starts_with(root.join("data"))
            && !file.transaction_dir.starts_with(root.join("data"))
        {
            bail!("Restore database staging is outside the data mount");
        }
        if file.target.starts_with(root.join("output"))
            && !file.transaction_dir.starts_with(root.join("output"))
        {
            bail!("Restore artifact staging is outside the output mount");
        }
        if file.target == root.join(".browser_profile") && !file.transaction_dir.starts_with(root) {
            bail!("Restore profile staging is outside the project root");
        }
    }
    for transaction_dir in files
        .iter()
        .map(|file| &file.transaction_dir)
        .collect::<HashSet<_>>()
    {
        fs::write(
            transaction_dir.join("publication-in-progress"),
            b"publishing",
        )?;
    }
    let mut published = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if file.target.starts_with(root) {
            if let Err(error) = reject_symlinked_restore_path(root, &file.target) {
                return Err(rollback_restore_error(&mut published, error));
            }
        }
        let parent = file
            .target
            .parent()
            .context("restore target has no parent")?;
        if let Err(error) = fs::create_dir_all(parent) {
            return Err(rollback_restore_error(&mut published, error.into()));
        }
        let backup = match fs::symlink_metadata(&file.target) {
            Ok(metadata)
                if metadata.file_type().is_symlink() || metadata.is_dir() != file.directory =>
            {
                return Err(rollback_restore_error(
                    &mut published,
                    anyhow::anyhow!("Restore target has an unexpected file type"),
                ));
            }
            Ok(_) => Some(file.transaction_dir.join("old").join(index.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if file.directory {
                    fs::create_dir_all(&file.target)?;
                }
                None
            }
            Err(error) => {
                return Err(rollback_restore_error(&mut published, error.into()));
            }
        };
        published.push(PublishedRestoreFile {
            target: file.target.clone(),
            backup: backup.clone(),
            transaction_dir: file.transaction_dir.clone(),
            directory: file.directory,
            target_created: backup.is_none() && file.directory,
            installed: false,
            installed_paths: Vec::new(),
        });
        let current = published
            .last_mut()
            .expect("restore publication entry inserted");
        let result = (|| -> Result<()> {
            if file.directory {
                let staged = file
                    .staged
                    .as_ref()
                    .context("restore tree has no staging path")?;
                if let Some(backup) = &backup {
                    fs::create_dir(backup)?;
                    for entry in fs::read_dir(&file.target)? {
                        let entry = entry?;
                        let source = entry.path();
                        if source == file.transaction_dir
                            || (file
                                .target
                                .file_name()
                                .is_some_and(|name| name == ".browser_profile")
                                && entry.file_name() == ".profile_ownership.lock")
                        {
                            continue;
                        }
                        fs::rename(&source, backup.join(entry.file_name()))?;
                    }
                }
                for entry in fs::read_dir(staged)? {
                    let entry = entry?;
                    let target = file.target.join(entry.file_name());
                    fs::rename(entry.path(), &target)?;
                    current.installed_paths.push(target);
                }
            } else {
                if let Some(backup) = &backup {
                    fs::rename(&file.target, backup)?;
                }
                if let Some(staged) = &file.staged {
                    fs::rename(staged, &file.target)?;
                    current.installed = true;
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            return Err(rollback_restore_error(&mut published, error));
        }
    }

    let cleanup = (|| -> Result<()> {
        for file in &published {
            if let Some(backup) = &file.backup {
                if file.directory {
                    fs::remove_dir_all(backup)?;
                } else {
                    fs::remove_file(backup)?;
                }
            }
            if let Some(parent) = file.target.parent() {
                if let Ok(directory) = File::open(parent) {
                    let _ = directory.sync_all();
                }
            }
        }
        for transaction_dir in files
            .iter()
            .map(|file| &file.transaction_dir)
            .collect::<HashSet<_>>()
        {
            fs::remove_dir(transaction_dir.join("old"))?;
            fs::remove_file(transaction_dir.join("publication-in-progress"))?;
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        let reason = format!("restore publication cleanup failed: {error}");
        for directory in files
            .iter()
            .map(|file| &file.transaction_dir)
            .collect::<HashSet<_>>()
        {
            let _ = job_applier_core::sync::write_recovery_manifest(directory, &reason);
        }
        return Err(job_applier_core::sync::IncompleteRollback::new(reason).into());
    }
    Ok(())
}

fn validate_restore_artifacts(staged_members: &[(String, PathBuf)], database: &Path) -> Result<()> {
    let records = list_applications(None, Some(database))?;
    let mut owners = std::collections::HashMap::new();
    for record in records {
        validate_folder_name(&record.folder_name)?;
        if owners
            .insert(record.folder_name.clone(), record.job_url)
            .is_some()
        {
            bail!(
                "Backup applications share artifact folder {}",
                record.folder_name
            );
        }
    }
    let mut artifact_folders = HashSet::new();
    for (name, _) in staged_members.iter().filter(|(name, _)| {
        name.starts_with("output/applications/") || name.starts_with("output/applied/")
    }) {
        let components = name.split('/').collect::<Vec<_>>();
        if components.len() < 4 || !owners.contains_key(components[2]) {
            bail!("Backup artifact member is not owned by an application: {name}");
        }
        artifact_folders.insert(components[2].to_string());
    }
    for folder in artifact_folders {
        let owner_url = &owners[&folder];
        let mut marker_found = false;
        for kind in ["applications", "applied"] {
            let marker_name = format!("output/{kind}/{folder}/APPLY_HERE.txt");
            if let Some((_, marker)) = staged_members.iter().find(|(name, _)| name == &marker_name)
            {
                marker_found = true;
                let marker_url = fs::read_to_string(marker)?;
                if canonicalize_url(marker_url.trim()) != canonicalize_url(owner_url) {
                    bail!("Backup artifact URL does not match application URL for folder {folder}");
                }
            }
        }
        if !marker_found {
            bail!("Backup artifacts for folder {folder} require APPLY_HERE.txt URL binding");
        }
    }
    Ok(())
}

fn validate_staged_queue(path: &Path) -> Result<()> {
    let mut connection = Connection::open(path)?;
    let transaction = connection.transaction()?;
    transaction.query_row("SELECT id FROM runtime_control WHERE id = 1;", [], |row| {
        row.get::<_, i64>(0)
    })?;
    let _: i64 = transaction.query_row("SELECT COUNT(*) FROM automation_jobs;", [], |row| {
        row.get(0)
    })?;
    transaction.execute(
        "INSERT INTO applications (
             id, company, title, job_url, folder_name, created_at, updated_at
         ) VALUES ('restore-validation-app', 'Restore', 'Validation',
                   'https://restore-validation.invalid/', 'restore-validation', 'now', 'now');",
        [],
    )?;
    transaction.execute(
        "INSERT INTO automation_jobs (id, app_id, created_at, updated_at)
         VALUES ('restore-validation-job', 'restore-validation-app', 'now', 'now');",
        [],
    )?;
    let state: String = transaction.query_row(
        "SELECT state FROM automation_jobs WHERE id = 'restore-validation-job';",
        [],
        |row| row.get(0),
    )?;
    if state != "ready" {
        bail!("Backup queue does not produce a readable ready job");
    }
    transaction.execute(
        "UPDATE automation_jobs SET state = 'claimed', lease_owner = 'restore-validation'
         WHERE id = 'restore-validation-job';",
        [],
    )?;
    transaction.execute(
        "INSERT INTO automation_events (event_type, message, created_at)
         VALUES ('restore-validation', 'probe', 'now');",
        [],
    )?;
    let (event_id, event_type, message): (i64, String, String) = transaction.query_row(
        "SELECT id, event_type, message FROM automation_events WHERE event_type = 'restore-validation';",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if event_id <= 0 || event_type != "restore-validation" || message != "probe" {
        bail!("Backup automation event table failed its write/read probe");
    }
    transaction.rollback()?;
    Ok(())
}

pub fn restore_backup(
    archive_path: &Path,
    identity: Option<&str>,
    custom_db_path: Option<&Path>,
    base_dir: Option<&Path>,
) -> Result<BackupManifest> {
    let root = base_dir.map(PathBuf::from).unwrap_or_else(get_project_root);
    fs::create_dir_all(&root)?;
    let tmp_dir = tempfile::tempdir()?;

    let zip_to_read = if archive_path.extension().and_then(|e| e.to_str()) == Some("age") {
        let id_str = identity
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                [
                    "AGE_IDENTITY",
                    "AGE_SECRET_KEY",
                    "age_secret_key",
                    "age_identity",
                    "BACKUP_AGE_IDENTITY",
                ]
                .into_iter()
                .map(|name| get_secret(name, ""))
                .find(|value| !value.trim().is_empty())
            })
            .context("Encrypted .age backup requires an identity key")?;
        let dec = tmp_dir.path().join("decrypted.zip");
        decrypt_with_age(archive_path, &dec, &id_str)?;
        dec
    } else {
        archive_path.to_path_buf()
    };

    let mut archive = ZipArchive::new(File::open(&zip_to_read)?)?;
    let profile_dir = root.join(".browser_profile");
    let mut names = HashSet::new();
    let mut manifest = None;
    let extracted = tempfile::tempdir_in(tmp_dir.path())?;
    let mut staged_members = Vec::new();
    let mut staged_db = None;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().to_owned();
        if !names.insert(name.clone()) {
            bail!("Backup contains duplicate archive members");
        }
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("Backup archive must not contain symlinks");
        }
        if name == "manifest.json" {
            let mut raw = String::new();
            entry.read_to_string(&mut raw)?;
            manifest = Some(serde_json::from_str::<BackupManifest>(&raw)?);
            continue;
        }
        let is_database = name == "data/job_applier.db";
        let is_artifact =
            name.starts_with("output/applications/") || name.starts_with("output/applied/");
        let is_profile = name.starts_with("profile/");
        let is_data_sidecar = matches!(
            name.as_str(),
            "data/applications_tracker.csv"
                | "data/processed_jobs.txt"
                | "data/candidate_profile.json"
                | "data/master_resume.json"
        );
        if !is_database && !is_artifact && !is_profile && !is_data_sidecar {
            bail!("Unexpected backup archive member: {name}");
        }
        safe_join_zip_path(extracted.path(), &name)?;
        if is_artifact || is_data_sidecar {
            let target = safe_join_zip_path(&root, &name)?;
            reject_symlinked_restore_path(&root, &target)?;
        } else if is_profile {
            let relative = name
                .strip_prefix("profile/")
                .context("invalid profile path")?;
            let target = safe_join_zip_path(&profile_dir, relative)?;
            reject_symlinked_restore_path(&root, &target)?;
            if !entry.is_dir()
                && target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_profile_excluded)
            {
                bail!("Backup contains reserved profile member: {name}");
            }
        }
        if entry.is_dir() {
            continue;
        }
        let staged = safe_join_zip_path(extracted.path(), &name)?;
        if let Some(parent) = staged.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = File::create(&staged)?;
        std::io::copy(&mut entry, &mut output)?;
        if is_database {
            staged_db = Some(staged);
        } else if is_artifact || is_profile || is_data_sidecar {
            staged_members.push((name, staged));
        }
    }

    let manifest = manifest.context("Backup archive missing manifest.json")?;
    if manifest.schema_version > CURRENT_SCHEMA_VERSION {
        bail!(
            "Refusing restore: archive schema v{} is newer than supported v{}",
            manifest.schema_version,
            CURRENT_SCHEMA_VERSION
        );
    }
    let staged_db = staged_db.context("Backup archive missing data/job_applier.db")?;
    if manifest.db_sha256.trim().is_empty() {
        bail!("Backup archive is missing the database checksum");
    }
    let actual_hash = sha256_file(&staged_db)?;
    if actual_hash != manifest.db_sha256 {
        bail!(
            "Backup DB SHA-256 mismatch (expected {}, got {actual_hash})",
            manifest.db_sha256
        );
    }
    let database_schema = get_schema_version(Some(&staged_db))?;
    if database_schema > CURRENT_SCHEMA_VERSION {
        bail!(
            "Refusing restore: database schema v{database_schema} is newer than supported v{CURRENT_SCHEMA_VERSION}"
        );
    }
    if database_schema != manifest.schema_version {
        bail!("Backup manifest schema does not match database schema");
    }
    validate_supported_schema(&staged_db).context("Backup database schema is invalid")?;
    let connection = Connection::open(&staged_db)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        bail!("Backup database failed integrity check");
    }
    drop(connection);
    run_migrations(Some(&staged_db)).context("Backup database migrations failed")?;
    validate_supported_schema(&staged_db).context("Migrated backup database schema is invalid")?;
    validate_restore_artifacts(&staged_members, &staged_db)?;
    validate_staged_queue(&staged_db)?;
    let staged_schema = get_schema_version(Some(&staged_db))?;

    let has_profile = staged_members
        .iter()
        .any(|(name, _)| name.starts_with("profile/"));
    for (name, staged) in &staged_members {
        match name.as_str() {
            "data/candidate_profile.json" | "data/master_resume.json" => {
                let _: serde_json::Value = serde_json::from_slice(&fs::read(staged)?)?;
            }
            "data/applications_tracker.csv" | "data/processed_jobs.txt" => {
                let _ = fs::read_to_string(staged)?;
            }
            _ => {}
        }
    }
    let _profile_lock = if has_profile {
        let mut lock = ProfileOwnershipLock::new(&profile_dir, "restore");
        lock.acquire()?;
        Some(lock)
    } else {
        None
    };
    let target_db = get_db_path(custom_db_path);
    if fs::symlink_metadata(&target_db).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!("Live database path must not be a symlink");
    }
    let db_parent = target_db
        .parent()
        .context("database target has no parent")?;
    fs::create_dir_all(db_parent)?;
    let db_stage_dir = tempfile::Builder::new()
        .prefix("job-applier-restore-")
        .tempdir_in(db_parent)?;
    let staged_db_target = db_stage_dir.path().join("job_applier.db");
    fs::copy(&staged_db, &staged_db_target)?;
    File::open(&staged_db_target)?.sync_all()?;

    let output_root = root.join("output");
    fs::create_dir_all(&output_root)?;
    let has_data_sidecars = staged_members
        .iter()
        .any(|(name, _)| name.starts_with("data/"));
    let data_root = root.join("data");
    let data_stage = if has_data_sidecars {
        fs::create_dir_all(&data_root)?;
        Some(
            tempfile::Builder::new()
                .prefix("job-applier-restore-")
                .tempdir_in(&data_root)?,
        )
    } else {
        None
    };
    let profile_stage = if has_profile {
        Some(
            tempfile::Builder::new()
                .prefix("job-applier-restore-")
                .tempdir_in(&profile_dir)?,
        )
    } else {
        None
    };
    let artifact_stage = tempfile::Builder::new()
        .prefix("job-applier-restore-")
        .tempdir_in(&output_root)?;
    let profile_tree = profile_stage
        .as_ref()
        .map(|stage| stage.path().join("tree"));
    let application_tree = artifact_stage.path().join("applications-tree");
    let applied_tree = artifact_stage.path().join("applied-tree");
    if let Some(tree) = &profile_tree {
        fs::create_dir_all(tree)?;
    }
    fs::create_dir_all(&application_tree)?;
    fs::create_dir_all(&applied_tree)?;
    let mut restore_files = vec![RestoreFile {
        staged: Some(staged_db_target),
        target: target_db.clone(),
        transaction_dir: db_stage_dir.path().to_path_buf(),
        directory: false,
    }];
    for suffix in ["-wal", "-shm"] {
        restore_files.push(RestoreFile {
            staged: None,
            target: PathBuf::from(format!("{}{suffix}", target_db.display())),
            transaction_dir: db_stage_dir.path().to_path_buf(),
            directory: false,
        });
    }
    if let (Some(tree), Some(stage)) = (&profile_tree, &profile_stage) {
        restore_files.push(RestoreFile {
            staged: Some(tree.clone()),
            target: profile_dir.clone(),
            transaction_dir: stage.path().to_path_buf(),
            directory: true,
        });
    }
    for (tree, kind) in [
        (&application_tree, "applications"),
        (&applied_tree, "applied"),
    ] {
        restore_files.push(RestoreFile {
            staged: Some(tree.clone()),
            target: output_root.join(kind),
            transaction_dir: artifact_stage.path().to_path_buf(),
            directory: true,
        });
    }
    for (index, (name, source)) in staged_members.iter().enumerate() {
        let (target, stage, transaction_dir) = if let Some(relative) = name.strip_prefix("profile/")
        {
            let archive_target = safe_join_zip_path(&profile_dir, relative)?;
            let relative = archive_target
                .strip_prefix(&profile_dir)?
                .to_str()
                .context("invalid profile path")?
                .to_string();
            let tree = profile_tree.as_ref().expect("profile stage allocated");
            (
                archive_target,
                safe_join_zip_path(tree, &relative)?,
                profile_stage
                    .as_ref()
                    .expect("profile stage allocated")
                    .path(),
            )
        } else if name.starts_with("output/applications/") {
            let archive_target = safe_join_zip_path(&root, name)?;
            let relative = archive_target
                .strip_prefix(output_root.join("applications"))?
                .to_str()
                .context("invalid artifact path")?
                .to_string();
            (
                archive_target,
                safe_join_zip_path(&application_tree, &relative)?,
                artifact_stage.path(),
            )
        } else if name.starts_with("output/applied/") {
            let archive_target = safe_join_zip_path(&root, name)?;
            let relative = archive_target
                .strip_prefix(output_root.join("applied"))?
                .to_str()
                .context("invalid artifact path")?
                .to_string();
            (
                archive_target,
                safe_join_zip_path(&applied_tree, &relative)?,
                artifact_stage.path(),
            )
        } else if name.starts_with("data/") {
            let target = safe_join_zip_path(&root, name)?;
            let transaction_dir = data_stage.as_ref().expect("data stage allocated").path();
            (
                target,
                transaction_dir.join(index.to_string()),
                transaction_dir,
            )
        } else {
            let target = safe_join_zip_path(&root, name)?;
            let transaction_dir = artifact_stage.path();
            (
                target,
                transaction_dir.join(index.to_string()),
                transaction_dir,
            )
        };
        let is_artifact =
            name.starts_with("output/applications/") || name.starts_with("output/applied/");
        if !name.starts_with("profile/") && !is_artifact {
            reject_symlinked_restore_path(&root, &target)?;
        }
        if let Some(parent) = stage.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, &stage)?;
        File::open(&stage)?.sync_all()?;
        if !name.starts_with("profile/") && !is_artifact {
            restore_files.push(RestoreFile {
                staged: Some(stage),
                target,
                transaction_dir: transaction_dir.to_path_buf(),
                directory: false,
            });
        }
    }

    let live_db_path = get_db_path(custom_db_path);
    let publication = job_applier_core::db::exclusive_db_operation(
        custom_db_path,
        Duration::from_secs(10),
        || {
            cleanup_stale_destination_staging(&root)
                .map_err(|error| job_applier_core::db::DbError::Coordination(error.to_string()))?;
            job_applier_core::sync::ensure_publication_recovery_complete_for_database(
                &root, db_parent,
            )
            .map_err(|error| job_applier_core::db::DbError::Coordination(error.to_string()))?;
            if (!has_profile && ProfileOwnershipLock::is_locked(&profile_dir))
                || RuntimeSingletonLock::is_locked(Some(
                    &root.join("data").join(".runtime_singleton.lock"),
                ))
            {
                return Err(job_applier_core::db::DbError::Coordination(
                    "Refusing restore while a runtime or worker holds the browser profile or singleton lock"
                        .into(),
                ));
            }
            let (job_active, live_schema) = read_only_live_restore_precheck(&live_db_path)?;
            if job_active {
                return Err(job_applier_core::db::DbError::Coordination(
                    "Refusing restore while a browser job or lease is active".into(),
                ));
            }
            if live_schema > staged_schema {
                return Err(job_applier_core::db::DbError::Coordination(format!(
                    "Refusing restore downgrade from schema {live_schema} to {staged_schema}"
                )));
            }
            publish_restore_files(&restore_files, &root).map_err(|error| {
                if let Some(incomplete) =
                    error.downcast_ref::<job_applier_core::sync::IncompleteRollback>()
                {
                    job_applier_core::db::DbError::IncompleteRollback(incomplete.clone())
                } else {
                    job_applier_core::db::DbError::Coordination(error.to_string())
                }
            })
        },
    );
    if let Err(error) = publication {
        let error = match error {
            job_applier_core::db::DbError::IncompleteRollback(incomplete) => {
                anyhow::Error::new(incomplete)
            }
            other => anyhow::Error::from(other),
        };
        if error
            .downcast_ref::<job_applier_core::sync::IncompleteRollback>()
            .is_some()
        {
            let _ = db_stage_dir.keep();
            if let Some(stage) = data_stage {
                let _ = stage.keep();
            }
            if let Some(stage) = profile_stage {
                let _ = stage.keep();
            }
            let _ = artifact_stage.keep();
        }
        return Err(error);
    }

    Ok(manifest)
}

fn is_wholly_unreadable_sqlite_file(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
            )
    )
}

fn read_only_live_restore_precheck(
    db_path: &Path,
) -> std::result::Result<(bool, i64), job_applier_core::db::DbError> {
    if !db_path.exists() {
        return Ok((false, 0));
    }
    if !db_path.is_file() {
        return Err(job_applier_core::db::DbError::Coordination(format!(
            "Refusing restore: live database path is not a regular file: {}",
            db_path.display()
        )));
    }
    let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(conn) => conn,
        Err(rusqlite::Error::SqliteFailure(ffi_err, _))
            if ffi_err.code == rusqlite::ErrorCode::NotADatabase =>
        {
            return Ok((false, 0));
        }
        Err(error) => {
            return Err(job_applier_core::db::DbError::Coordination(format!(
                "Refusing restore: unable to open live database for precheck ({error})"
            )));
        }
    };
    conn.busy_timeout(Duration::from_secs(5))?;

    let tables: HashSet<String> =
        match (|| -> std::result::Result<HashSet<String>, rusqlite::Error> {
            let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table';")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect()
        })() {
            Ok(tables) => tables,
            Err(error) if is_wholly_unreadable_sqlite_file(&error) => {
                return Ok((false, 0));
            }
            Err(error) => {
                return Err(job_applier_core::db::DbError::Coordination(format!(
                    "Refusing restore: unable to inspect live database schema ({error})"
                )));
            }
        };

    let live_schema = if tables.contains("schema_migrations") {
        conn.query_row("SELECT MAX(version) FROM schema_migrations;", [], |row| {
            row.get::<_, Option<i64>>(0)
        })
        .map_err(|error| {
            job_applier_core::db::DbError::Coordination(format!(
                "Refusing restore: live schema_migrations precheck failed ({error})"
            ))
        })?
        .unwrap_or(0)
    } else if tables.contains("applications") {
        conn.query_row("SELECT 1 FROM applications LIMIT 1;", [], |_| Ok(()))
            .map_or_else(
                |error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(1),
                    other => Err(job_applier_core::db::DbError::Coordination(format!(
                        "Refusing restore: live applications precheck failed ({other})"
                    ))),
                },
                |()| Ok(1),
            )?
    } else {
        0
    };

    if tables.contains("automation_jobs") {
        let lease_active = conn
            .query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM automation_jobs WHERE is_cancelled = 0
                       AND state IN ('claimed', 'navigating', 'filling', 'validating', 'submit_intent',
                                     'verifying', 'auth_required', 'mfa_required', 'captcha_required',
                                     'unknown_question', 'ambiguous_submission')
                       AND lease_owner IS NOT NULL AND lease_expires_at IS NOT NULL
                       AND datetime(lease_expires_at) > datetime('now')
                 );",
                [],
                |row| row.get::<_, i64>(0).map(|value| value != 0),
            )
            .map_err(|error| {
                job_applier_core::db::DbError::Coordination(format!(
                    "Refusing restore: live automation_jobs lease precheck failed ({error})"
                ))
            })?;
        if lease_active {
            return Ok((true, live_schema));
        }
    }

    if tables.contains("runtime_control") {
        let mut stmt = conn
            .prepare("PRAGMA table_info(runtime_control);")
            .map_err(|error| {
                job_applier_core::db::DbError::Coordination(format!(
                    "Refusing restore: live runtime_control schema precheck failed ({error})"
                ))
            })?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|error| {
                job_applier_core::db::DbError::Coordination(format!(
                    "Refusing restore: live runtime_control schema precheck failed ({error})"
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|error| {
                job_applier_core::db::DbError::Coordination(format!(
                    "Refusing restore: live runtime_control schema precheck failed ({error})"
                ))
            })?;
        if cols.iter().any(|c| c == "browser_is_closed")
            && cols.iter().any(|c| c == "browser_job_id")
        {
            let browser_active = conn
                .query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM runtime_control WHERE id = 1 AND browser_is_closed = 0
                           AND browser_job_id IS NOT NULL
                     );",
                    [],
                    |row| row.get::<_, i64>(0).map(|value| value != 0),
                )
                .map_err(|error| {
                    job_applier_core::db::DbError::Coordination(format!(
                        "Refusing restore: live runtime_control precheck failed ({error})"
                    ))
                })?;
            if browser_active {
                return Ok((true, live_schema));
            }
        }
    }

    Ok((false, live_schema))
}

/// Applies 7-daily / 4-weekly retention policy to backup archives in `backup_dir`.
pub fn apply_retention_policy(
    backup_dir: &Path,
    keep_daily: usize,
    keep_weekly: usize,
) -> Result<Vec<PathBuf>> {
    if !backup_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<(NaiveDate, PathBuf)> = Vec::new();
    for entry in fs::read_dir(backup_dir)?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !name.starts_with("job_applier_backup_") {
            continue;
        }
        let date_part = name
            .trim_start_matches("job_applier_backup_")
            .get(0..8)
            .unwrap_or("");
        if let Ok(date) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
            files.push((date, path));
        }
    }
    // Sort newest first
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut kept_days: HashSet<NaiveDate> = HashSet::new();
    let mut kept_weeks: HashSet<(i32, u32)> = HashSet::new();
    let mut deleted = Vec::new();

    for (date, path) in files {
        let iso = date.iso_week();
        let week_key = (iso.year(), iso.week());
        let keep = if kept_days.len() < keep_daily && !kept_days.contains(&date) {
            kept_days.insert(date);
            true
        } else if kept_weeks.len() < keep_weekly && !kept_weeks.contains(&week_key) {
            kept_weeks.insert(week_key);
            true
        } else {
            false
        };

        if !keep {
            fs::remove_file(&path)?;
            deleted.push(path);
        }
    }

    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use job_applier_core::db::{init_db, upsert_application, ApplicationRecord};
    use job_applier_core::utils::now_local_str;

    #[test]
    fn failed_restore_rollback_preserves_old_copy_and_marks_recovery_needed() {
        let dir = tempfile::tempdir().unwrap();
        let transaction_dir = dir.path().join("data/job-applier-restore-interrupted");
        fs::create_dir_all(transaction_dir.join("old")).unwrap();
        let target = dir.path().join("target.db");
        let backup = transaction_dir.join("old/0");
        fs::write(&target, b"new database").unwrap();
        fs::write(&backup, b"only old database").unwrap();
        let mut published = [PublishedRestoreFile {
            target,
            backup: Some(backup.clone()),
            transaction_dir: transaction_dir.clone(),
            directory: false,
            target_created: false,
            installed: true,
            installed_paths: Vec::new(),
        }];

        let error = rollback_restore_files_with(&mut published, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();

        assert!(error
            .downcast_ref::<job_applier_core::sync::IncompleteRollback>()
            .is_some());
        assert_eq!(fs::read(backup).unwrap(), b"only old database");
        assert!(transaction_dir.join("recovery-manifest.json").is_file());
        assert!(job_applier_core::sync::ensure_publication_recovery_complete(dir.path()).is_err());
    }

    #[test]
    fn retention_keeps_newest_daily_and_weekly_backups() {
        let dir = tempfile::tempdir().unwrap();
        for date in ["20250101", "20250102", "20250110", "20250120", "20250201"] {
            fs::write(
                dir.path().join(format!("job_applier_backup_{date}.zip")),
                b"backup",
            )
            .unwrap();
        }

        let deleted = apply_retention_policy(dir.path(), 1, 1).unwrap();
        assert_eq!(deleted.len(), 3);
        assert!(dir.path().join("job_applier_backup_20250201.zip").exists());
        assert!(dir.path().join("job_applier_backup_20250120.zip").exists());
    }

    fn manifest_for_database(database: &[u8]) -> BackupManifest {
        BackupManifest {
            version: "1.0.0".into(),
            exported_at: now_utc_str(),
            machine: "test".into(),
            os: "test".into(),
            schema_version: CURRENT_SCHEMA_VERSION,
            files_count: 1,
            applications_count: 0,
            applied_count: 0,
            include_profile: false,
            db_sha256: format!("{:x}", Sha256::digest(database)),
        }
    }

    fn write_test_backup(
        path: &Path,
        database: &[u8],
        manifest: &BackupManifest,
        members: &[(&str, &[u8], Option<u32>)],
    ) {
        let file = File::create(path).unwrap();
        let mut archive = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        archive.start_file("manifest.json", options).unwrap();
        archive
            .write_all(&serde_json::to_vec(manifest).unwrap())
            .unwrap();
        archive.start_file("data/job_applier.db", options).unwrap();
        archive.write_all(database).unwrap();
        for (name, bytes, _mode) in members {
            archive.start_file(*name, options).unwrap();
            archive.write_all(bytes).unwrap();
        }
        archive.finish().unwrap();
        if members.iter().any(|(_, _, mode)| mode.is_some()) {
            let mut bytes = fs::read(path).unwrap();
            for (name, _, mode) in members {
                let Some(mode) = mode else { continue };
                let position = bytes
                    .windows(4)
                    .enumerate()
                    .filter(|(_, window)| *window == b"PK\x01\x02")
                    .find_map(|(position, _)| {
                        let name_len =
                            u16::from_le_bytes([bytes[position + 28], bytes[position + 29]])
                                as usize;
                        let name_start = position + 46;
                        (bytes.get(name_start..name_start + name_len) == Some(name.as_bytes()))
                            .then_some(position)
                    })
                    .expect("central directory entry missing");
                bytes[position + 5] = 3;
                bytes[position + 38..position + 42].copy_from_slice(&((mode << 16).to_le_bytes()));
            }
            fs::write(path, bytes).unwrap();
        }
    }

    fn replace_event_primary_key_with_text(path: &Path) {
        let connection = Connection::open(path).unwrap();
        let table_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='automation_events';",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let bad_sql = table_sql
            .replace(
                "CREATE TABLE automation_events",
                "CREATE TABLE automation_events_bad",
            )
            .replace(
                "id INTEGER PRIMARY KEY AUTOINCREMENT",
                "id TEXT PRIMARY KEY",
            );
        connection.execute_batch(&bad_sql).unwrap();
        connection
            .execute_batch(
                "PRAGMA legacy_alter_table = ON;
                 DROP TABLE automation_events;
                 ALTER TABLE automation_events_bad RENAME TO automation_events;
                 PRAGMA legacy_alter_table = OFF;",
            )
            .unwrap();
    }

    fn test_application_record() -> ApplicationRecord {
        ApplicationRecord {
            id: "live-app".into(),
            company: "Live".into(),
            title: "Application".into(),
            job_url: "https://example.com/live".into(),
            platform: "example".into(),
            status: "pending".into(),
            submission_type: "manual".into(),
            folder_name: "live-folder".into(),
            cv_filename: String::new(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: false,
            created_at: now_local_str(),
            updated_at: now_local_str(),
        }
    }

    #[test]
    fn service_backups_require_recipient_unless_plaintext_override_is_explicit() {
        assert!(plaintext_backup_forbidden("service", false, false));
        assert!(!plaintext_backup_forbidden("service", true, false));
        assert!(!plaintext_backup_forbidden("service", false, true));
        assert!(!plaintext_backup_forbidden("cli", false, false));
    }

    #[test]
    fn profile_backup_refuses_an_existing_profile_owner_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("live.db");
        let backup_dir = dir.path().join("backups");
        init_db(Some(&db_path)).unwrap();
        fs::create_dir_all(&backup_dir).unwrap();
        let profile_dir = dir.path().join(".browser_profile");
        let mut runtime_lock = ProfileOwnershipLock::new(&profile_dir, "runtime");
        runtime_lock.acquire().unwrap();

        let error = create_backup(&backup_dir, true, None, Some(&db_path), Some(dir.path()))
            .unwrap_err()
            .to_string();

        assert!(error.contains("actively locked"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn backup_without_profile_redacts_database_and_candidate_artifacts() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        let db_path = data.join("job_applier.db");
        init_db(Some(&db_path)).unwrap();
        upsert_application(&test_application_record(), Some(&db_path)).unwrap();
        let job_id =
            job_applier_core::queue::enqueue_job("live-app", "generic", 0, Some(&db_path)).unwrap();
        let seed = Connection::open(&db_path).unwrap();
        seed.execute(
            "INSERT INTO application_attempts
             (id, job_id, app_id, profile_snapshot, resume_snapshot, artifact_revisions,
              confirmation_evidence, error_details, worker_id, browser_job_id, created_at)
             VALUES ('attempt-1', ?1, 'live-app', 'attempt-profile-secret',
                     'attempt-resume-secret', 'attempt-revisions-secret',
                     'attempt-confirmation-secret', 'attempt-error-secret',
                     'attempt-worker-secret', 'attempt-browser-job-secret', 'now');",
            [&job_id],
        )
        .unwrap();
        seed.execute(
            "INSERT INTO approved_answers
             (id, question_key, answer_value, created_at, updated_at)
             VALUES ('answer-1', 'question', 'approved-answer-secret', 'now', 'now');",
            [],
        )
        .unwrap();
        seed.execute(
            "INSERT INTO adapter_canaries
             (id, adapter_name, job_id, app_id, approved_by, confirmation_evidence, created_at)
             VALUES ('canary-1', 'generic', ?1, 'live-app', 'canary-approver-secret',
                     'canary-evidence-secret', 'now');",
            [&job_id],
        )
        .unwrap();
        seed.execute(
            "INSERT INTO notifications
             (notification_id, category, title, message, url, details_json, created_at)
             VALUES ('notification-1', 'test', 'notification-title-secret',
                     'notification-message-secret',
                     'https://private.example/notification?token=notif-query-secret#frag',
                     'notification-details-secret', 'now');",
            [],
        )
        .unwrap();
        seed.execute(
            "INSERT INTO notification_outbox
             (id, dedup_key, category, title, message, url, payload_json, last_error, created_at)
             VALUES ('outbox-1', 'dedup-secret', 'test', 'outbox-title-secret',
                     'outbox-message-secret',
                     'https://private.example/outbox?token=outbox-query-secret#frag',
                     'outbox-payload-secret', 'outbox-error-secret', 'now');",
            [],
        )
        .unwrap();
        seed.execute(
            "UPDATE runtime_control
             SET pending_verification_code = 'verification-code-secret',
                 browser_url = 'https://private.example/browser?token=browser-query-secret#frag',
                 browser_page_text = 'browser-page-text-secret',
                 manual_takeover_owner = 'takeover-owner-secret',
                 browser_worker_session_id = 'browser-session-secret',
                 pause_request_id = 'pause-request-secret';",
            [],
        )
        .unwrap();
        seed.execute(
            "UPDATE applications SET notes = 'application-notes-secret' WHERE id = 'live-app';",
            [],
        )
        .unwrap();
        seed.execute(
            "UPDATE automation_jobs
             SET error_message = 'job-error-secret', checkpoint = 'job-checkpoint-secret',
                 lease_owner = 'job-lease-owner-secret'
             WHERE id = ?1;",
            [&job_id],
        )
        .unwrap();
        seed.execute(
            "UPDATE automation_job_status
             SET step = 'status-step-secret', worker_id = 'status-worker-secret',
                 browser_job_id = 'status-browser-job-secret'
             WHERE job_id = ?1;",
            [&job_id],
        )
        .unwrap();
        seed.execute(
            "INSERT INTO automation_events
             (event_type, step, message, details_json, worker_id, browser_job_id, created_at)
             VALUES ('test', 'event-step-secret', 'event-message-secret',
                     'event-details-secret', 'event-worker-secret',
                     'event-browser-job-secret', 'now');",
            [],
        )
        .unwrap();
        drop(seed);
        fs::write(
            data.join("applications_tracker.csv"),
            b"id,notes\nlive-app,csv-notes-secret\n",
        )
        .unwrap();
        fs::write(data.join("processed_jobs.txt"), b"processed").unwrap();
        fs::write(data.join("candidate_profile.json"), b"profile secret").unwrap();
        fs::write(data.join("master_resume.json"), b"resume secret").unwrap();
        let application = root.join("output/applications/role");
        let applied = root.join("output/applied/role");
        fs::create_dir_all(&application).unwrap();
        fs::create_dir_all(&applied).unwrap();
        fs::write(application.join("cv.pdf"), b"candidate cv").unwrap();
        fs::write(application.join("cover_letter.txt"), b"candidate letter").unwrap();
        fs::write(
            application.join("tailored_resume.json"),
            b"candidate resume",
        )
        .unwrap();
        fs::write(application.join("notes.txt"), b"notes-file-secret").unwrap();
        fs::write(
            application.join("APPLY_HERE.txt"),
            b"https://example.test/job",
        )
        .unwrap();
        fs::write(
            application.join("autofill.js"),
            b"candidate@example.test private letter",
        )
        .unwrap();
        fs::write(
            application.join("autofill_bookmarklet.txt"),
            b"candidate@example.test private letter",
        )
        .unwrap();
        fs::write(
            application.join("submission_fill_only.png"),
            b"filled screenshot marker",
        )
        .unwrap();
        fs::write(
            application.join("offline_fill_preview.json"),
            b"filled report marker",
        )
        .unwrap();
        fs::write(applied.join("final.PDF"), b"candidate pdf").unwrap();
        fs::write(applied.join("receipt.txt"), b"receipt-file-secret").unwrap();
        let backups = root.join("backups");

        let archive_path =
            create_backup(&backups, false, None, Some(&db_path), Some(&root)).unwrap();
        let mut archive = ZipArchive::new(File::open(&archive_path).unwrap()).unwrap();
        let members = (0..archive.len())
            .map(|index| archive.by_index(index).unwrap().name().to_owned())
            .collect::<std::collections::HashSet<_>>();
        for member in [
            "data/job_applier.db",
            "data/applications_tracker.csv",
            "data/processed_jobs.txt",
            "output/applications/role/APPLY_HERE.txt",
            "manifest.json",
        ] {
            assert!(members.contains(member), "missing {member}: {members:?}");
        }
        assert_eq!(members.len(), 5, "unexpected members: {members:?}");
        for member in [
            "output/applications/role/notes.txt",
            "output/applied/role/receipt.txt",
            "output/applications/role/autofill.js",
            "output/applications/role/autofill_bookmarklet.txt",
            "output/applications/role/submission_fill_only.png",
            "output/applications/role/offline_fill_preview.json",
        ] {
            assert!(
                !members.contains(member),
                "sensitive member included: {member}"
            );
        }
        let names = archive.file_names().map(str::to_owned).collect::<Vec<_>>();
        for name in names {
            let mut member = archive.by_name(&name).unwrap();
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).unwrap();
            let lossy = String::from_utf8_lossy(&bytes);
            assert!(!lossy.contains("candidate@example.test"));
            assert!(!lossy.contains("filled screenshot marker"));
            assert!(!lossy.contains("csv-notes-secret"));
            assert!(!lossy.contains("application-notes-secret"));
            assert!(!lossy.contains("notes-file-secret"));
            assert!(!lossy.contains("receipt-file-secret"));
        }
        let mut csv_member = archive.by_name("data/applications_tracker.csv").unwrap();
        let mut csv_bytes = Vec::new();
        csv_member.read_to_end(&mut csv_bytes).unwrap();
        let csv_text = String::from_utf8(csv_bytes).unwrap();
        assert!(csv_text.contains("live-app"));
        assert!(!csv_text.contains("csv-notes-secret"));
        assert!(!csv_text.contains("application-notes-secret"));
        drop(csv_member);
        assert!(!members.iter().any(|member| {
            member.contains("cv.pdf")
                || member.contains("cover_letter")
                || member.contains("resume")
                || member == "data/candidate_profile.json"
                || member == "data/master_resume.json"
        }));

        let mut db_archive = archive.by_name("data/job_applier.db").unwrap();
        let redacted_path = dir.path().join("redacted.db");
        let mut redacted_file = File::create(&redacted_path).unwrap();
        std::io::copy(&mut db_archive, &mut redacted_file).unwrap();
        drop((db_archive, redacted_file));
        let redacted = Connection::open(&redacted_path).unwrap();
        let (profile, resume): (String, String) = redacted
            .query_row(
                "SELECT profile_snapshot, resume_snapshot FROM application_attempts WHERE id = 'attempt-1';",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(profile, "{}");
        assert_eq!(resume, "");
        drop(redacted);
        let database_bytes = fs::read(&redacted_path).unwrap();
        for secret in [
            "attempt-profile-secret",
            "attempt-resume-secret",
            "attempt-revisions-secret",
            "attempt-confirmation-secret",
            "attempt-error-secret",
            "attempt-worker-secret",
            "attempt-browser-job-secret",
            "approved-answer-secret",
            "canary-approver-secret",
            "canary-evidence-secret",
            "notification-title-secret",
            "notification-message-secret",
            "https://private.example/notification",
            "notif-query-secret",
            "notification-details-secret",
            "dedup-secret",
            "outbox-title-secret",
            "outbox-message-secret",
            "https://private.example/outbox",
            "outbox-query-secret",
            "outbox-payload-secret",
            "outbox-error-secret",
            "browser-query-secret",
            "browser-page-text-secret",
            "takeover-owner-secret",
            "browser-session-secret",
            "pause-request-secret",
            "application-notes-secret",
            "job-error-secret",
            "job-checkpoint-secret",
            "job-lease-owner-secret",
            "status-step-secret",
            "status-worker-secret",
            "status-browser-job-secret",
            "verification-code-secret",
            "event-step-secret",
            "event-message-secret",
            "event-details-secret",
            "event-worker-secret",
            "event-browser-job-secret",
        ] {
            assert!(
                !database_bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "secret survived profile-free database snapshot: {secret}"
            );
        }
        assert_eq!(
            fs::metadata(archive_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn no_profile_backup_with_only_apply_here_restores_and_imports_cleanly() {
        let source = tempfile::tempdir().unwrap();
        let source_root = source.path().join("src");
        let source_db = source_root.join("data/job_applier.db");
        init_db(Some(&source_db)).unwrap();
        let mut app = test_application_record();
        app.job_url = "https://example.com/live?gh_jid=42".into();
        upsert_application(&app, Some(&source_db)).unwrap();

        let app_dir = source_root
            .join("output/applications")
            .join(&app.folder_name);
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("APPLY_HERE.txt"), app.job_url.as_bytes()).unwrap();
        fs::write(app_dir.join("notes.txt"), b"operator note secret").unwrap();
        fs::write(app_dir.join("receipt.txt"), b"receipt secret").unwrap();

        let backup_dir = source.path().join("backups");
        let archive = create_backup(
            &backup_dir,
            false,
            None,
            Some(&source_db),
            Some(&source_root),
        )
        .unwrap();

        let dest = tempfile::tempdir().unwrap();
        let dest_root = dest.path().join("dst");
        let dest_db = dest_root.join("data/job_applier.db");
        init_db(Some(&dest_db)).unwrap();
        restore_backup(&archive, None, Some(&dest_db), Some(&dest_root)).unwrap();
        assert!(dest_root
            .join("output/applications/live-folder/APPLY_HERE.txt")
            .is_file());
        assert!(!dest_root
            .join("output/applications/live-folder/notes.txt")
            .exists());
        assert!(!dest_root
            .join("output/applications/live-folder/receipt.txt")
            .exists());

        let imported = job_applier_core::sync::import_bundle_report(
            &archive,
            Some(&dest_db),
            Some(&dest_root),
        )
        .unwrap();
        assert_eq!(imported.merged_db_records, 1);
    }

    #[test]
    fn create_backup_preserves_runtime_pause_and_pause_request_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let db_path = root.join("data/job_applier.db");
        let backup_dir = root.join("backups");
        init_db(Some(&db_path)).unwrap();

        job_applier_core::queue::set_runtime_pause(true, Some(&db_path)).unwrap();
        let before = job_applier_core::queue::get_runtime_control(Some(&db_path)).unwrap();
        assert!(before.is_paused);
        let pause_id: Option<String> = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT pause_request_id FROM runtime_control WHERE id = 1;",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pause_id.is_some());

        create_backup(&backup_dir, false, None, Some(&db_path), Some(&root)).unwrap();

        let after = job_applier_core::queue::get_runtime_control(Some(&db_path)).unwrap();
        assert!(after.is_paused);
        let after_pause_id: Option<String> = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT pause_request_id FROM runtime_control WHERE id = 1;",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(after_pause_id, pause_id);
    }

    #[test]
    fn backup_encryption_failure_never_leaves_plaintext_in_destination() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("live.db");
        let backup_dir = dir.path().join("backups");
        init_db(Some(&db_path)).unwrap();
        fs::create_dir_all(&backup_dir).unwrap();

        let result = create_backup(
            &backup_dir,
            false,
            Some("not-an-age-recipient"),
            Some(&db_path),
            Some(dir.path()),
        );
        assert!(result.is_err());
        assert_eq!(fs::read_dir(backup_dir).unwrap().count(), 0);
    }

    #[test]
    fn restore_rejects_non_integer_event_primary_key_without_touching_live_database() {
        let dir = tempfile::tempdir().unwrap();
        let malformed_db = dir.path().join("malformed.db");
        init_db(Some(&malformed_db)).unwrap();
        replace_event_primary_key_with_text(&malformed_db);
        let database = fs::read(&malformed_db).unwrap();
        let archive = dir.path().join("malformed.zip");
        write_test_backup(&archive, &database, &manifest_for_database(&database), &[]);

        let live_db = dir.path().join("live.db");
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        let before = fs::read(&live_db).unwrap();
        let error = restore_backup(&archive, None, Some(&live_db), Some(dir.path())).unwrap_err();
        assert!(format!("{error:#}").contains("declared types"), "{error:#}");
        assert_eq!(fs::read(&live_db).unwrap(), before);
        assert_eq!(list_applications(None, Some(&live_db)).unwrap().len(), 1);
    }

    #[test]
    fn corrupt_backup_leaves_live_database_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let live_db = dir.path().join("live.db");
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        let corrupt_db = b"not a SQLite database";
        let archive = dir.path().join("corrupt.zip");
        write_test_backup(
            &archive,
            corrupt_db,
            &manifest_for_database(corrupt_db),
            &[],
        );

        assert!(restore_backup(&archive, None, Some(&live_db), Some(dir.path())).is_err());
        let apps = list_applications(None, Some(&live_db)).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "live-app");
    }

    #[test]
    fn restore_refuses_to_replace_database_during_active_browser_job() {
        use job_applier_core::queue::{claim_next_job, enqueue_job};

        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        enqueue_job("live-app", "generic", 0, Some(&live_db)).unwrap();
        let active = claim_next_job("worker", 60, Some(&live_db))
            .unwrap()
            .unwrap();
        let database = fs::read(&source_db).unwrap();
        let archive = dir.path().join("active-restore.zip");
        write_test_backup(&archive, &database, &manifest_for_database(&database), &[]);

        let error = restore_backup(&archive, None, Some(&live_db), Some(dir.path())).unwrap_err();

        assert!(error.to_string().contains("browser job or lease is active"));
        assert_eq!(
            list_applications(None, Some(&live_db)).unwrap()[0].id,
            "live-app"
        );
        let conn = job_applier_core::db::get_connection(Some(&live_db)).unwrap();
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_jobs WHERE id = ?1",
                [&active.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "claimed");
    }

    #[test]
    fn invalid_supported_schema_archives_leave_live_database_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();

        for (case, mutation) in [
            (
                "missing-column",
                "ALTER TABLE applications DROP COLUMN has_artifacts;",
            ),
            ("missing-table", "DROP TABLE approved_answers;"),
            (
                "empty-runtime-control",
                "DELETE FROM runtime_control WHERE id = 1;",
            ),
            (
                "newer-version",
                "INSERT INTO schema_migrations VALUES (99, 'future', 'now');",
            ),
            (
                "unexpected-deleting-trigger",
                "CREATE TRIGGER unexpected_delete AFTER INSERT ON applications
                 BEGIN DELETE FROM applications; END;",
            ),
        ] {
            let malformed = dir.path().join(format!("{case}.db"));
            fs::copy(&source_db, &malformed).unwrap();
            rusqlite::Connection::open(&malformed)
                .unwrap()
                .execute_batch(mutation)
                .unwrap();
            let bytes = fs::read(&malformed).unwrap();
            let archive = dir.path().join(format!("{case}.zip"));
            write_test_backup(&archive, &bytes, &manifest_for_database(&bytes), &[]);

            assert!(restore_backup(&archive, None, Some(&live_db), Some(dir.path())).is_err());
            assert_eq!(
                list_applications(None, Some(&live_db)).unwrap()[0].id,
                "live-app",
                "live database changed for {case}"
            );
        }
    }

    #[test]
    fn restore_accepts_python_backup_data_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("python.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("python-data.zip");
        write_test_backup(
            &archive,
            &bytes,
            &manifest_for_database(&bytes),
            &[
                ("data/applications_tracker.csv", b"tracker", None),
                ("data/processed_jobs.txt", b"https://example.test/1\n", None),
                (
                    "data/candidate_profile.json",
                    br#"{"name":"Candidate"}"#,
                    None,
                ),
                (
                    "data/master_resume.json",
                    br#"{"summary":"Engineer"}"#,
                    None,
                ),
            ],
        );

        restore_backup(&archive, None, Some(&live_db), Some(dir.path())).unwrap();

        assert_eq!(
            fs::read(dir.path().join("data/applications_tracker.csv")).unwrap(),
            b"tracker"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("data/processed_jobs.txt")).unwrap(),
            "https://example.test/1\n"
        );
        let profile: serde_json::Value = serde_json::from_slice(
            &fs::read(dir.path().join("data/candidate_profile.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(profile["name"], "Candidate");
        let resume: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("data/master_resume.json")).unwrap())
                .unwrap();
        assert_eq!(resume["summary"], "Engineer");
    }

    #[test]
    fn restore_succeeds_over_corrupt_live_database() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        init_db(Some(&source_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        let database = fs::read(&source_db).unwrap();
        let archive = dir.path().join("valid.zip");
        write_test_backup(&archive, &database, &manifest_for_database(&database), &[]);

        let root = dir.path().join("restore-root");
        let live_db = root.join("data/job_applier.db");
        fs::create_dir_all(live_db.parent().unwrap()).unwrap();
        fs::write(&live_db, b"not a valid sqlite database at all").unwrap();

        restore_backup(&archive, None, Some(&live_db), Some(&root)).unwrap();
        assert_eq!(list_applications(None, Some(&live_db)).unwrap().len(), 1);
    }

    #[test]
    fn restore_accepts_python_v2_through_v7_backups_and_migrates_them() {
        let dir = tempfile::tempdir().unwrap();
        let python_schemas = [
            (2, include_str!("../../core/tests/fixtures/python_v2.sql")),
            (
                2,
                include_str!("../../core/tests/fixtures/python_v2_early.sql"),
            ),
            (3, include_str!("../../core/tests/fixtures/python_v3.sql")),
            (
                3,
                include_str!("../../core/tests/fixtures/python_v3_early.sql"),
            ),
            (4, include_str!("../../core/tests/fixtures/python_v4.sql")),
            (5, include_str!("../../core/tests/fixtures/python_v5.sql")),
            (6, include_str!("../../core/tests/fixtures/python_v6.sql")),
            (7, include_str!("../../core/tests/fixtures/python_v7.sql")),
        ];
        for (idx, (version, fixture)) in python_schemas.into_iter().enumerate() {
            let python_db = dir.path().join(format!("python-v{version}-{idx}.db"));
            Connection::open(&python_db)
                .unwrap()
                .execute_batch(fixture)
                .unwrap();
            assert_eq!(get_schema_version(Some(&python_db)).unwrap(), version);
            let bytes = fs::read(&python_db).unwrap();
            let mut manifest = manifest_for_database(&bytes);
            manifest.schema_version = version;
            let archive = dir.path().join(format!("python-v{version}-{idx}.zip"));
            write_test_backup(&archive, &bytes, &manifest, &[]);
            let root = dir.path().join(format!("restore-v{version}-{idx}"));
            let live_db = root.join("data/job_applier.db");

            restore_backup(&archive, None, Some(&live_db), Some(&root)).unwrap();

            assert_eq!(
                get_schema_version(Some(&live_db)).unwrap(),
                CURRENT_SCHEMA_VERSION,
                "Python v{version} did not migrate"
            );
            validate_supported_schema(&live_db).unwrap();
        }
    }

    #[test]
    fn restore_accepts_python_formatted_index_sql_and_valid_archive() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("python-source.db");
        let live_db = dir.path().join("python-live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        let source = Connection::open(&source_db).unwrap();
        source
            .execute_batch(
                "DROP INDEX idx_events_attempt_key;
                 CREATE UNIQUE INDEX idx_events_attempt_key
                 ON automation_events(attempt_id, event_key)
                 WHERE attempt_id IS NOT NULL AND event_key IS NOT NULL;",
            )
            .unwrap();
        drop(source);
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("python-format.zip");
        write_test_backup(&archive, &bytes, &manifest_for_database(&bytes), &[]);

        restore_backup(&archive, None, Some(&live_db), Some(dir.path())).unwrap();
        assert_eq!(list_applications(None, Some(&live_db)).unwrap().len(), 1);
    }

    #[test]
    fn restore_rolls_back_database_when_artifact_publication_fails() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        let mut archived_app = test_application_record();
        archived_app.folder_name = "folder".into();
        upsert_application(&archived_app, Some(&source_db)).unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(project.join("output/applications")).unwrap();
        fs::create_dir_all(project.join("data/applications_tracker.csv")).unwrap();
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("partial-restore.zip");
        write_test_backup(
            &archive,
            &bytes,
            &manifest_for_database(&bytes),
            &[
                (
                    "output/applications/folder/APPLY_HERE.txt",
                    b"https://example.com/live",
                    None,
                ),
                ("output/applications/folder/file", b"artifact", None),
                ("data/applications_tracker.csv", b"tracker", None),
            ],
        );

        let old_database = fs::read(&live_db).unwrap();
        FAIL_RESTORE_ROLLBACK_RENAME_TO.with(|target| *target.borrow_mut() = Some(live_db.clone()));
        let result = restore_backup(&archive, None, Some(&live_db), Some(&project));
        FAIL_RESTORE_ROLLBACK_RENAME_TO.with(|target| target.borrow_mut().take());
        let error = result.unwrap_err();
        assert!(
            error
                .downcast_ref::<job_applier_core::sync::IncompleteRollback>()
                .is_some(),
            "{error:#}"
        );
        assert!(!live_db.exists());
        let retained = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("job-applier-restore-")
            })
            .unwrap();
        assert_eq!(fs::read(retained.join("old/0")).unwrap(), old_database);
        assert!(retained.join("recovery-manifest.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_archive_symlink_before_replacing_database() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("symlink.zip");
        write_test_backup(
            &archive,
            &bytes,
            &manifest_for_database(&bytes),
            &[(
                "output/applications/folder/link",
                b"outside",
                Some(0o120777),
            )],
        );

        assert!(restore_backup(&archive, None, Some(&live_db), Some(dir.path())).is_err());
        assert_eq!(
            list_applications(None, Some(&live_db)).unwrap()[0].id,
            "live-app"
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_preexisting_artifact_symlink_before_replacing_database() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(project.join("output")).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, project.join("output/applications")).unwrap();
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("disk-symlink.zip");
        write_test_backup(
            &archive,
            &bytes,
            &manifest_for_database(&bytes),
            &[("output/applications/folder/file", b"data", None)],
        );

        assert!(restore_backup(&archive, None, Some(&live_db), Some(&project)).is_err());
        assert_eq!(
            list_applications(None, Some(&live_db)).unwrap()[0].id,
            "live-app"
        );
        assert!(!outside.join("folder/file").exists());
    }

    #[test]
    fn restore_clears_application_and_applied_trees_when_archive_has_no_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        init_db(Some(&source_db)).unwrap();
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("empty-artifacts.zip");
        write_test_backup(&archive, &bytes, &manifest_for_database(&bytes), &[]);

        let project = dir.path().join("project");
        let live_db = project.join("data/job_applier.db");
        init_db(Some(&live_db)).unwrap();
        for tree in ["applications", "applied"] {
            let stale = project.join("output").join(tree).join("stale");
            fs::create_dir_all(&stale).unwrap();
            fs::write(stale.join("stale.txt"), b"old artifact").unwrap();
        }

        restore_backup(&archive, None, Some(&live_db), Some(&project)).unwrap();

        for tree in ["applications", "applied"] {
            let restored = project.join("output").join(tree);
            assert!(restored.is_dir());
            assert_eq!(fs::read_dir(restored).unwrap().count(), 0, "{tree}");
        }
    }

    #[test]
    fn restore_replaces_the_applications_tree_instead_of_overlaying() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        let mut application = test_application_record();
        application.folder_name = "folder".into();
        upsert_application(&application, Some(&source_db)).unwrap();
        let project = dir.path().join("project");
        let old_folder = project.join("output/applications/folder");
        fs::create_dir_all(&old_folder).unwrap();
        fs::write(old_folder.join("post-backup.txt"), b"stale").unwrap();
        let unlisted = project.join("output/applications/unlisted");
        fs::create_dir_all(&unlisted).unwrap();
        fs::write(unlisted.join("stale.txt"), b"stale").unwrap();
        let bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("tree-restore.zip");
        write_test_backup(
            &archive,
            &bytes,
            &manifest_for_database(&bytes),
            &[
                (
                    "output/applications/folder/APPLY_HERE.txt",
                    b"https://example.com/live",
                    None,
                ),
                ("output/applications/folder/resume.pdf", b"resume", None),
            ],
        );

        restore_backup(&archive, None, Some(&live_db), Some(&project)).unwrap();

        assert_eq!(
            fs::read(project.join("output/applications/folder/resume.pdf")).unwrap(),
            b"resume"
        );
        assert!(!old_folder.join("post-backup.txt").exists());
        assert!(!project.join("output/applications/unlisted").exists());
    }

    #[test]
    fn profile_inclusive_backup_restores_canonical_profile_prefix() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let source_db = source.path().join("data/job_applier.db");
        init_db(Some(&source_db)).unwrap();
        let profile = source.path().join(".browser_profile/Default");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("Preferences"), b"profile data").unwrap();
        let backup_dir = source.path().join("backups");
        let stale_profile_file = destination.path().join(".browser_profile/Stale/Cache");
        fs::create_dir_all(stale_profile_file.parent().unwrap()).unwrap();
        fs::write(&stale_profile_file, b"post-backup profile data").unwrap();

        let archive = create_backup(
            &backup_dir,
            true,
            None,
            Some(&source_db),
            Some(source.path()),
        )
        .unwrap();
        let mut zip = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        assert!(zip.by_name("profile/Default/Preferences").is_ok());

        restore_backup(
            &archive,
            None,
            Some(&destination.path().join("data/job_applier.db")),
            Some(destination.path()),
        )
        .unwrap();
        assert_eq!(
            fs::read(
                destination
                    .path()
                    .join(".browser_profile/Default/Preferences")
            )
            .unwrap(),
            b"profile data"
        );
        assert!(!stale_profile_file.exists());
    }

    #[test]
    fn decrypt_with_age_accepts_age_keygen_identity_file_comments() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.txt");
        let encrypted = dir.path().join("encrypted.age");
        let decrypted = dir.path().join("decrypted.txt");
        fs::write(&plain, b"age identity file test").unwrap();
        let identity = age::x25519::Identity::generate();
        let recipient = identity.to_public().to_string();
        let secret = identity.to_string();
        encrypt_with_age(&plain, &encrypted, &recipient).unwrap();
        let identity_file = format!(
            "# created: 2025-01-01T00:00:00Z\n# public key: {recipient}\n{}\n",
            secret.expose_secret()
        );

        decrypt_with_age(&encrypted, &decrypted, &identity_file).unwrap();

        assert_eq!(fs::read(decrypted).unwrap(), b"age identity file test");
    }

    #[test]
    fn decrypt_with_age_accepts_ssh_ed25519_identity() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.txt");
        let encrypted = dir.path().join("encrypted.age");
        let decrypted = dir.path().join("decrypted.txt");
        fs::write(&plain, b"ssh identity test").unwrap();
        let recipient = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHsKLqeplhpW+uObz5dvMgjz1OxfM/XXUB+VHtZ6isGN alice@rust";
        let identity = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\nQyNTUxOQAAACB7Ci6nqZYaVvrjm8+XbzII89TsXzP111AflR7WeorBjQAAAJCfEwtqnxML\nagAAAAtzc2gtZWQyNTUxOQAAACB7Ci6nqZYaVvrjm8+XbzII89TsXzP111AflR7WeorBjQ\nAAAEADBJvjZT8X6JRJI8xVq/1aU8nMVgOtVnmdwqWwrSlXG3sKLqeplhpW+uObz5dvMgjz\n1OxfM/XXUB+VHtZ6isGNAAAADHN0cjRkQGNhcmJvbgE=\n-----END OPENSSH PRIVATE KEY-----";
        encrypt_with_age(&plain, &encrypted, recipient).unwrap();

        decrypt_with_age(&encrypted, &decrypted, identity).unwrap();

        assert_eq!(fs::read(decrypted).unwrap(), b"ssh identity test");
    }

    #[test]
    fn test_backup_age_encrypt_and_restore_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data").join("job_applier.db");
        let backup_dir = dir.path().join("backups");
        init_db(Some(&db_path)).unwrap();

        let rec = ApplicationRecord {
            id: "bak_1".into(),
            company: "RustCo".into(),
            title: "Systems Eng".into(),
            job_url: "https://boards.greenhouse.io/rustco/jobs/1".into(),
            platform: "Greenhouse".into(),
            status: "applied".into(),
            submission_type: "auto".into(),
            folder_name: "RustCo_Systems_1".into(),
            cv_filename: "CV_RustCo.pdf".into(),
            has_cover_letter: false,
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now_local_str(),
            updated_at: now_local_str(),
        };
        upsert_application(&rec, Some(&db_path)).unwrap();

        let identity = age::x25519::Identity::generate();
        let pubkey = identity.to_public().to_string();
        let secret_str = identity.to_string();

        let enc_archive = create_backup(
            &backup_dir,
            false,
            Some(&pubkey),
            Some(&db_path),
            Some(dir.path()),
        )
        .unwrap();
        assert!(enc_archive.to_string_lossy().ends_with(".zip.age"));

        let restored_db = dir.path().join("restored").join("job_applier.db");
        let manifest = restore_backup(
            &enc_archive,
            Some(secret_str.expose_secret()),
            Some(&restored_db),
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(manifest.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(manifest.applications_count, 1);
        assert_eq!(manifest.applied_count, 1);
    }

    #[test]
    fn restore_refuses_when_partial_corruption_coexists_with_active_lease() {
        use job_applier_core::queue::{claim_next_job, enqueue_job};

        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        enqueue_job("live-app", "generic", 0, Some(&live_db)).unwrap();
        claim_next_job("worker", 60, Some(&live_db))
            .unwrap()
            .unwrap();

        let (page_size, schema_root): (usize, usize) = {
            let conn = Connection::open(&live_db).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
                .unwrap();
            let page_size: i64 = conn
                .query_row("PRAGMA page_size;", [], |row| row.get(0))
                .unwrap();
            let schema_root: i64 = conn
                .query_row(
                    "SELECT rootpage FROM sqlite_master WHERE type='table' AND name='schema_migrations';",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            (page_size as usize, schema_root as usize)
        };
        assert!(schema_root > 1, "schema_migrations should not be page 1");
        let mut bytes = fs::read(&live_db).unwrap();
        let start = (schema_root - 1) * page_size;
        bytes[start..start + page_size].fill(0xFF);
        fs::write(&live_db, &bytes).unwrap();

        let source_bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("partial-corrupt.zip");
        write_test_backup(
            &archive,
            &source_bytes,
            &manifest_for_database(&source_bytes),
            &[],
        );

        let err = restore_backup(&archive, None, Some(&live_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("precheck failed") || err.contains("browser job or lease is active"),
            "{err}"
        );
    }

    #[test]
    fn restore_refuses_active_lease_even_when_runtime_control_is_absent() {
        use job_applier_core::queue::{claim_next_job, enqueue_job};

        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();
        enqueue_job("live-app", "generic", 0, Some(&live_db)).unwrap();
        claim_next_job("worker", 60, Some(&live_db))
            .unwrap()
            .unwrap();
        Connection::open(&live_db)
            .unwrap()
            .execute_batch("DROP TABLE runtime_control;")
            .unwrap();

        let source_bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("no-rc.zip");
        write_test_backup(
            &archive,
            &source_bytes,
            &manifest_for_database(&source_bytes),
            &[],
        );

        let err = restore_backup(&archive, None, Some(&live_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("browser job or lease is active"), "{err}");
    }

    #[test]
    fn restore_refuses_when_live_database_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("live.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        upsert_application(&test_application_record(), Some(&live_db)).unwrap();

        let source_bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("busy.zip");
        write_test_backup(
            &archive,
            &source_bytes,
            &manifest_for_database(&source_bytes),
            &[],
        );

        let locker = Connection::open(&live_db).unwrap();
        locker
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; UPDATE applications SET notes = 'busy';",
            )
            .unwrap();

        let err = restore_backup(&archive, None, Some(&live_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        locker.execute_batch("ROLLBACK;").unwrap();
        assert!(
            err.contains("Refusing restore") && err.to_lowercase().contains("locked"),
            "{err}"
        );
    }

    #[test]
    fn no_profile_restore_refuses_when_profile_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        let live_db = dir.path().join("data/job_applier.db");
        init_db(Some(&source_db)).unwrap();
        init_db(Some(&live_db)).unwrap();
        let source_bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("no-profile.zip");
        write_test_backup(
            &archive,
            &source_bytes,
            &manifest_for_database(&source_bytes),
            &[],
        );

        let profile_dir = dir.path().join(".browser_profile");
        let mut runtime_lock = ProfileOwnershipLock::new(&profile_dir, "runtime");
        runtime_lock.acquire().unwrap();

        let err = restore_backup(&archive, None, Some(&live_db), Some(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("browser profile or singleton lock"), "{err}");
    }

    #[test]
    fn restore_succeeds_over_corrupt_sqlite_page_one() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.db");
        init_db(Some(&source_db)).unwrap();
        upsert_application(&test_application_record(), Some(&source_db)).unwrap();
        let source_bytes = fs::read(&source_db).unwrap();
        let archive = dir.path().join("valid-p1.zip");
        write_test_backup(
            &archive,
            &source_bytes,
            &manifest_for_database(&source_bytes),
            &[],
        );

        let root = dir.path().join("restore-root");
        let live_db = root.join("data/job_applier.db");
        init_db(Some(&live_db)).unwrap();
        Connection::open(&live_db)
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
            .unwrap();
        let mut corrupt_bytes = fs::read(&live_db).unwrap();
        // Preserve the 100-byte SQLite header but corrupt page 1's sqlite_master b-tree.
        corrupt_bytes[100..4096].fill(0xFF);
        fs::write(&live_db, &corrupt_bytes).unwrap();

        restore_backup(&archive, None, Some(&live_db), Some(&root)).unwrap();
        assert_eq!(list_applications(None, Some(&live_db)).unwrap().len(), 1);
    }
}
