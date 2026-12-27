//! Decides which application owns an application package (a folder in `output/applied`
//! or `output/applications`). The tracker, its Applied view, Requeue, and Send All all
//! use [`package_owners_on_conn`], so they cannot disagree.

use crate::db::{canonical_url_rules, canonicalize_url, DbError};
use crate::sync::{safe_artifact_file, safe_artifact_folder};
use rusqlite::{params, params_from_iter, Connection};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// One package folder and the job URL in its `APPLY_HERE.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub path: PathBuf,
    /// Empty when the package has no readable URL file.
    pub job_url: String,
    pub canonical_url: String,
}

impl Package {
    /// Returns `None` when `root/name` is not a safe, existing folder.
    pub fn read(root: &Path, name: &str) -> Option<Self> {
        let path = safe_artifact_folder(root, name)
            .ok()
            .filter(|path| path.is_dir())?;
        let job_url = safe_artifact_file(&path, "APPLY_HERE.txt")
            .ok()
            .and_then(|file| fs::read_to_string(file).ok())
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        Some(Self {
            name: name.to_string(),
            path,
            canonical_url: canonicalize_url(&job_url),
            job_url,
        })
    }
}

/// The columns of an application row that decide package ownership.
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

    /// The folder that this row names: `folder_name`, or the id when that is empty.
    pub fn package_name(&self) -> &str {
        if self.folder_name.is_empty() {
            &self.app_id
        } else {
            &self.folder_name
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageOwner {
    pub app_id: String,
    /// The row names the folder, but the package was made for another job URL. It is
    /// not a job of its own, and it must not be sent for this row either.
    pub url_conflict: bool,
}

/// Returns the owner of each package, in the order of `packages`. The status of a row
/// never matters here: filter by status after the owner is known.
///
/// 1. A package belongs to the application with its job URL. When several rows have that
///    URL, the row that names the folder wins, then the oldest row.
/// 2. When no row has the URL, it belongs to the oldest row that names the folder.
pub fn package_owners_on_conn(
    conn: &Connection,
    packages: &[Package],
) -> Result<Vec<Option<PackageOwner>>, DbError> {
    let urls = packages
        .iter()
        .map(|package| package.canonical_url.clone())
        .filter(|url| !url.is_empty())
        .collect();
    let by_url = claims_by_url_on_conn(conn, &urls)?;
    let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    let by_name = claims_by_name_on_conn(conn, &names)?;
    Ok(packages
        .iter()
        .map(|package| {
            if let Some(claims) = by_url.get(&package.canonical_url) {
                return claims
                    .iter()
                    .find(|claim| claim.package_name() == package.name)
                    .or(claims.first())
                    .map(|claim| PackageOwner {
                        app_id: claim.app_id.clone(),
                        url_conflict: false,
                    });
            }
            by_name.get(&package.name).map(|claim| PackageOwner {
                app_id: claim.app_id.clone(),
                url_conflict: !package.canonical_url.is_empty() && !claim.job_url.trim().is_empty(),
            })
        })
        .collect())
}

/// Returns the packages that are jobs of their own: they have a URL and no owner. There
/// is one package for each URL, in name order. `read` is called only for folders that no
/// row names, because rule 2 gives every other folder an owner whatever its URL is.
pub fn unowned_packages_on_conn(
    conn: &Connection,
    mut names: Vec<String>,
    read: impl FnMut(String) -> Option<Package>,
) -> Result<Vec<Package>, DbError> {
    let named = named_folders_on_conn(conn, &names)?;
    names.retain(|name| !named.contains(name));
    names.sort_unstable();
    let packages: Vec<Package> = names
        .into_iter()
        .filter_map(read)
        .filter(|package| !package.canonical_url.is_empty())
        .collect();
    let owners = package_owners_on_conn(conn, &packages)?;
    let mut seen = HashSet::new();
    Ok(packages
        .into_iter()
        .zip(owners)
        .filter(|(package, owner)| owner.is_none() && seen.insert(package.canonical_url.clone()))
        .map(|(package, _)| package)
        .collect())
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

/// Returns the folders that a row names. It reads only indexes, for a long list.
fn named_folders_on_conn(conn: &Connection, names: &[String]) -> Result<HashSet<String>, DbError> {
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

/// Returns the oldest row that names each folder.
pub fn claims_by_name_on_conn(
    conn: &Connection,
    names: &[&str],
) -> Result<HashMap<String, PackageClaim>, DbError> {
    let mut claims: HashMap<String, PackageClaim> = HashMap::new();
    let columns = PackageClaim::COLUMNS;
    for chunk in names.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        for condition in naming_conditions(conn, &marks)? {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {columns} FROM applications a WHERE {condition};"
            ))?;
            for row in stmt.query_map(params_from_iter(chunk), PackageClaim::from_row)? {
                let claim = row?;
                let name = claim.package_name().to_string();
                if claims.get(&name).is_none_or(|old| claim.rowid < old.rowid) {
                    claims.insert(name, claim);
                }
            }
        }
    }
    Ok(claims)
}

/// Returns the rows that have each canonical URL, oldest first. Rows without a current
/// stored value are compared in Rust, so the answer is exact even before
/// `refresh_canonical_urls` has run.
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
    use crate::db::{get_connection, init_db, update_application_status};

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

    fn package(name: &str, url: &str) -> Package {
        Package {
            name: name.into(),
            path: PathBuf::from(name),
            job_url: url.into(),
            canonical_url: canonicalize_url(url),
        }
    }

    #[test]
    fn the_job_url_decides_the_owner_before_the_folder_name() {
        let (_dir, db) = database(&[
            ("a", "a", "https://example.test/a?utm_source=db"),
            ("b", "a", "https://example.test/b"),
            ("twin-1", "x", "https://example.test/twin"),
            ("twin-2", "twin", "https://example.test/twin/?ref=1"),
            ("no-folder", "", "https://example.test/no-folder"),
            ("no-url", "manual", ""),
        ]);
        let cases = [
            // (folder, URL in the folder, owner, conflict)
            ("a", "https://example.test/a", Some(("a", false))),
            ("a", "https://example.test/b", Some(("b", false))),
            ("a", "", Some(("a", false))),
            ("a", "https://example.test/other", Some(("a", true))),
            ("other", "https://example.test/a#top", Some(("a", false))),
            ("twin", "https://example.test/twin", Some(("twin-2", false))),
            (
                "loose",
                "https://example.test/twin",
                Some(("twin-1", false)),
            ),
            ("no-folder", "", Some(("no-folder", false))),
            ("manual", "https://example.test/m", Some(("no-url", false))),
            // An id is a folder name only for a row without one.
            ("b", "https://example.test/other", None),
            ("loose", "https://example.test/other", None),
            ("loose", "", None),
        ];
        let packages: Vec<Package> = cases.iter().map(|c| package(c.0, c.1)).collect();
        let expected: Vec<Option<PackageOwner>> = cases
            .iter()
            .map(|case| {
                case.2.map(|(id, url_conflict)| PackageOwner {
                    app_id: id.into(),
                    url_conflict,
                })
            })
            .collect();
        let conn = get_connection(Some(&db)).unwrap();
        for refresh in [false, true] {
            if refresh {
                refresh_canonical_urls(Some(&db)).unwrap();
            }
            assert_eq!(canonical_urls_are_stale_on_conn(&conn).unwrap(), !refresh);
            assert_eq!(package_owners_on_conn(&conn, &packages).unwrap(), expected);
        }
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
    fn unowned_packages_have_no_owner_and_are_unique() {
        let (_dir, db) = database(&[
            ("a", "a", "https://example.test/a"),
            ("b", "b", "https://example.test/b"),
        ]);
        let all = [
            package("z-copy", "https://example.test/loose"),
            package("a", "https://example.test/other"),
            package("b-copy", "https://example.test/b"),
            package("loose", "https://example.test/loose?ref=x"),
            package("empty", ""),
        ];
        let conn = get_connection(Some(&db)).unwrap();
        let names = all.iter().map(|p| p.name.clone()).collect();
        let mut read = Vec::new();
        let found = unowned_packages_on_conn(&conn, names, |name| {
            read.push(name.clone());
            all.iter().find(|p| p.name == name).cloned()
        })
        .unwrap();
        assert_eq!(found, [all[3].clone()]);
        assert_eq!(read, ["b-copy", "empty", "loose", "z-copy"]);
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
}
