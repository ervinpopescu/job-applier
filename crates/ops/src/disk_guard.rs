use job_applier_core::queue::{enqueue_notification, record_event, set_runtime_pause};
use job_applier_core::utils::get_project_root;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const DEFAULT_MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
pub const DEFAULT_MIN_FREE_PERCENT: f64 = 5.0;
pub const DEFAULT_DEBUG_TTL_DAYS: u64 = 7;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskPressureStatus {
    pub is_under_pressure: bool,
    pub free_bytes: u64,
    pub free_mb: f64,
    pub total_bytes: u64,
    pub total_mb: f64,
    pub free_percent: f64,
    pub monitored_path: String,
    pub reason: Option<String>,
}

fn stat_disk(path: &Path) -> std::io::Result<(u64, u64)> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    let frsize = stat.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    #[allow(clippy::unnecessary_cast)]
    let free = (stat.f_bavail as u64).saturating_mul(frsize);
    Ok((free, total))
}

pub fn check_disk_pressure(
    paths: Option<&[PathBuf]>,
    min_free_bytes: Option<u64>,
    min_free_percent: Option<f64>,
) -> DiskPressureStatus {
    let root = get_project_root();
    let eff_min_bytes = min_free_bytes.unwrap_or_else(|| {
        env::var("MIN_DISK_FREE_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MIN_FREE_BYTES)
    });
    let eff_min_pct = min_free_percent.unwrap_or_else(|| {
        env::var("MIN_DISK_FREE_PERCENT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MIN_FREE_PERCENT)
    });

    let default_targets = vec![
        root.join("data"),
        root.join("output"),
        root.join(".browser_profile"),
    ];
    let targets = paths.unwrap_or(&default_targets);

    for target in targets {
        let mut cur = target.as_path();
        while !cur.exists() {
            match cur.parent() {
                Some(p) if p != cur => cur = p,
                _ => break,
            }
        }
        match stat_disk(cur) {
            Ok((free, total)) => {
                let pct = if total > 0 {
                    (free as f64 / total as f64) * 100.0
                } else {
                    0.0
                };
                let free_mb = (free as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0;
                let total_mb = (total as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0;
                if free < eff_min_bytes {
                    return DiskPressureStatus {
                        is_under_pressure: true,
                        free_bytes: free,
                        free_mb,
                        total_bytes: total,
                        total_mb,
                        free_percent: (pct * 100.0).round() / 100.0,
                        monitored_path: cur.display().to_string(),
                        reason: Some(format!(
                            "Free disk space ({free_mb:.1} MB) is below minimum required headroom."
                        )),
                    };
                }
                if pct < eff_min_pct {
                    return DiskPressureStatus {
                        is_under_pressure: true,
                        free_bytes: free,
                        free_mb,
                        total_bytes: total,
                        total_mb,
                        free_percent: (pct * 100.0).round() / 100.0,
                        monitored_path: cur.display().to_string(),
                        reason: Some(format!(
                            "Free disk percentage ({pct:.1}%) is below required threshold ({eff_min_pct}%)."
                        )),
                    };
                }
            }
            Err(e) => {
                return DiskPressureStatus {
                    is_under_pressure: true,
                    free_bytes: 0,
                    free_mb: 0.0,
                    total_bytes: 0,
                    total_mb: 0.0,
                    free_percent: 0.0,
                    monitored_path: cur.display().to_string(),
                    reason: Some(format!("Failed inspecting filesystem storage: {e}")),
                };
            }
        }
    }

    let (free, total) = stat_disk(&root).unwrap_or((0, 0));
    let pct = if total > 0 {
        (free as f64 / total as f64) * 100.0
    } else {
        100.0
    };
    DiskPressureStatus {
        is_under_pressure: false,
        free_bytes: free,
        free_mb: (free as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        total_bytes: total,
        total_mb: (total as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        free_percent: (pct * 100.0).round() / 100.0,
        monitored_path: root.display().to_string(),
        reason: None,
    }
}

pub fn enforce_disk_pressure_guard(
    custom_db_path: Option<&Path>,
    min_free_bytes: Option<u64>,
    min_free_percent: Option<f64>,
) -> anyhow::Result<bool> {
    let status = check_disk_pressure(None, min_free_bytes, min_free_percent);
    if !status.is_under_pressure {
        return Ok(true);
    }

    set_runtime_pause(true, custom_db_path)?;
    let details = serde_json::to_value(&status).ok();
    enqueue_notification(
        "system_failure",
        "Disk Pressure Guard Triggered",
        &format!(
            "Server storage headroom critical ({:.2} MB free). Automation paused.",
            status.free_mb
        ),
        "critical",
        "critical",
        None,
        None,
        None,
        details.as_ref(),
        custom_db_path,
    )?;
    record_event(
        None,
        None,
        "disk_pressure_guard_triggered",
        "ERROR",
        "disk_guard",
        &format!(
            "Fail-stop pause engaged: {}",
            status.reason.as_deref().unwrap_or("low disk space")
        ),
        details.as_ref(),
        custom_db_path,
    )?;
    Ok(false)
}

pub fn cleanup_expired_debug_artifacts(max_age_days: u64, base_dir: Option<&Path>) -> usize {
    let root = base_dir.map(PathBuf::from).unwrap_or_else(get_project_root);
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(max_age_days * 86_400))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let debug_files = [
        "diagnostic_dom.html",
        "submission_failed.png",
        "submission_fill_only.png",
        "diagnostics.json",
    ];
    let mut purged = 0usize;

    let traces_dir = root.join("output").join("traces");
    if let Ok(entries) = fs::read_dir(traces_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    if mtime < cutoff {
                        let ok = if meta.is_dir() {
                            fs::remove_dir_all(entry.path()).is_ok()
                        } else {
                            fs::remove_file(entry.path()).is_ok()
                        };
                        if ok {
                            purged += 1;
                        }
                    }
                }
            }
        }
    }

    for sub in ["applications", "applied"] {
        let dir = root.join("output").join(sub);
        if let Ok(folders) = fs::read_dir(dir) {
            for folder in folders.flatten() {
                if let Ok(files) = fs::read_dir(folder.path()) {
                    for f in files.flatten() {
                        let fname = f.file_name();
                        let fname_str = fname.to_string_lossy();
                        if debug_files.contains(&fname_str.as_ref()) {
                            if let Ok(meta) = f.metadata() {
                                if let Ok(mtime) = meta.modified() {
                                    if mtime < cutoff && fs::remove_file(f.path()).is_ok() {
                                        purged += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    purged
}
