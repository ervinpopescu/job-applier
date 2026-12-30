//! Package ownership rules for application folders in `output/applied` and
//! `output/applications`.
//!
//! Every caller that reads, lists, moves, replaces, or sends packages - the
//! tracker, its Applied view, Requeue, Send All, and Mark Done - uses this
//! module's single resolver so they cannot disagree:
//!
//! a. The URL marker (`APPLY_HERE.txt`) in the package decides ownership. An
//!    exact URL match wins. A canonical URL match counts only if exactly one
//!    row has that canonical URL. Any tie (two or more exact matches, or two
//!    or more canonical matches with no unique exact match) or contradiction
//!    means "no owner".
//! b. A folder name alone never proves an owner for an operation that moves,
//!    replaces, or sends a package. A package without a readable HTTP(S) URL
//!    marker (missing or broken) is never moved over another package and never
//!    sent; the UI can show the application row, and the API gives a clear
//!    error.
//! c. One resolver takes a list of rows (and optional unowned applied folder
//!    candidates) and returns all results from one database snapshot in at
//!    most one URL scan. Requeue, Send All, the Applied view, and the tracker
//!    use only this resolver, including for rows with a stored `folder_name`.
//! d. Any operation that changes package files acquires the write lock first
//!    (see `queue::with_immediate_write_tx`), re-reads the row status and
//!    package locations under that lock, moves files, and commits. If anything
//!    changed, it stops with HTTP 409 Conflict and changes nothing.

use crate::db::{canonical_url_rules, canonicalize_url, ApplicationRecord, DbError};
use crate::sync::{safe_artifact_file, safe_artifact_folder};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

/// Journal filename stored inside `output_dir` while a folder move is in flight.
pub const MOVE_JOURNAL_FILE: &str = ".package-move-journal.json";
/// Cross-process lock filename serializing folder moves, journal cleanup, and recovery.
pub const MOVE_LOCK_FILE: &str = ".package-move.lock";

/// Exclusive cross-process lock guard; closing the file releases the lock.
pub struct PackageMoveLock(#[allow(dead_code)] fs::File);

/// Acquires the cross-process lock for package moves and journal recovery under `output_dir`.
pub fn lock_package_moves(output_dir: &Path) -> Result<PackageMoveLock, String> {
    fs::create_dir_all(output_dir).map_err(|e| e.to_string())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(output_dir.join(MOVE_LOCK_FILE))
        .map_err(|e| e.to_string())?;
    fs2::FileExt::lock_exclusive(&file).map_err(|e| e.to_string())?;
    Ok(PackageMoveLock(file))
}

/// Planned package folder move persisted before any `fs::rename` so a crash
/// between folder rename and SQLite `COMMIT` can be cleanly undone or finished.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageMoveJournal {
    pub move_nonce: i64,
    pub from: PathBuf,
    pub to: PathBuf,
    pub aside: Option<PathBuf>,
}

/// Generates a non-zero random commit nonce for one package move transaction.
pub fn new_move_nonce() -> i64 {
    let bytes = uuid::Uuid::new_v4();
    let raw = i64::from_be_bytes(bytes.as_bytes()[..8].try_into().expect("8 bytes"));
    raw | 1
}

/// Atomically writes and fsyncs the move journal before any folder rename.
pub fn write_move_journal(output_dir: &Path, journal: &PackageMoveJournal) -> Result<(), String> {
    fs::create_dir_all(output_dir)
        .map_err(|e| format!("Failed to create output directory for move journal: {e}"))?;
    let tmp = output_dir.join(format!("{MOVE_JOURNAL_FILE}.tmp"));
    let final_path = output_dir.join(MOVE_JOURNAL_FILE);
    let data = serde_json::to_vec(journal)
        .map_err(|e| format!("Failed to serialize move journal: {e}"))?;
    {
        let mut file = fs::File::create(&tmp)
            .map_err(|e| format!("Failed to create temporary move journal: {e}"))?;
        file.write_all(&data)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("Failed to write move journal: {e}"))?;
    }
    fs::rename(&tmp, &final_path).map_err(|e| format!("Failed to install move journal: {e}"))?;
    Ok(())
}

/// Removes the move journal (and any leftover `.tmp`) after move completion or rollback.
pub fn remove_move_journal(output_dir: &Path) {
    let _ = fs::remove_file(output_dir.join(MOVE_JOURNAL_FILE));
    let _ = fs::remove_file(output_dir.join(format!("{MOVE_JOURNAL_FILE}.tmp")));
}

/// Records the committing move nonce inside the same SQLite write transaction so
/// crash recovery can distinguish a committed move from a rolled-back one even
/// if unrelated writes occur before restart.
pub fn record_move_commit_nonce(tx: &Connection, move_nonce: i64) -> Result<(), DbError> {
    tx.execute(
        "INSERT INTO dashboard_counters (bucket, key, count)
         VALUES ('package_move', 'last_nonce', ?1)
         ON CONFLICT(bucket, key) DO UPDATE SET count = excluded.count;",
        params![move_nonce],
    )?;
    Ok(())
}

/// Recovers an interrupted package move recorded in `output_dir/.package-move-journal.json`.
///
/// If the journal's `move_nonce` was committed to `dashboard_counters`, finishes cleanup
/// by deleting any leftover `.replaced-*` aside folder and the journal. Otherwise undoes
/// the partial rename(s) so `from` and any displaced `to` folder are restored and no
/// hidden `.replaced-*` folder remains. Returns `Ok(true)` if a journal was recovered.
pub fn recover_move_journal_on_conn(conn: &Connection, output_dir: &Path) -> Result<bool, String> {
    let _ = fs::remove_file(output_dir.join(format!("{MOVE_JOURNAL_FILE}.tmp")));
    let journal_path = output_dir.join(MOVE_JOURNAL_FILE);
    let raw = match fs::read(&journal_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("Failed to read package move journal: {error}")),
    };
    let journal: PackageMoveJournal = serde_json::from_slice(&raw)
        .map_err(|e| format!("Failed to parse package move journal: {e}"))?;
    let committed_nonce: Option<i64> = conn
        .query_row(
            "SELECT count FROM dashboard_counters WHERE bucket = 'package_move' AND key = 'last_nonce';",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read package move commit marker: {e}"))?;

    if committed_nonce == Some(journal.move_nonce) {
        if let Some(aside) = &journal.aside {
            if aside.exists() {
                fs::remove_dir_all(aside).map_err(|e| {
                    format!(
                        "Failed to remove replaced folder {} after committed move: {e}",
                        aside.display()
                    )
                })?;
            }
        }
    } else {
        let aside_exists = journal.aside.as_ref().is_some_and(|a| a.exists());
        if journal.from.exists() && journal.to.exists() && (journal.aside.is_none() || aside_exists)
        {
            return Err(format!(
                "Package move recovery conflict: both {} and {} exist; journal kept",
                journal.from.display(),
                journal.to.display()
            ));
        }
        if !journal.from.exists() && journal.to.exists() {
            if let Some(parent) = journal.from.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to restore parent dir for move recovery: {e}"))?;
            }
            fs::rename(&journal.to, &journal.from).map_err(|e| {
                format!(
                    "Failed to undo package move {} -> {}: {e}",
                    journal.to.display(),
                    journal.from.display()
                )
            })?;
        }
        if let Some(aside) = &journal.aside {
            if aside.exists() {
                if journal.to.exists() {
                    return Err(format!(
                        "Package move recovery conflict: {} blocks restoring {}; journal kept",
                        journal.to.display(),
                        aside.display()
                    ));
                }
                fs::rename(aside, &journal.to).map_err(|e| {
                    format!(
                        "Failed to restore displaced folder {} -> {}: {e}",
                        aside.display(),
                        journal.to.display()
                    )
                })?;
            }
        }
    }
    remove_move_journal(output_dir);
    Ok(true)
}

/// State of a package folder's `APPLY_HERE.txt` URL marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlMarker {
    /// `APPLY_HERE.txt` is a safe regular file with a valid HTTP(S) URL.
    Valid { raw: String, canonical: String },
    /// `APPLY_HERE.txt` is absent or empty/whitespace.
    Missing,
    /// `APPLY_HERE.txt` is unreadable, unsafe (symlink/non-file), invalid
    /// UTF-8, or does not contain a valid HTTP(S) URL.
    Broken,
}

impl UrlMarker {
    pub fn parse(text: &str) -> Self {
        let raw = text.trim();
        if raw.is_empty() {
            return Self::Missing;
        }
        let Ok(parsed) = url::Url::parse(raw) else {
            return Self::Broken;
        };
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Self::Broken;
        }
        let canonical = canonicalize_url(raw);
        if canonical.is_empty() {
            return Self::Broken;
        }
        Self::Valid {
            raw: raw.to_string(),
            canonical,
        }
    }
}

/// One package folder on disk and the parsed state of its `APPLY_HERE.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub path: PathBuf,
    pub marker: UrlMarker,
}

impl Package {
    /// Returns `None` when `root/name` is not a safe, existing folder.
    pub fn read(root: &Path, name: &str) -> Option<Self> {
        let path = safe_artifact_folder(root, name)
            .ok()
            .filter(|path| path.is_dir())?;
        let marker = match safe_artifact_file(&path, "APPLY_HERE.txt") {
            Err(_) => UrlMarker::Broken,
            Ok(file) => match fs::read_to_string(&file) {
                Ok(text) => UrlMarker::parse(&text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => UrlMarker::Missing,
                Err(_) => UrlMarker::Broken,
            },
        };
        Some(Self {
            name: name.to_string(),
            path,
            marker,
        })
    }

    pub fn job_url(&self) -> &str {
        match &self.marker {
            UrlMarker::Valid { raw, .. } => raw,
            UrlMarker::Missing | UrlMarker::Broken => "",
        }
    }

    pub fn canonical_url(&self) -> &str {
        match &self.marker {
            UrlMarker::Valid { canonical, .. } => canonical,
            UrlMarker::Missing | UrlMarker::Broken => "",
        }
    }

    pub fn has_valid_marker(&self) -> bool {
        matches!(self.marker, UrlMarker::Valid { .. })
    }
}

/// The columns of an application row needed to decide package ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageClaim {
    rowid: i64,
    pub app_id: String,
    pub folder_name: String,
    pub job_url: String,
}

impl PackageClaim {
    const COLUMNS: &'static str = "a.rowid, a.id, a.folder_name, a.job_url";

    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            rowid: row.get(0)?,
            app_id: row.get(1)?,
            folder_name: row.get(2)?,
            job_url: row.get(3)?,
        })
    }

    /// The folder that this row names: `folder_name`, or `app_id` when empty.
    pub fn package_name(&self) -> &str {
        if self.folder_name.is_empty() {
            &self.app_id
        } else {
            &self.folder_name
        }
    }
}

/// Folder name referenced by an application row (`folder_name`, or `id` when empty).
pub fn row_package_name(app: &ApplicationRecord) -> &str {
    if app.folder_name.is_empty() {
        &app.id
    } else {
        &app.folder_name
    }
}

/// Lists immediate non-hidden subdirectory names of `dir`.
pub fn folder_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// Ownership classification of one package folder under rules (a) and (b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageOwnership {
    /// Uniquely owned by this application row (unique exact URL match, else
    /// unique canonical URL match).
    Owned(String),
    /// Valid HTTP(S) URL marker matching no database row, and no database row
    /// claims this folder name. Safe to show as a standalone applied job.
    Unowned,
    /// Two or more database rows match the marker (exact tie, or canonical tie
    /// with no unique exact match). No owner.
    Ambiguous,
    /// Valid URL marker matches no row, but a database row already names this
    /// folder for a different job. No owner.
    Contradiction,
    /// `APPLY_HERE.txt` is missing or empty. No owner.
    MissingMarker,
    /// `APPLY_HERE.txt` is unreadable, unsafe, or not a valid HTTP(S) URL. No owner.
    BrokenMarker,
}

impl PackageOwnership {
    pub fn owner_id(&self) -> Option<&str> {
        match self {
            Self::Owned(id) => Some(id.as_str()),
            _ => None,
        }
    }

    pub fn is_owned_by(&self, app_id: &str) -> bool {
        matches!(self, Self::Owned(id) if id == app_id)
    }

    pub fn can_use_for(&self, app_id: Option<&str>) -> bool {
        match app_id {
            Some(id) => self.is_owned_by(id),
            None => matches!(self, Self::Unowned),
        }
    }

    pub fn reason(&self, name: &str) -> String {
        match self {
            Self::Owned(_) => format!("Application package {name} belongs to another job"),
            Self::Unowned => format!("Application package {name} is not owned by this job"),
            Self::Ambiguous => {
                format!("Application package {name} matches multiple jobs (URL tie)")
            }
            Self::Contradiction => format!(
                "Application package {name} has a URL marker that contradicts the row naming it"
            ),
            Self::MissingMarker => format!(
                "Application package {name} has no APPLY_HERE.txt link. Open the {name} folder, add APPLY_HERE.txt with the job URL, and try again."
            ),
            Self::BrokenMarker => format!(
                "Application package {name} has an invalid or unreadable APPLY_HERE.txt link. Open the {name} folder, put a valid http(s) job URL in APPLY_HERE.txt, and try again."
            ),
        }
    }
}

/// Result of matching a raw job URL against database rows using rule (a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlMatch {
    Unique(String),
    None,
    Ambiguous,
}

/// Selects the unique owner from all rows sharing a canonical URL (rule a).
fn select_owner_from_claims(raw_url: &str, claims: &[PackageClaim]) -> UrlMatch {
    if claims.is_empty() {
        return UrlMatch::None;
    }
    let mut exact = claims
        .iter()
        .filter(|claim| claim.job_url.trim() == raw_url);
    if let Some(first_exact) = exact.next() {
        return if exact.next().is_none() {
            UrlMatch::Unique(first_exact.app_id.clone())
        } else {
            UrlMatch::Ambiguous
        };
    }
    if claims.len() == 1 {
        UrlMatch::Unique(claims[0].app_id.clone())
    } else {
        UrlMatch::Ambiguous
    }
}

/// Matches a raw job URL against the database using rule (a): exact URL match
/// wins if unique; canonical match wins only if unique; any tie is `Ambiguous`.
pub fn match_url_on_conn(conn: &Connection, raw_url: &str) -> Result<UrlMatch, DbError> {
    let raw = raw_url.trim();
    let canonical = canonicalize_url(raw);
    if canonical.is_empty() {
        return Ok(UrlMatch::None);
    }
    let by_url = claims_by_url_on_conn(conn, &HashSet::from([canonical.clone()]))?;
    let claims = by_url
        .get(&canonical)
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(select_owner_from_claims(raw, claims))
}

fn classify_package(
    package: &Package,
    by_url: &HashMap<String, Vec<PackageClaim>>,
    named_folders: &HashSet<String>,
) -> PackageOwnership {
    let (raw, canonical) = match &package.marker {
        UrlMarker::Missing => return PackageOwnership::MissingMarker,
        UrlMarker::Broken => return PackageOwnership::BrokenMarker,
        UrlMarker::Valid { raw, canonical } => (raw.as_str(), canonical.as_str()),
    };
    if let Some(claims) = by_url.get(canonical) {
        return match select_owner_from_claims(raw, claims) {
            UrlMatch::Unique(app_id) => PackageOwnership::Owned(app_id),
            UrlMatch::Ambiguous => PackageOwnership::Ambiguous,
            UrlMatch::None => unreachable!("non-empty claims always yield Unique or Ambiguous"),
        };
    }
    if named_folders.contains(&package.name) {
        PackageOwnership::Contradiction
    } else {
        PackageOwnership::Unowned
    }
}

/// Resolves ownership of every package in `packages` from one snapshot and at
/// most one database URL scan. Row status never matters here.
pub fn resolve_packages_on_conn(
    conn: &Connection,
    packages: &[Package],
) -> Result<Vec<PackageOwnership>, DbError> {
    if packages.is_empty() {
        return Ok(Vec::new());
    }
    let urls: HashSet<String> = packages
        .iter()
        .filter_map(|package| match &package.marker {
            UrlMarker::Valid { canonical, .. } => Some(canonical.clone()),
            UrlMarker::Missing | UrlMarker::Broken => None,
        })
        .collect();
    let by_url = claims_by_url_on_conn(conn, &urls)?;
    let unmatched_names: Vec<String> = packages
        .iter()
        .filter_map(|package| match &package.marker {
            UrlMarker::Valid { canonical, .. } if !by_url.contains_key(canonical) => {
                Some(package.name.clone())
            }
            _ => None,
        })
        .collect();
    let named_folders = if unmatched_names.is_empty() {
        HashSet::new()
    } else {
        named_folders_on_conn(conn, &unmatched_names)?
    };
    Ok(packages
        .iter()
        .map(|package| classify_package(package, &by_url, &named_folders))
        .collect())
}

/// Verified packages and named-folder diagnostics for one application row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedRowPackages {
    /// Verified package owned by this row in `output/applied/`.
    pub applied: Option<Package>,
    /// Verified package owned by this row in `output/applications/`.
    pub queued: Option<Package>,
    /// If the folder named by this row exists in `output/applied/` but is NOT
    /// owned by this row, its folder name and classification.
    pub named_applied_issue: Option<(String, PackageOwnership)>,
    /// If the folder named by this row exists in `output/applications/` but is
    /// NOT owned by this row, its folder name and classification.
    pub named_queued_issue: Option<(String, PackageOwnership)>,
}

impl ResolvedRowPackages {
    /// Folder name to display for this row in the tracker: only a package
    /// proven owned by this row, never another application's or unverified folder.
    pub fn tracker_folder_name(&self) -> &str {
        if let Some(pkg) = &self.applied {
            &pkg.name
        } else if let Some(pkg) = &self.queued {
            &pkg.name
        } else {
            ""
        }
    }
}

/// Output of the single-snapshot resolver for a batch of rows and optional
/// standalone applied packages.
#[derive(Debug, Default)]
pub struct ResolvedSnapshot {
    pub by_row: HashMap<String, ResolvedRowPackages>,
    pub unowned_applied: Vec<Package>,
}

impl ResolvedSnapshot {
    pub fn row(&self, app_id: &str) -> Option<&ResolvedRowPackages> {
        self.by_row.get(app_id)
    }
}

struct PendingRowCheck {
    app_id: String,
    canonical_url: String,
    named_applied_idx: Option<usize>,
    named_queued_idx: Option<usize>,
    applied_url_candidates: Vec<usize>,
    queued_url_candidates: Vec<usize>,
}

/// Changes on every write to, or replacement of, a folder or its `APPLY_HERE.txt`.
pub type FolderMarkerRevision = (Option<(u64, u64, i64, i64)>, Option<(u64, u64, i64, i64)>);

fn path_revision(path: &Path) -> Option<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path).ok()?;
    Some((m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}

pub fn folder_marker_revision(folder: &Path) -> FolderMarkerRevision {
    (
        path_revision(folder),
        path_revision(&folder.join("APPLY_HERE.txt")),
    )
}

#[derive(Default)]
struct CachedDirPackages {
    entries: HashMap<String, (FolderMarkerRevision, Option<Package>)>,
    by_canonical: HashMap<String, Vec<Package>>,
}

/// Caches canonical-URL package lookups for `applications/` and `applied/`.
#[derive(Default)]
pub struct DirPackageCache {
    dirs: Mutex<HashMap<PathBuf, CachedDirPackages>>,
    marker_reads: AtomicUsize,
}

impl DirPackageCache {
    pub fn clear(&self) {
        self.dirs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn marker_reads(&self) -> usize {
        self.marker_reads.load(Ordering::Relaxed)
    }

    fn lookup_canonical(
        &self,
        dir: &Path,
        wanted: &HashSet<&str>,
    ) -> HashMap<String, Vec<Package>> {
        if crate::sync::ensure_no_symlink_components(dir).is_err() {
            self.dirs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(dir);
            return HashMap::new();
        }
        let names = folder_names(dir);
        let current: HashSet<&str> = names.iter().map(String::as_str).collect();
        let mut dirs = self.dirs.lock().unwrap_or_else(|e| e.into_inner());
        let cached = dirs.entry(dir.to_path_buf()).or_default();
        let mut dirty = cached.entries.len() != current.len()
            || cached.entries.keys().any(|k| !current.contains(k.as_str()));
        if dirty {
            cached.entries.retain(|k, _| current.contains(k.as_str()));
        }
        for name in &names {
            let rev = folder_marker_revision(&dir.join(name));
            if cached.entries.get(name).is_none_or(|(old, _)| *old != rev) {
                self.marker_reads.fetch_add(1, Ordering::Relaxed);
                cached
                    .entries
                    .insert(name.clone(), (rev, Package::read(dir, name)));
                dirty = true;
            }
        }
        if dirty {
            cached.by_canonical.clear();
            let mut sorted: Vec<_> = cached.entries.keys().collect();
            sorted.sort_unstable();
            for name in sorted {
                if let Some((_, Some(pkg))) = cached.entries.get(name) {
                    if !pkg.canonical_url().is_empty() {
                        cached
                            .by_canonical
                            .entry(pkg.canonical_url().to_string())
                            .or_default()
                            .push(pkg.clone());
                    }
                }
            }
        }
        wanted
            .iter()
            .filter_map(|&u| cached.by_canonical.get(u).map(|p| (u.into(), p.clone())))
            .collect()
    }
}

/// Resolves package ownership for all `rows` (and optionally standalone unowned
/// applied packages) from one database snapshot `conn` with at most one URL scan.
pub fn resolve_snapshot_on_conn<F>(
    conn: &Connection,
    rows: &[ApplicationRecord],
    applied_dir: &Path,
    apps_dir: &Path,
    unowned_candidates: Option<Vec<String>>,
    mut read_unowned: F,
    dir_cache: Option<&DirPackageCache>,
) -> Result<ResolvedSnapshot, DbError>
where
    F: FnMut(&str) -> Option<Package>,
{
    let mut batch: Vec<Package> = Vec::new();
    let mut batch_index: HashMap<PathBuf, usize> = HashMap::new();
    fn push_pkg(
        batch: &mut Vec<Package>,
        batch_index: &mut HashMap<PathBuf, usize>,
        pkg: Package,
    ) -> usize {
        if let Some(&idx) = batch_index.get(&pkg.path) {
            idx
        } else {
            let idx = batch.len();
            batch_index.insert(pkg.path.clone(), idx);
            batch.push(pkg);
            idx
        }
    }

    let mut pending_rows: Vec<PendingRowCheck> = Vec::with_capacity(rows.len());
    let mut need_applied_scan = false;
    let mut need_queued_scan = false;

    for row in rows {
        let named = row_package_name(row);
        let named_applied = Package::read(applied_dir, named);
        let named_queued = Package::read(apps_dir, named);
        let raw_url = row.job_url.trim();
        let canonical_url = canonicalize_url(raw_url);
        let exact_applied_hit = !raw_url.is_empty()
            && named_applied
                .as_ref()
                .is_some_and(|pkg| pkg.job_url() == raw_url);
        let exact_queued_hit = !raw_url.is_empty()
            && named_queued
                .as_ref()
                .is_some_and(|pkg| pkg.job_url() == raw_url);
        if !canonical_url.is_empty() && !exact_applied_hit {
            need_applied_scan = true;
        }
        if !canonical_url.is_empty() && !exact_queued_hit {
            need_queued_scan = true;
        }
        let named_applied_idx = named_applied.map(|p| push_pkg(&mut batch, &mut batch_index, p));
        let named_queued_idx = named_queued.map(|p| push_pkg(&mut batch, &mut batch_index, p));
        pending_rows.push(PendingRowCheck {
            app_id: row.id.clone(),
            canonical_url,
            named_applied_idx,
            named_queued_idx,
            applied_url_candidates: Vec::new(),
            queued_url_candidates: Vec::new(),
        });
    }

    let fallback;
    let cache = match dir_cache {
        Some(c) => c,
        None => {
            fallback = DirPackageCache::default();
            &fallback
        }
    };
    for (needed, dir, is_applied) in [
        (need_applied_scan, applied_dir, true),
        (need_queued_scan, apps_dir, false),
    ] {
        if !needed {
            continue;
        }
        let wanted: HashSet<&str> = pending_rows
            .iter()
            .map(|p| p.canonical_url.as_str())
            .filter(|u| !u.is_empty())
            .collect();
        let by_canonical = cache.lookup_canonical(dir, &wanted);
        for pending in &mut pending_rows {
            if let Some(pkgs) = by_canonical.get(&pending.canonical_url) {
                let ids: Vec<usize> = pkgs
                    .iter()
                    .map(|p| push_pkg(&mut batch, &mut batch_index, p.clone()))
                    .collect();
                if is_applied {
                    pending.applied_url_candidates = ids;
                } else {
                    pending.queued_url_candidates = ids;
                }
            }
        }
    }

    let mut unowned_indices: Vec<usize> = Vec::new();
    if let Some(mut names) = unowned_candidates {
        let named = named_folders_on_conn(conn, &names)?;
        names.retain(|name| !named.contains(name));
        names.sort_unstable();
        for name in names {
            if let Some(pkg) = read_unowned(&name) {
                if pkg.has_valid_marker() {
                    unowned_indices.push(push_pkg(&mut batch, &mut batch_index, pkg));
                }
            }
        }
    }

    // Single ownership resolution pass across every collected package.
    let ownerships = resolve_packages_on_conn(conn, &batch)?;

    let mut by_row = HashMap::with_capacity(pending_rows.len());
    for pending in pending_rows {
        let mut resolved = ResolvedRowPackages::default();
        if let Some(idx) = pending.named_applied_idx {
            let ownership = &ownerships[idx];
            if ownership.is_owned_by(&pending.app_id) {
                resolved.applied = Some(batch[idx].clone());
            } else {
                resolved.named_applied_issue = Some((batch[idx].name.clone(), ownership.clone()));
            }
        }
        if resolved.applied.is_none() {
            for idx in pending.applied_url_candidates {
                if ownerships[idx].is_owned_by(&pending.app_id) {
                    resolved.applied = Some(batch[idx].clone());
                    break;
                }
            }
        }
        if let Some(idx) = pending.named_queued_idx {
            let ownership = &ownerships[idx];
            if ownership.is_owned_by(&pending.app_id) {
                resolved.queued = Some(batch[idx].clone());
            } else {
                resolved.named_queued_issue = Some((batch[idx].name.clone(), ownership.clone()));
            }
        }
        if resolved.queued.is_none() {
            for idx in pending.queued_url_candidates {
                if ownerships[idx].is_owned_by(&pending.app_id) {
                    resolved.queued = Some(batch[idx].clone());
                    break;
                }
            }
        }
        by_row.insert(pending.app_id, resolved);
    }

    let mut seen_unowned_urls = HashSet::new();
    let mut unowned_applied = Vec::new();
    for idx in unowned_indices {
        if matches!(ownerships[idx], PackageOwnership::Unowned)
            && seen_unowned_urls.insert(batch[idx].canonical_url().to_string())
        {
            unowned_applied.push(batch[idx].clone());
        }
    }

    Ok(ResolvedSnapshot {
        by_row,
        unowned_applied,
    })
}

/// The conditions under which a row names a folder in the list `marks`, as in
/// [`PackageClaim::package_name`]. Each one is a seek in its own index.
fn naming_conditions(conn: &Connection, marks: &str) -> Result<Vec<String>, DbError> {
    let mut conditions = vec![format!("a.folder_name IN ({marks})")];
    let ids_are_names = conn
        .prepare_cached("SELECT 1 FROM applications WHERE folder_name = '' LIMIT 1;")?
        .exists([])?;
    if ids_are_names {
        conditions.push(format!("a.id IN ({marks}) AND a.folder_name = ''"));
    }
    Ok(conditions)
}

/// Returns the folders that any database row names. Reads only indexes.
pub fn named_folders_on_conn(
    conn: &Connection,
    names: &[String],
) -> Result<HashSet<String>, DbError> {
    let mut named = HashSet::new();
    for chunk in names.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        for (column, condition) in ["a.folder_name", "a.id"]
            .into_iter()
            .zip(naming_conditions(conn, &marks)?)
        {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {column} FROM applications a WHERE {condition};"
            ))?;
            for name in stmt.query_map(params_from_iter(chunk), |row| row.get(0))? {
                named.insert(name?);
            }
        }
    }
    Ok(named)
}

static STALE_URL_SCANS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[doc(hidden)]
pub fn stale_url_scan_count() -> usize {
    STALE_URL_SCANS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Returns the rows that have each canonical URL, oldest first. Rows without a
/// current stored value are compared in Rust, so the answer is exact even
/// before `refresh_canonical_urls` has run.
pub fn claims_by_url_on_conn(
    conn: &Connection,
    urls: &HashSet<String>,
) -> Result<HashMap<String, Vec<PackageClaim>>, DbError> {
    let mut claims: HashMap<String, Vec<PackageClaim>> = HashMap::new();
    if urls.is_empty() {
        return Ok(claims);
    }
    let rules = canonical_url_rules();
    let columns = PackageClaim::COLUMNS;
    let source = "dashboard_app_state das INDEXED BY idx_das_canonical_url";
    let mut stored = conn.prepare_cached(&format!(
        "SELECT {columns} FROM {source} CROSS JOIN applications a ON a.rowid = das.app_rowid
         WHERE das.url_rules = ?1 AND das.canonical_url = ?2;"
    ))?;
    for url in urls {
        for row in stored.query_map(params![rules, url], PackageClaim::from_row)? {
            claims.entry(url.clone()).or_default().push(row?);
        }
    }
    let mut by_rowid = conn.prepare_cached(&format!(
        "SELECT {columns} FROM applications a WHERE a.rowid = ?1;"
    ))?;
    let mut stale: Vec<(i64, String)> = Vec::new();
    for side in ["<", ">"] {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT das.app_rowid, das.job_url FROM {source} WHERE das.url_rules {side} ?1;"
        ))?;
        for row in stmt.query_map(params![rules], |row| Ok((row.get(0)?, row.get(1)?)))? {
            stale.push(row?);
        }
    }
    if !stale.is_empty() {
        STALE_URL_SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    for (rowid, canonical) in rows_with_canonical_url(&stale, urls) {
        let claim = by_rowid.query_row([rowid], PackageClaim::from_row)?;
        claims.entry(canonical).or_default().push(claim);
    }
    for rows in claims.values_mut() {
        rows.sort_unstable_by_key(|claim| claim.rowid);
    }
    Ok(claims)
}

/// Parses every URL, on several threads when all rows of a large database are stale.
fn rows_with_canonical_url(rows: &[(i64, String)], urls: &HashSet<String>) -> Vec<(i64, String)> {
    let search = |rows: &[(i64, String)]| -> Vec<(i64, String)> {
        rows.iter()
            .map(|(rowid, job_url)| (*rowid, canonicalize_url(job_url)))
            .filter(|(_, canonical)| urls.contains(canonical))
            .collect()
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let chunk = rows.len().div_ceil(threads).max(2000);
    if rows.len() <= chunk {
        return search(rows);
    }
    std::thread::scope(|scope| {
        let workers: Vec<_> = rows
            .chunks(chunk)
            .map(|rows| scope.spawn(move || search(rows)))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("URL parsing does not panic"))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard_index::{canonical_urls_are_stale_on_conn, refresh_canonical_urls};
    use crate::db::{get_connection, init_db, list_applications, update_application_status};

    /// `(id, folder_name, job_url)`, oldest first.
    fn database(rows: &[(&str, &str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("packages.db");
        init_db(Some(&db)).unwrap();
        let conn = get_connection(Some(&db)).unwrap();
        for (id, folder, url) in rows {
            conn.execute(
                "INSERT INTO applications (id, company, title, job_url, platform, status,
                    submission_type, folder_name, created_at, updated_at)
                 VALUES (?1, 'Nova', 'Engineer', ?3, 'Generic', 'pending', 'manual', ?2, '1', '1');",
                [id, folder, url],
            )
            .unwrap();
        }
        (dir, db)
    }

    fn package(name: &str, marker: UrlMarker) -> Package {
        Package {
            name: name.into(),
            path: PathBuf::from(name),
            marker,
        }
    }

    fn valid_package(name: &str, url: &str) -> Package {
        package(name, UrlMarker::parse(url))
    }

    #[test]
    fn ownership_table_covers_every_marker_and_folder_name_combination() {
        // Rows covering:
        // - `a` and `b`: same canonical URL, distinct exact URLs (?ref=a vs ?ref=b)
        // - `u`: unique canonical URL (?ref=db)
        // - `exact-tie-1`, `exact-tie-2`: identical exact URL
        // - `other`: unrelated row
        // - `no-folder`: empty folder_name (so its id is its named folder)
        let (_dir, db) = database(&[
            ("a", "folder-a", "https://example.test/pair?ref=a"),
            ("b", "folder-b", "https://example.test/pair?ref=b"),
            ("u", "folder-u", "https://example.test/unique?ref=db"),
            ("exact-tie-1", "folder-et1", "https://example.test/same"),
            ("exact-tie-2", "folder-et2", "https://example.test/same"),
            ("other", "folder-other", "https://example.test/other"),
            ("no-folder", "", "https://example.test/no-folder"),
        ]);

        // Table: (label, folder_name, marker, expected ownership)
        // Marker states: exact, exact tie, canonical unique, canonical tie, missing, broken,
        // plus unmatched valid URL.
        // Folder name states: own, other, none.
        let cases: Vec<(&str, &str, UrlMarker, PackageOwnership)> = vec![
            // 1. Exact URL match -> owner is always the unique exact match
            (
                "exact + own",
                "folder-b",
                UrlMarker::parse("https://example.test/pair?ref=b"),
                PackageOwnership::Owned("b".into()),
            ),
            (
                "exact + other (folder name loses to exact URL)",
                "folder-a",
                UrlMarker::parse("https://example.test/pair?ref=b"),
                PackageOwnership::Owned("b".into()),
            ),
            (
                "exact + none",
                "unclaimed",
                UrlMarker::parse("https://example.test/pair?ref=b"),
                PackageOwnership::Owned("b".into()),
            ),
            // 2. Exact URL tie -> always Ambiguous (no owner)
            (
                "exact tie + own",
                "folder-et1",
                UrlMarker::parse("https://example.test/same"),
                PackageOwnership::Ambiguous,
            ),
            (
                "exact tie + other",
                "folder-other",
                UrlMarker::parse("https://example.test/same"),
                PackageOwnership::Ambiguous,
            ),
            (
                "exact tie + none",
                "unclaimed",
                UrlMarker::parse("https://example.test/same"),
                PackageOwnership::Ambiguous,
            ),
            // 3. Canonical unique match -> owner is always the unique canonical row
            (
                "canonical unique + own",
                "folder-u",
                UrlMarker::parse("https://example.test/unique?ref=pkg"),
                PackageOwnership::Owned("u".into()),
            ),
            (
                "canonical unique + other",
                "folder-other",
                UrlMarker::parse("https://example.test/unique?ref=pkg"),
                PackageOwnership::Owned("u".into()),
            ),
            (
                "canonical unique + none",
                "unclaimed",
                UrlMarker::parse("https://example.test/unique?ref=pkg"),
                PackageOwnership::Owned("u".into()),
            ),
            // 4. Canonical tie (two rows share canonical URL, neither exact) -> always Ambiguous
            (
                "canonical tie + own",
                "folder-a",
                UrlMarker::parse("https://example.test/pair"),
                PackageOwnership::Ambiguous,
            ),
            (
                "canonical tie + other",
                "folder-other",
                UrlMarker::parse("https://example.test/pair?ref=third"),
                PackageOwnership::Ambiguous,
            ),
            (
                "canonical tie + none",
                "unclaimed",
                UrlMarker::parse("https://example.test/pair"),
                PackageOwnership::Ambiguous,
            ),
            // 5. Missing marker -> always MissingMarker (no owner)
            (
                "missing + own",
                "folder-u",
                UrlMarker::Missing,
                PackageOwnership::MissingMarker,
            ),
            (
                "missing + other",
                "folder-other",
                UrlMarker::Missing,
                PackageOwnership::MissingMarker,
            ),
            (
                "missing + none",
                "unclaimed",
                UrlMarker::Missing,
                PackageOwnership::MissingMarker,
            ),
            // 6. Broken marker -> always BrokenMarker (no owner)
            (
                "broken + own",
                "folder-u",
                UrlMarker::parse("not a valid url"),
                PackageOwnership::BrokenMarker,
            ),
            (
                "broken + other",
                "folder-other",
                UrlMarker::parse("javascript:alert(1)"),
                PackageOwnership::BrokenMarker,
            ),
            (
                "broken + none",
                "unclaimed",
                UrlMarker::Broken,
                PackageOwnership::BrokenMarker,
            ),
            // 7. Valid URL matching no row -> Unowned if unnamed, Contradiction if named
            (
                "unmatched + named by folder_name -> contradiction",
                "folder-a",
                UrlMarker::parse("https://example.test/fresh"),
                PackageOwnership::Contradiction,
            ),
            (
                "unmatched + named by empty-folder id -> contradiction",
                "no-folder",
                UrlMarker::parse("https://example.test/fresh"),
                PackageOwnership::Contradiction,
            ),
            (
                "unmatched + none -> unowned",
                "unclaimed",
                UrlMarker::parse("https://example.test/fresh"),
                PackageOwnership::Unowned,
            ),
        ];

        let packages: Vec<Package> = cases
            .iter()
            .map(|(_, name, marker, _)| package(name, marker.clone()))
            .collect();
        let conn = get_connection(Some(&db)).unwrap();
        for refresh in [false, true] {
            if refresh {
                refresh_canonical_urls(Some(&db)).unwrap();
            }
            assert_eq!(canonical_urls_are_stale_on_conn(&conn).unwrap(), !refresh);
            let actual = resolve_packages_on_conn(&conn, &packages).unwrap();
            for ((label, _, _, expected), got) in cases.iter().zip(actual.iter()) {
                assert_eq!(got, expected, "case '{label}' (refreshed={refresh})");
            }
        }
    }

    #[test]
    fn disk_reader_distinguishes_valid_missing_and_broken_markers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let valid = root.join("valid");
        fs::create_dir_all(&valid).unwrap();
        fs::write(valid.join("APPLY_HERE.txt"), "https://example.test/ok\n").unwrap();
        assert_eq!(
            Package::read(root, "valid").unwrap().marker,
            UrlMarker::Valid {
                raw: "https://example.test/ok".into(),
                canonical: "https://example.test/ok".into(),
            }
        );

        let missing = root.join("missing");
        fs::create_dir_all(&missing).unwrap();
        assert_eq!(
            Package::read(root, "missing").unwrap().marker,
            UrlMarker::Missing
        );

        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("APPLY_HERE.txt"), "   \n").unwrap();
        assert_eq!(
            Package::read(root, "empty").unwrap().marker,
            UrlMarker::Missing
        );

        let bad_url = root.join("bad-url");
        fs::create_dir_all(&bad_url).unwrap();
        fs::write(bad_url.join("APPLY_HERE.txt"), "URL not found").unwrap();
        assert_eq!(
            Package::read(root, "bad-url").unwrap().marker,
            UrlMarker::Broken
        );

        let bad_utf8 = root.join("bad-utf8");
        fs::create_dir_all(&bad_utf8).unwrap();
        fs::write(bad_utf8.join("APPLY_HERE.txt"), [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(
            Package::read(root, "bad-utf8").unwrap().marker,
            UrlMarker::Broken
        );
    }

    #[test]
    fn every_stale_row_is_compared_on_every_thread() {
        let rows: Vec<(i64, String)> = (0..20_000)
            .map(|i| (i, format!("https://example.test/{}?ref=x", i % 10_000)))
            .collect();
        let urls = HashSet::from([
            "https://example.test/0".to_string(),
            "https://example.test/9999".to_string(),
        ]);
        let rowids: Vec<i64> = rows_with_canonical_url(&rows, &urls)
            .into_iter()
            .map(|(rowid, _)| rowid)
            .collect();
        assert_eq!(rowids, [0, 9_999, 10_000, 19_999]);
    }

    #[test]
    fn snapshot_resolver_deduplicates_unowned_and_resolves_stored_names() {
        let (dir, db) = database(&[
            ("a", "shared", "https://example.test/job?ref=a"),
            ("b", "other", "https://example.test/job?ref=b"),
            ("c", "no-marker", "https://example.test/c"),
        ]);
        let applied = dir.path().join("applied");
        let apps = dir.path().join("applications");
        fs::create_dir_all(&applied).unwrap();
        fs::create_dir_all(&apps).unwrap();

        let write_pkg = |root: &Path, name: &str, url: Option<&str>| {
            let path = root.join(name);
            fs::create_dir_all(&path).unwrap();
            if let Some(url) = url {
                fs::write(path.join("APPLY_HERE.txt"), url).unwrap();
            }
        };
        // `shared` has `b`'s exact URL even though `a` names `shared`.
        write_pkg(&applied, "shared", Some("https://example.test/job?ref=b"));
        write_pkg(&applied, "no-marker", None);
        write_pkg(&applied, "loose", Some("https://example.test/loose?ref=1"));
        write_pkg(&applied, "z-copy", Some("https://example.test/loose"));
        write_pkg(&applied, "empty", None);

        let conn = get_connection(Some(&db)).unwrap();
        let rows = list_applications(None, Some(&db)).unwrap();
        let mut read = Vec::new();
        let snapshot = resolve_snapshot_on_conn(
            &conn,
            &rows,
            &applied,
            &apps,
            Some(folder_names(&applied)),
            |name| {
                read.push(name.to_string());
                Package::read(&applied, name)
            },
            None,
        )
        .unwrap();

        // `b` owns `shared` by exact URL; `a` gets nothing (not `shared`).
        assert_eq!(snapshot.row("b").unwrap().tracker_folder_name(), "shared");
        assert_eq!(snapshot.row("a").unwrap().tracker_folder_name(), "");
        assert_eq!(
            snapshot.row("a").unwrap().named_applied_issue,
            Some(("shared".into(), PackageOwnership::Owned("b".into())))
        );
        // `c` has a missing marker at `no-marker`.
        assert_eq!(snapshot.row("c").unwrap().tracker_folder_name(), "");
        assert_eq!(
            snapshot.row("c").unwrap().named_applied_issue,
            Some(("no-marker".into(), PackageOwnership::MissingMarker))
        );
        // Only `loose` is returned as unowned (deduplicated with `z-copy`; `empty` excluded).
        assert_eq!(
            snapshot
                .unowned_applied
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["loose"]
        );
        // Named folders (`shared`, `no-marker`) were skipped by the unowned reader.
        assert_eq!(read, ["empty", "loose", "z-copy"]);
    }

    #[test]
    fn only_a_new_url_expires_the_stored_canonical_url() {
        let (_dir, db) = database(&[("a", "a", "https://example.test/1")]);
        let conn = get_connection(Some(&db)).unwrap();
        let has = |url: &str| {
            let urls = HashSet::from([url.to_string()]);
            claims_by_url_on_conn(&conn, &urls)
                .unwrap()
                .contains_key(url)
        };
        refresh_canonical_urls(Some(&db)).unwrap();
        update_application_status("a", "applied", None, None, None, Some(&db)).unwrap();
        assert!(!canonical_urls_are_stale_on_conn(&conn).unwrap());
        assert!(has("https://example.test/1"));
        conn.execute(
            "UPDATE applications SET job_url = 'https://example.test/2?ref=x';",
            [],
        )
        .unwrap();
        assert!(canonical_urls_are_stale_on_conn(&conn).unwrap());
        assert!(has("https://example.test/2"));
        assert!(!has("https://example.test/1"));
    }

    #[test]
    fn resolve_snapshot_handles_100k_stale_rows_with_150_lookups_in_one_scan() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("scale.db");
        init_db(Some(&db)).unwrap();
        let applied = dir.path().join("applied");
        let apps = dir.path().join("applications");
        fs::create_dir_all(&applied).unwrap();
        fs::create_dir_all(&apps).unwrap();

        let mut conn = get_connection(Some(&db)).unwrap();
        // Use minimal search text so FTS5 trigram indexing stays fast in debug test runs
        // while still populating 100,000 real rows and stale `dashboard_app_state` entries.
        let tx = conn.transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO applications (id, company, title, job_url, platform, status,
                        submission_type, folder_name, created_at, updated_at)
                     VALUES (?1, '', '', ?2, '', 'applied', 'manual', ?3, '2026-01-01', ?4);",
                )
                .unwrap();
            for i in 0..100_000usize {
                let id = format!("a{i:06}");
                let url = format!("https://e.t/j/{i}?ref=s");
                let folder = if i < 150 { "" } else { id.as_str() };
                let updated = format!(
                    "2026-01-01 {:02}:{:02}:{:02}",
                    (i / 3600) % 24,
                    (i / 60) % 60,
                    i % 60
                );
                stmt.execute(params![id, url, folder, updated]).unwrap();
            }
        }
        tx.commit().unwrap();

        for i in 0..150usize {
            let folder = applied.join(format!("pkg-{i:03}"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join("APPLY_HERE.txt"),
                format!("https://e.t/j/{i}?ref=p"),
            )
            .unwrap();
        }

        // Fetch the 150 visible rows that need a lookup.
        let mut visible = Vec::with_capacity(150);
        for i in 0..150usize {
            visible.push(
                crate::db::get_application_on_conn(&conn, &format!("a{i:06}"))
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(canonical_urls_are_stale_on_conn(&conn).unwrap());

        let scans_before = STALE_URL_SCANS.load(std::sync::atomic::Ordering::Relaxed);
        let started = std::time::Instant::now();
        let snapshot = resolve_snapshot_on_conn(
            &conn,
            &visible,
            &applied,
            &apps,
            Some(folder_names(&applied)),
            |name| Package::read(&applied, name),
            None,
        )
        .unwrap();
        let elapsed = started.elapsed();
        let scans_used = STALE_URL_SCANS.load(std::sync::atomic::Ordering::Relaxed) - scans_before;

        assert_eq!(
            scans_used, 1,
            "resolver must scan stale canonical URLs at most once for all 150 rows"
        );
        for i in 0..150usize {
            let id = format!("a{i:06}");
            let expected = format!("pkg-{i:03}");
            assert_eq!(snapshot.row(&id).unwrap().tracker_folder_name(), expected);
        }
        assert!(snapshot.unowned_applied.is_empty());
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "100k stale single-scan lookup took {:?}",
            elapsed
        );
    }

    #[test]
    fn recovery_keeps_journal_when_recreated_origin_blocks_restore() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        init_db(Some(&db)).unwrap();
        let conn = get_connection(Some(&db)).unwrap();
        let out = dir.path().join("output");
        let (from, to, aside) = (
            out.join("applied/p"),
            out.join("applications/p"),
            out.join("applications/.replaced-1"),
        );
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::create_dir_all(&aside).unwrap();
        write_move_journal(
            &out,
            &PackageMoveJournal {
                move_nonce: 99,
                from: from.clone(),
                to: to.clone(),
                aside: Some(aside.clone()),
            },
        )
        .unwrap();
        let err = recover_move_journal_on_conn(&conn, &out).unwrap_err();
        assert!(err.contains("conflict"), "{err}");
        assert!(out.join(MOVE_JOURNAL_FILE).is_file() && to.is_dir() && aside.is_dir());

        // Without aside (e.g., Mark Done) a recreated origin also conflicts.
        write_move_journal(
            &out,
            &PackageMoveJournal {
                move_nonce: 99,
                from,
                to,
                aside: None,
            },
        )
        .unwrap();
        assert!(recover_move_journal_on_conn(&conn, &out)
            .unwrap_err()
            .contains("conflict"));
        assert!(out.join(MOVE_JOURNAL_FILE).is_file());
    }

    #[test]
    fn dir_package_cache_rejects_root_replaced_by_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let root = dir.path().join("applications");
        fs::create_dir_all(root.join("p1")).unwrap();
        fs::write(root.join("p1/APPLY_HERE.txt"), "https://example.test/job/1").unwrap();
        let cache = DirPackageCache::default();
        let wanted = HashSet::from(["https://example.test/job/1"]);
        assert_eq!(cache.lookup_canonical(&root, &wanted).len(), 1);
        fs::rename(&root, &real).unwrap();
        std::os::unix::fs::symlink(&real, &root).unwrap();
        assert!(cache.lookup_canonical(&root, &wanted).is_empty());
    }

    #[test]
    fn valid_package_helper_matches_parse() {
        let p = valid_package("p", "https://example.test/job?utm_source=x");
        assert_eq!(p.job_url(), "https://example.test/job?utm_source=x");
        assert_eq!(p.canonical_url(), "https://example.test/job");
    }
}
