use crate::utils::{get_project_root, now_utc_str};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

/// Chromium profile singleton lock/socket names shared by backup exclusions and pre-launch cleanup.
pub const CHROMIUM_SINGLETON_LOCKS: [&str; 3] =
    ["SingletonLock", "SingletonCookie", "SingletonSocket"];

/// Opens or creates a lock file without following symlinks or blocking on
/// FIFOs. Returns `(file, created)` and fails on symlinks (including dangling).
#[cfg(unix)]
pub fn open_lock_file_nofollow(path: &Path) -> std::io::Result<(File, bool)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(path)
    {
        Ok(file) => Ok((file, true)),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(path)?;
            Ok((file, false))
        }
        Err(err) => Err(err),
    }
}

fn local_hostname() -> std::io::Result<String> {
    let mut buf = [0u8; 256];
    // Safety: `buf` is writable for `buf.len()` bytes; kernel NUL-terminates or truncates.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

fn pid_is_alive(pid: u32) -> bool {
    let Ok(pid_t) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // Safety: signal 0 probes process existence without sending a signal.
    let rc = unsafe { libc::kill(pid_t, 0) };
    if rc == 0 {
        return true;
    }
    !matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    )
}

#[cfg(unix)]
fn is_unix_socket(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;
    meta.file_type().is_socket()
}

#[cfg(not(unix))]
fn is_unix_socket(_meta: &fs::Metadata) -> bool {
    false
}

fn looks_like_chromium_name(raw: &str) -> bool {
    let base = Path::new(raw.trim())
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(raw.trim())
        .to_ascii_lowercase();
    base.contains("chrom") || base.contains("headless_shell")
}

#[cfg(any(target_os = "linux", test))]
fn is_chromium_in_proc_dir(pid: u32, proc_root: &Path) -> Option<bool> {
    let proc_pid = proc_root.join(pid.to_string());
    if !proc_pid.exists() {
        return Some(false);
    }

    let mut inspected = false;
    if let Ok(comm) = fs::read_to_string(proc_pid.join("comm")) {
        inspected = true;
        if looks_like_chromium_name(&comm) {
            return Some(true);
        }
    }
    if let Ok(exe) = fs::read_link(proc_pid.join("exe")) {
        inspected = true;
        if looks_like_chromium_name(&exe.to_string_lossy()) {
            return Some(true);
        }
    }
    if let Ok(cmdline) = fs::read(proc_pid.join("cmdline")) {
        if let Some(argv0) = cmdline.split(|&b| b == 0).next() {
            if !argv0.is_empty() {
                inspected = true;
                if looks_like_chromium_name(&String::from_utf8_lossy(argv0)) {
                    return Some(true);
                }
            }
        }
    }

    if inspected {
        Some(false)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn is_live_chromium_pid(pid: u32) -> bool {
    if pid == std::process::id() || !pid_is_alive(pid) {
        return false;
    }
    is_chromium_in_proc_dir(pid, Path::new("/proc")).unwrap_or(true)
}

#[cfg(not(target_os = "linux"))]
fn is_live_chromium_pid(pid: u32) -> bool {
    if pid == std::process::id() || !pid_is_alive(pid) {
        return false;
    }
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
    {
        if out.status.success() {
            let comm = String::from_utf8_lossy(&out.stdout);
            if !comm.trim().is_empty() {
                return looks_like_chromium_name(&comm);
            }
        }
    }
    true
}

#[derive(Debug, Error)]
pub enum LockError {
    #[error("profile ownership lock held: {0}")]
    ProfileOwned(String),
    #[error("runtime singleton lock held: {0}")]
    RuntimeLocked(String),
    #[error("lock io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockMetadata {
    pub pid: u32,
    pub owner_type: String,
    pub acquired_at: String,
}

/// Exclusive advisory file lock on a browser profile directory.
pub struct ProfileOwnershipLock {
    lock_path: PathBuf,
    owner_type: String,
    file: Option<File>,
}

impl ProfileOwnershipLock {
    pub fn new(profile_dir: &Path, owner_type: impl Into<String>) -> Self {
        Self {
            lock_path: profile_dir.join(".profile_ownership.lock"),
            owner_type: owner_type.into(),
            file: None,
        }
    }

    pub fn acquire(&mut self) -> Result<(), LockError> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)?;

        if file.try_lock_exclusive().is_err() {
            let holder = fs::read_to_string(&self.lock_path).unwrap_or_default();
            return Err(LockError::ProfileOwned(format!(
                "{} is already locked ({})",
                self.lock_path.display(),
                holder.trim()
            )));
        }

        let meta = LockMetadata {
            pid: std::process::id(),
            owner_type: self.owner_type.clone(),
            acquired_at: now_utc_str(),
        };
        file.set_len(0)?;
        let json = serde_json::to_string(&meta).unwrap_or_default();
        file.write_all(json.as_bytes())?;
        file.flush()?;
        self.file = Some(file);
        Ok(())
    }

    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }

    /// Removes stale Chromium singleton links in the locked profile directory.
    ///
    /// Requires this `ProfileOwnershipLock` to be held and never removes locks
    /// owned by a live local Chromium process.
    pub fn cleanup_stale_chromium_singleton_locks(&self) -> Result<Vec<String>, LockError> {
        let host = local_hostname()?;
        self.cleanup_stale_chromium_singleton_locks_with(&host, is_live_chromium_pid)
    }

    fn cleanup_stale_chromium_singleton_locks_with<F>(
        &self,
        local_host: &str,
        is_live_chromium: F,
    ) -> Result<Vec<String>, LockError>
    where
        F: Fn(u32) -> bool,
    {
        if self.file.is_none() {
            return Err(LockError::Io(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "profile ownership lock must be held before cleaning Chromium singleton locks",
            )));
        }
        let Some(profile_dir) = self.lock_path.parent() else {
            return Ok(Vec::new());
        };
        if !profile_dir.exists() {
            return Ok(Vec::new());
        }

        let singleton_lock_path = profile_dir.join("SingletonLock");
        match fs::symlink_metadata(&singleton_lock_path) {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(meta) => {
                if !meta.file_type().is_symlink() {
                    return Err(LockError::ProfileOwned(
                        "SingletonLock is not a symlink; refusing cleanup".to_string(),
                    ));
                }
                let target = fs::read_link(&singleton_lock_path)?;
                let target_str = target.to_string_lossy();
                let Some((lock_host, pid_str)) = target_str.rsplit_once('-') else {
                    return Err(LockError::ProfileOwned(format!(
                        "SingletonLock target '{target_str}' is malformed; refusing cleanup"
                    )));
                };
                let pid: u32 = pid_str.parse().map_err(|_| {
                    LockError::ProfileOwned(format!(
                        "SingletonLock pid '{pid_str}' is invalid; refusing cleanup"
                    ))
                })?;
                if pid == 0 {
                    return Err(LockError::ProfileOwned(
                        "SingletonLock pid 0 is invalid; refusing cleanup".to_string(),
                    ));
                }
                if lock_host == local_host && is_live_chromium(pid) {
                    return Err(LockError::ProfileOwned(format!(
                        "live local Chromium process (pid {pid}) owns SingletonLock"
                    )));
                }
            }
        }

        let mut removed = Vec::new();
        for name in CHROMIUM_SINGLETON_LOCKS {
            let mut components = Path::new(name).components();
            if !matches!(components.next(), Some(Component::Normal(_)))
                || components.next().is_some()
            {
                continue;
            }
            let candidate = profile_dir.join(name);
            let meta = match fs::symlink_metadata(&candidate) {
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
                Ok(meta) => meta,
            };
            if !(meta.file_type().is_symlink() || is_unix_socket(&meta)) {
                return Err(LockError::ProfileOwned(format!(
                    "{name} is not a symlink or socket; refusing cleanup"
                )));
            }
            fs::remove_file(&candidate)?;
            removed.push(name.to_string());
        }
        Ok(removed)
    }

    /// Probes whether another process currently holds the profile lock without taking it long-term.
    pub fn is_locked(profile_dir: &Path) -> bool {
        let lock_path = profile_dir.join(".profile_ownership.lock");
        if !lock_path.exists() {
            return false;
        }
        match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => {
                if file.try_lock_exclusive().is_ok() {
                    let _ = file.unlock();
                    false
                } else {
                    true
                }
            }
            Err(_) => true,
        }
    }
}

impl Drop for ProfileOwnershipLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Process-level mutex preventing multiple runtime daemons / workers on the same host.
pub struct RuntimeSingletonLock {
    lock_path: PathBuf,
    file: Option<File>,
}

impl RuntimeSingletonLock {
    pub fn new(custom_path: Option<PathBuf>) -> Self {
        let lock_path = custom_path.unwrap_or_else(|| {
            get_project_root()
                .join("data")
                .join(".runtime_singleton.lock")
        });
        Self {
            lock_path,
            file: None,
        }
    }

    pub fn acquire(&mut self) -> Result<(), LockError> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)?;

        if file.try_lock_exclusive().is_err() {
            return Err(LockError::RuntimeLocked(format!(
                "Another runtime instance holds {}",
                self.lock_path.display()
            )));
        }

        let meta = LockMetadata {
            pid: std::process::id(),
            owner_type: "runtime_daemon".to_string(),
            acquired_at: now_utc_str(),
        };
        file.set_len(0)?;
        let _ = file.write_all(serde_json::to_string(&meta).unwrap_or_default().as_bytes());
        let _ = file.flush();
        self.file = Some(file);
        Ok(())
    }

    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }

    /// Probes whether another process currently holds the runtime singleton lock.
    pub fn is_locked(custom_path: Option<&Path>) -> bool {
        let lock_path = custom_path.map(PathBuf::from).unwrap_or_else(|| {
            get_project_root()
                .join("data")
                .join(".runtime_singleton.lock")
        });
        if !lock_path.exists() {
            return false;
        }
        match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => {
                if file.try_lock_exclusive().is_ok() {
                    let _ = file.unlock();
                    false
                } else {
                    true
                }
            }
            Err(_) => true,
        }
    }
}

impl Drop for RuntimeSingletonLock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    #[test]
    fn stale_foreign_hostname_singleton_locks_are_removed_when_locked() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();

        symlink("old-container-abc123-42", profile.join("SingletonLock")).unwrap();
        symlink("987654321", profile.join("SingletonCookie")).unwrap();
        symlink(
            "/tmp/.org.chromium.Chromium.dead/SS",
            profile.join("SingletonSocket"),
        )
        .unwrap();

        let mut lock = ProfileOwnershipLock::new(&profile, "runtime");
        lock.acquire().unwrap();

        let removed = lock.cleanup_stale_chromium_singleton_locks().unwrap();
        assert_eq!(removed, CHROMIUM_SINGLETON_LOCKS);
        for name in CHROMIUM_SINGLETON_LOCKS {
            assert!(
                fs::symlink_metadata(profile.join(name)).is_err(),
                "{name} should have been removed"
            );
        }
    }

    #[test]
    fn stale_local_dead_pid_singleton_locks_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();

        let host = local_hostname().unwrap();
        let mut child = Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        let _ = child.wait().unwrap();

        symlink(format!("{host}-{dead_pid}"), profile.join("SingletonLock")).unwrap();
        symlink("111222333", profile.join("SingletonCookie")).unwrap();
        symlink(
            "/tmp/.org.chromium.Chromium.gone/SS",
            profile.join("SingletonSocket"),
        )
        .unwrap();

        let mut lock = ProfileOwnershipLock::new(&profile, "runtime");
        lock.acquire().unwrap();

        let removed = lock.cleanup_stale_chromium_singleton_locks().unwrap();
        assert_eq!(removed, CHROMIUM_SINGLETON_LOCKS);
    }

    #[test]
    fn live_local_chromium_singleton_lock_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        let fake_chromium = bin_dir.join("chromium");
        symlink("/bin/sleep", &fake_chromium).unwrap();

        let host = local_hostname().unwrap();
        let mut child = Command::new(&fake_chromium).arg("30").spawn().unwrap();
        let live_pid = child.id();

        symlink(format!("{host}-{live_pid}"), profile.join("SingletonLock")).unwrap();
        symlink("111222333", profile.join("SingletonCookie")).unwrap();
        symlink(
            "/tmp/.org.chromium.Chromium.live/SS",
            profile.join("SingletonSocket"),
        )
        .unwrap();

        let mut lock = ProfileOwnershipLock::new(&profile, "runtime");
        lock.acquire().unwrap();

        let err = lock.cleanup_stale_chromium_singleton_locks().unwrap_err();
        let _ = child.kill();
        let _ = child.wait();

        assert!(matches!(err, LockError::ProfileOwned(_)));
        for name in CHROMIUM_SINGLETON_LOCKS {
            assert!(
                fs::symlink_metadata(profile.join(name)).is_ok(),
                "{name} must stay when a live local Chromium process owns SingletonLock"
            );
        }
    }

    #[test]
    fn live_non_chromium_pid_singleton_lock_is_treated_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();

        let host = local_hostname().unwrap();
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let non_chromium_pid = child.id();

        symlink(
            format!("{host}-{non_chromium_pid}"),
            profile.join("SingletonLock"),
        )
        .unwrap();
        symlink("111222333", profile.join("SingletonCookie")).unwrap();
        symlink(
            "/tmp/.org.chromium.Chromium.reused/SS",
            profile.join("SingletonSocket"),
        )
        .unwrap();

        let mut lock = ProfileOwnershipLock::new(&profile, "runtime");
        lock.acquire().unwrap();

        let removed = lock.cleanup_stale_chromium_singleton_locks();
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(removed.unwrap(), CHROMIUM_SINGLETON_LOCKS);
        for name in CHROMIUM_SINGLETON_LOCKS {
            assert!(
                fs::symlink_metadata(profile.join(name)).is_err(),
                "{name} should be removed when reused PID is not Chromium"
            );
        }
    }

    #[test]
    fn proc_dir_inspection_distinguishes_chromium_from_other_processes() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path().join("proc");

        let sway_dir = proc_root.join("42");
        fs::create_dir_all(&sway_dir).unwrap();
        fs::write(sway_dir.join("comm"), "sway\n").unwrap();
        symlink("/usr/bin/sway", sway_dir.join("exe")).unwrap();
        assert_eq!(is_chromium_in_proc_dir(42, &proc_root), Some(false));

        let chrom_dir = proc_root.join("43");
        fs::create_dir_all(&chrom_dir).unwrap();
        fs::write(chrom_dir.join("comm"), "chromium\n").unwrap();
        symlink("/usr/lib/chromium/chromium", chrom_dir.join("exe")).unwrap();
        assert_eq!(is_chromium_in_proc_dir(43, &proc_root), Some(true));
    }

    #[test]
    fn cleanup_refuses_without_acquired_profile_ownership_lock() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        symlink("foreign-host-1", profile.join("SingletonLock")).unwrap();

        let lock = ProfileOwnershipLock::new(&profile, "runtime");
        let err = lock.cleanup_stale_chromium_singleton_locks().unwrap_err();
        assert!(matches!(err, LockError::Io(_)));
        assert!(fs::symlink_metadata(profile.join("SingletonLock")).is_ok());
    }

    #[test]
    fn cleanup_unlinks_symlink_without_touching_external_target() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let target_file = outside.join("keep.txt");
        fs::write(&target_file, b"keep").unwrap();

        symlink("foreign-host-1", profile.join("SingletonLock")).unwrap();
        symlink(&target_file, profile.join("SingletonSocket")).unwrap();

        let mut lock = ProfileOwnershipLock::new(&profile, "runtime");
        lock.acquire().unwrap();
        let removed = lock.cleanup_stale_chromium_singleton_locks().unwrap();
        assert_eq!(removed, vec!["SingletonLock", "SingletonSocket"]);
        assert_eq!(fs::read(&target_file).unwrap(), b"keep");
    }
}
