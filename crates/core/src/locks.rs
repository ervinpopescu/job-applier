use crate::utils::{get_project_root, now_utc_str};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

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
