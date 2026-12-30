use crate::auth_manager::get_default_profile_dir;
use crate::browser::run_worker_loop;
use crate::control_socket::{
    bind_control_socket, configured_control_socket_path, serve_control_socket, CONTROL_IO_TIMEOUT,
};
use crate::network_security::{
    bind_outbound_security_proxy, configured_proxy_port, ensure_proxy_listening,
    serve_outbound_security_proxy,
};
use anyhow::{bail, Context, Result};
use job_applier_core::locks::{
    open_lock_file_nofollow, ProfileOwnershipLock, RuntimeSingletonLock,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tracing::{info, warn};

pub struct RuntimeDaemonConfig {
    pub display_backend: String,
    pub rfb_socket: PathBuf,
    pub control_socket: PathBuf,
    pub proxy_port: u16,
    pub poll_interval: Duration,
}

impl Default for RuntimeDaemonConfig {
    fn default() -> Self {
        Self {
            display_backend: std::env::var("JOB_APPLIER_DISPLAY_BACKEND")
                .unwrap_or_else(|_| "wayland".into()),
            rfb_socket: PathBuf::from(
                std::env::var("RUNTIME_RFB_SOCKET")
                    .unwrap_or_else(|_| "/run/job-applier-viewer/rfb.sock".into()),
            ),
            control_socket: configured_control_socket_path(),
            proxy_port: configured_proxy_port(),
            poll_interval: Duration::from_secs(3),
        }
    }
}

fn validate_display_backend(backend: &str) -> Result<()> {
    match backend {
        "wayland" => Ok(()),
        "x11" => bail!("X11 display backend is disabled until websockify is private to the authenticated viewer relay"),
        _ => bail!("Unsupported display backend: {backend}"),
    }
}

fn same_file_identity(path: &Path, expected: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type() == expected.file_type()
            && meta.dev() == expected.dev()
            && meta.ino() == expected.ino()
    })
}

/// Opens (or creates) a verified regular Wayland `.lock` file with `O_NOFOLLOW`,
/// acquires a non-blocking exclusive lock, and confirms the path still resolves
/// to the locked file descriptor's inode.
fn acquire_wayland_lock(lock_path: &Path) -> Result<(fs::File, fs::Metadata, bool)> {
    use std::fs::TryLockError;
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt as _;

    for _ in 0..8 {
        let (file, created) = match open_lock_file_nofollow(lock_path) {
            Ok(opened) => opened,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                if fs::symlink_metadata(lock_path).is_ok_and(|m| m.file_type().is_symlink()) {
                    bail!(
                        "refusing to follow or remove symlink at Wayland lock path {}",
                        lock_path.display()
                    );
                }
                return Err(err)
                    .with_context(|| format!("opening Wayland lock {}", lock_path.display()));
            }
        };
        let fd_meta = file
            .metadata()
            .with_context(|| format!("inspecting opened Wayland lock {}", lock_path.display()))?;
        if !fd_meta.file_type().is_file() {
            bail!(
                "refusing to use or remove non-regular file at Wayland lock path {}",
                lock_path.display()
            );
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => bail!(
                "Wayland lock {} is currently held by another process",
                lock_path.display()
            ),
            Err(TryLockError::Error(err)) => {
                return Err(err)
                    .with_context(|| format!("probing Wayland lock {}", lock_path.display()));
            }
        }
        match fs::symlink_metadata(lock_path) {
            Ok(path_meta)
                if path_meta.file_type().is_file()
                    && path_meta.dev() == fd_meta.dev()
                    && path_meta.ino() == fd_meta.ino() =>
            {
                return Ok((file, fd_meta, created));
            }
            Ok(path_meta) if path_meta.file_type().is_symlink() => bail!(
                "refusing to follow or remove symlink at Wayland lock path {}",
                lock_path.display()
            ),
            Ok(path_meta) if !path_meta.file_type().is_file() => bail!(
                "refusing to use or remove non-regular file at Wayland lock path {}",
                lock_path.display()
            ),
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("verifying Wayland lock {}", lock_path.display()));
            }
        }
    }
    bail!(
        "Wayland lock {} changed concurrently; refusing cleanup",
        lock_path.display()
    );
}

/// Removes a stale target Wayland socket (and its companion `.lock` file) left
/// behind in `XDG_RUNTIME_DIR` from a prior run. Never touches sibling sockets
/// (such as `wayland-0`), symlinks, non-regular locks, non-sockets, any socket
/// with a live listener, or a `.lock` file whose exclusive lock is held.
fn cleanup_stale_wayland_sockets(runtime_dir: &Path, wayland_name: &str) -> Result<Vec<PathBuf>> {
    cleanup_stale_wayland_sockets_with_hook(runtime_dir, wayland_name, || {})
}

fn cleanup_stale_wayland_sockets_with_hook(
    runtime_dir: &Path,
    wayland_name: &str,
    before_unlink: impl FnOnce(),
) -> Result<Vec<PathBuf>> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    use std::os::unix::net::UnixStream;

    if wayland_name.is_empty()
        || wayland_name == "."
        || wayland_name == ".."
        || wayland_name.contains('/')
        || wayland_name.contains('\\')
    {
        bail!("invalid WAYLAND_DISPLAY socket name: {wayland_name:?}");
    }

    let socket_path = runtime_dir.join(wayland_name);
    let lock_path = runtime_dir.join(format!("{wayland_name}.lock"));
    let socket_missing = matches!(
        fs::symlink_metadata(&socket_path),
        Err(ref err) if err.kind() == ErrorKind::NotFound
    );
    let lock_missing = matches!(
        fs::symlink_metadata(&lock_path),
        Err(ref err) if err.kind() == ErrorKind::NotFound
    );
    if socket_missing && lock_missing {
        return Ok(Vec::new());
    }

    // Create/open and hold the companion `.lock` file exclusively before
    // probing so a starting compositor cannot lock and bind before unlink.
    let (lock_file, lock_meta, created_lock) = acquire_wayland_lock(&lock_path)?;

    let mut removed = Vec::new();
    let probe_result = (|| -> Result<()> {
        match fs::symlink_metadata(&socket_path) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| {
                format!(
                    "inspecting existing Wayland socket {}",
                    socket_path.display()
                )
            }),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing to follow or remove symlink at Wayland socket path {}",
                        socket_path.display()
                    );
                }
                if !meta.file_type().is_socket() {
                    bail!(
                        "refusing to remove non-socket file at Wayland socket path {}",
                        socket_path.display()
                    );
                }
                match UnixStream::connect(&socket_path) {
                    Ok(_) => bail!(
                        "Wayland socket {} already has a live listener",
                        socket_path.display()
                    ),
                    Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
                        before_unlink();
                        if !same_file_identity(&lock_path, &lock_meta) {
                            bail!(
                                "Wayland lock {} changed before socket removal; refusing to unlink",
                                lock_path.display()
                            );
                        }
                        match fs::symlink_metadata(&socket_path) {
                            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                            Ok(cur)
                                if cur.file_type().is_socket()
                                    && cur.dev() == meta.dev()
                                    && cur.ino() == meta.ino() => {}
                            Ok(_) => bail!(
                                "Wayland socket {} changed before removal; refusing to unlink",
                                socket_path.display()
                            ),
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!(
                                        "rechecking Wayland socket {}",
                                        socket_path.display()
                                    )
                                });
                            }
                        }
                        match fs::remove_file(&socket_path) {
                            Ok(()) => removed.push(socket_path.clone()),
                            Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => {}
                            Err(rm_err) => {
                                return Err(rm_err).with_context(|| {
                                    format!(
                                        "removing stale Wayland socket {}",
                                        socket_path.display()
                                    )
                                });
                            }
                        }
                        Ok(())
                    }
                    Err(err) => Err(err).with_context(|| {
                        format!(
                            "probing existing Wayland socket {}; refusing to remove socket on non-refused error",
                            socket_path.display()
                        )
                    }),
                }
            }
        }
    })();

    if let Err(err) = probe_result {
        if created_lock && same_file_identity(&lock_path, &lock_meta) {
            let _ = fs::remove_file(&lock_path);
        }
        drop(lock_file);
        return Err(err);
    }

    if same_file_identity(&lock_path, &lock_meta) {
        match fs::remove_file(&lock_path) {
            Ok(()) => {
                if !created_lock {
                    removed.push(lock_path);
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("removing stale Wayland lock {}", lock_path.display())
                });
            }
        }
    }
    drop(lock_file);
    Ok(removed)
}

/// Supervises the private Wayland display, SSRF outbound proxy, and worker loop.
pub async fn run_runtime_daemon(
    cfg: RuntimeDaemonConfig,
    custom_db_path: Option<&Path>,
) -> Result<()> {
    validate_display_backend(&cfg.display_backend)?;
    let mut singleton = RuntimeSingletonLock::new(None);
    singleton.acquire()?;

    let profile_dir = get_default_profile_dir();
    let mut profile_lock = ProfileOwnershipLock::new(&profile_dir, "runtime");
    profile_lock.acquire()?;
    match profile_lock.cleanup_stale_chromium_singleton_locks() {
        Ok(removed_locks) if !removed_locks.is_empty() => {
            warn!(profile_dir = %profile_dir.display(), removed = ?removed_locks, "Removed stale Chromium singleton lock files on startup");
        }
        Ok(_) => {}
        Err(error) => {
            warn!(profile_dir = %profile_dir.display(), error = %error, "Skipped Chromium singleton lock cleanup on startup");
        }
    }

    let mut children: Vec<Child> = Vec::new();

    let proxy_listener = bind_outbound_security_proxy(cfg.proxy_port)
        .await
        .context("starting required outbound security proxy")?;
    let mut proxy_task = tokio::spawn(serve_outbound_security_proxy(proxy_listener));
    if let Err(error) = ensure_proxy_listening(cfg.proxy_port).await {
        proxy_task.abort();
        return Err(error).context("required outbound security proxy is not accepting connections");
    }

    let mut wayland_cleanup_target: Option<(PathBuf, String)> = None;
    if cfg.display_backend == "wayland" {
        let runtime_dir = PathBuf::from(
            std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp/job-applier-runtime".into()),
        );
        fs::create_dir_all(&runtime_dir)?;
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))?;
        let wayland_name = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-1".into());
        let removed_wayland = cleanup_stale_wayland_sockets(&runtime_dir, &wayland_name)?;
        if !removed_wayland.is_empty() {
            warn!(
                runtime_dir = %runtime_dir.display(),
                removed = ?removed_wayland,
                "Removed stale Wayland sockets on startup"
            );
        }
        wayland_cleanup_target = Some((runtime_dir.clone(), wayland_name.clone()));
        let sway_config = runtime_dir.join("sway.conf");
        fs::write(
            &sway_config,
            "xwayland disable\noutput * resolution 1920x1080\n",
        )?;
        let viewer_dir = cfg
            .rfb_socket
            .parent()
            .context("RFB socket path has no parent")?;
        fs::create_dir_all(viewer_dir)?;
        fs::set_permissions(viewer_dir, fs::Permissions::from_mode(0o700))?;
        let sway = Command::new("sway")
            .args([
                "-c",
                sway_config.to_str().context("invalid sway config path")?,
            ])
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("WAYLAND_DISPLAY", &wayland_name)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_NO_HARDWARE_CURSORS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting headless Sway compositor")?;
        children.push(sway);
        std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
        std::env::set_var("WAYLAND_DISPLAY", &wayland_name);
        let wayland_socket = runtime_dir.join(&wayland_name);
        for _ in 0..100 {
            if let Ok(Some(status)) = children[0].try_wait() {
                anyhow::bail!(
                    "Sway compositor exited before Wayland socket became ready: {status}"
                );
            }
            if wayland_socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !wayland_socket.exists() {
            anyhow::bail!("Sway Wayland socket did not become ready");
        }
        let _ = fs::remove_file(&cfg.rfb_socket);
        let wayvnc = Command::new("wayvnc")
            .arg("-u")
            .arg(&cfg.rfb_socket)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("WAYLAND_DISPLAY", &wayland_name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting wayvnc Unix RFB socket")?;
        children.push(wayvnc);
        for _ in 0..100 {
            if cfg.rfb_socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !cfg.rfb_socket.exists() {
            anyhow::bail!("wayvnc RFB socket did not become ready");
        }
        fs::set_permissions(&cfg.rfb_socket, fs::Permissions::from_mode(0o660))?;
        info!(socket = %cfg.rfb_socket.display(), "Headless Wayland display and private RFB socket ready");
    }
    // Start the private runtime control socket for cookie logout.
    let db_owned = custom_db_path.map(PathBuf::from);
    let control_listener = bind_control_socket(&cfg.control_socket)
        .context("binding private runtime control socket")?;
    let control_task = tokio::spawn(serve_control_socket(
        control_listener,
        profile_dir.clone(),
        db_owned.clone(),
        true,
        CONTROL_IO_TIMEOUT,
    ));
    info!(socket = %cfg.control_socket.display(), "Private runtime control socket ready");

    // Run the worker only while the required egress proxy remains alive.
    let proxy_failure = tokio::select! {
        res = run_worker_loop(cfg.poll_interval, false, false, db_owned.as_deref(), Some(&profile_lock)) => {
            if let Err(e) = res {
                warn!(error = %format!("{e:#}"), "Worker loop exited with error");
            }
            None
        }
        result = &mut proxy_task => {
            Some(match result {
                Ok(Ok(())) => anyhow::anyhow!("outbound security proxy exited unexpectedly"),
                Ok(Err(e)) => e.context("outbound security proxy stopped"),
                Err(e) => e.into(),
            })
        }
        _ = tokio::signal::ctrl_c() => {
            info!("Shutdown signal received; stopping runtime daemon");
            None
        }
    };
    control_task.abort();
    proxy_task.abort();

    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
    if cfg.display_backend == "wayland" {
        let _ = fs::remove_file(&cfg.rfb_socket);
        if let Some((runtime_dir, wayland_name)) = wayland_cleanup_target {
            let _ = cleanup_stale_wayland_sockets(&runtime_dir, &wayland_name);
        }
    }
    let _ = fs::remove_file(&cfg.control_socket);
    profile_lock.release();
    singleton.release();
    if let Some(error) = proxy_failure {
        return Err(error);
    }
    Ok(())
}

/// Fail-closed runtime healthcheck for the private Wayland viewer socket.
pub async fn run_runtime_healthcheck(_websockify_port: u16) -> Result<()> {
    let backend = std::env::var("JOB_APPLIER_DISPLAY_BACKEND").unwrap_or_else(|_| "wayland".into());
    validate_display_backend(&backend)?;
    let path = std::env::var("RUNTIME_RFB_SOCKET")
        .unwrap_or_else(|_| "/run/job-applier-viewer/rfb.sock".into());
    check_wayland_viewer_socket_at(Path::new(&path)).await
}

async fn check_wayland_viewer_socket_at(path: &Path) -> Result<()> {
    use tokio::net::UnixStream;

    let mut socket = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(path))
        .await
        .context("Wayland RFB socket connect timeout")??;
    tokio::time::timeout(
        Duration::from_secs(3),
        check_wayland_rfb_handshake(&mut socket),
    )
    .await
    .context("Wayland RFB handshake timeout")??;
    Ok(())
}

async fn check_wayland_rfb_handshake<S>(socket: &mut S) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut greeting = [0; 12];
    socket.read_exact(&mut greeting).await?;
    anyhow::ensure!(
        greeting == *b"RFB 003.008\n",
        "unsupported wayvnc RFB greeting"
    );
    socket.write_all(&greeting).await?;
    let mut security = [0; 2];
    socket.read_exact(&mut security).await?;
    anyhow::ensure!(
        security == [1, 1],
        "wayvnc does not offer exactly RFB None security"
    );
    socket.write_all(&[1]).await?;
    let mut result = [0; 4];
    socket.read_exact(&mut result).await?;
    anyhow::ensure!(result == [0; 4], "wayvnc RFB security negotiation failed");
    socket.write_all(&[1]).await?;
    let mut server_init = [0; 24];
    socket.read_exact(&mut server_init).await?;
    let width = u16::from_be_bytes([server_init[0], server_init[1]]);
    let height = u16::from_be_bytes([server_init[2], server_init[3]]);
    anyhow::ensure!(
        (width, height) == (1920, 1080),
        "wayvnc display size mismatch"
    );
    let name_length = u32::from_be_bytes(server_init[20..24].try_into()?);
    anyhow::ensure!(name_length <= 4096, "invalid RFB desktop name length");
    let mut name = vec![0; name_length as usize];
    socket.read_exact(&mut name).await?;
    Ok(())
}

#[cfg(test)]
mod runtime_daemon_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn x11_display_selection_fails_startup_with_clear_error() {
        let config = RuntimeDaemonConfig {
            display_backend: "x11".into(),
            ..RuntimeDaemonConfig::default()
        };
        let error = run_runtime_daemon(config, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("X11 display backend is disabled"));
        assert!(error.contains("private to the authenticated viewer relay"));
        assert!(validate_display_backend("wayland").is_ok());
    }

    async fn fake_wayland_socket() -> (PathBuf, UnixListener) {
        let path = std::env::temp_dir().join(format!("wayland-rfb-{}.sock", uuid::Uuid::new_v4()));
        let listener = UnixListener::bind(&path).unwrap();
        (path, listener)
    }

    async fn complete_fake_rfb_handshake(mut stream: tokio::net::UnixStream) {
        let mut greeting = [0; 12];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"RFB 003.008\n");
        stream.write_all(&[1, 1]).await.unwrap();
        let mut selection = [0];
        stream.read_exact(&mut selection).await.unwrap();
        assert_eq!(selection, [1]);
        stream.write_all(&[0; 4]).await.unwrap();
        let mut shared = [0];
        stream.read_exact(&mut shared).await.unwrap();
        assert_eq!(shared, [1]);
        let mut server_init = [0; 24];
        server_init[..2].copy_from_slice(&1920_u16.to_be_bytes());
        server_init[2..4].copy_from_slice(&1080_u16.to_be_bytes());
        stream.write_all(&server_init).await.unwrap();
    }

    #[tokio::test]
    async fn wayland_healthcheck_completes_the_shared_socket_rfb_handshake() {
        let (path, listener) = fake_wayland_socket().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"RFB 003.008\n").await.unwrap();
            complete_fake_rfb_handshake(stream).await;
        });
        assert!(check_wayland_viewer_socket_at(&path).await.is_ok());
        server.await.unwrap();
        fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn wayland_healthcheck_fails_closed_for_invalid_greeting_and_security() {
        let (path, listener) = fake_wayland_socket().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"RFB 003.007\n").await.unwrap();
        });
        assert!(check_wayland_viewer_socket_at(&path).await.is_err());
        server.await.unwrap();
        fs::remove_file(&path).unwrap();

        let (path, listener) = fake_wayland_socket().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"RFB 003.008\n").await.unwrap();
            let mut greeting = [0; 12];
            stream.read_exact(&mut greeting).await.unwrap();
            stream.write_all(&[1, 2]).await.unwrap();
        });
        assert!(check_wayland_viewer_socket_at(&path).await.is_err());
        server.await.unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cleanup_stale_wayland_sockets_removes_target_stale_socket_and_preserves_live_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let sock0 = dir.path().join("wayland-0");
        let sock1 = dir.path().join("wayland-1");
        let lock1 = dir.path().join("wayland-1.lock");
        let config = dir.path().join("sway.conf");

        // Live listener on wayland-0 in the same runtime directory.
        let _live0 = std::os::unix::net::UnixListener::bind(&sock0).unwrap();
        // Stale socket on wayland-1 (listener dropped).
        {
            let _stale1 = std::os::unix::net::UnixListener::bind(&sock1).unwrap();
        }
        fs::write(&lock1, "").unwrap();
        fs::write(&config, "xwayland disable\n").unwrap();

        let removed = cleanup_stale_wayland_sockets(dir.path(), "wayland-1").unwrap();
        assert_eq!(removed.len(), 2);
        assert!(!sock1.exists());
        assert!(!lock1.exists());
        assert!(sock0.exists(), "live wayland-0 socket must remain");
        assert!(
            std::os::unix::net::UnixStream::connect(&sock0).is_ok(),
            "live wayland-0 socket must remain connectable"
        );
        assert!(config.is_file());

        // Live listener on the target socket itself must fail closed and stay intact.
        let _live1 = std::os::unix::net::UnixListener::bind(&sock1).unwrap();
        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-1").is_err());
        assert!(std::os::unix::net::UnixStream::connect(&sock1).is_ok());
    }

    #[test]
    fn cleanup_stale_wayland_sockets_preserves_exclusively_locked_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let sock2 = dir.path().join("wayland-2");
        let lock2 = dir.path().join("wayland-2.lock");

        // Starting compositor holds an exclusive flock before binding its socket.
        let lock_holder = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock2)
            .unwrap();
        lock_holder.try_lock().unwrap();

        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-2").is_err());
        assert!(
            lock2.is_file(),
            "held Wayland lock file must not be removed"
        );

        // Even if a stale socket is also present, a held lock must protect both.
        {
            let _stale2 = std::os::unix::net::UnixListener::bind(&sock2).unwrap();
        }
        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-2").is_err());
        assert!(lock2.is_file());
        assert!(sock2.exists());

        // Releasing the lock allows cleanup to remove both stale files.
        drop(lock_holder);
        let removed = cleanup_stale_wayland_sockets(dir.path(), "wayland-2").unwrap();
        assert_eq!(removed.len(), 2);
        assert!(!lock2.exists());
        assert!(!sock2.exists());
    }

    #[test]
    fn cleanup_stale_wayland_sockets_rejects_symlink_and_non_regular_locks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.lock");
        fs::write(&target, "keep").unwrap();

        // Live symlink at .lock must fail closed without touching symlink, target, or socket.
        let sock3 = dir.path().join("wayland-3");
        let lock3 = dir.path().join("wayland-3.lock");
        drop(std::os::unix::net::UnixListener::bind(&sock3).unwrap());
        std::os::unix::fs::symlink(&target, &lock3).unwrap();
        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-3").is_err());
        assert!(fs::symlink_metadata(&lock3)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        assert!(sock3.exists());

        // Dangling symlink at .lock must not create its target or remove the socket.
        let dangling_target = dir.path().join("missing-target.lock");
        let sock4 = dir.path().join("wayland-4");
        let lock4 = dir.path().join("wayland-4.lock");
        drop(std::os::unix::net::UnixListener::bind(&sock4).unwrap());
        std::os::unix::fs::symlink(&dangling_target, &lock4).unwrap();
        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-4").is_err());
        assert!(!dangling_target.exists());
        assert!(fs::symlink_metadata(&lock4)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(sock4.exists());

        // Non-regular file (directory) at .lock must fail closed and keep the socket.
        let sock5 = dir.path().join("wayland-5");
        let lock5 = dir.path().join("wayland-5.lock");
        drop(std::os::unix::net::UnixListener::bind(&sock5).unwrap());
        fs::create_dir(&lock5).unwrap();
        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-5").is_err());
        assert!(lock5.is_dir());
        assert!(sock5.exists());
    }

    #[test]
    fn cleanup_stale_wayland_sockets_locks_missing_lock_and_guards_replacement() {
        let dir = tempfile::tempdir().unwrap();

        // Missing .lock is created and held exclusively across probe and unlink.
        let sock6 = dir.path().join("wayland-6");
        let lock6 = dir.path().join("wayland-6.lock");
        drop(std::os::unix::net::UnixListener::bind(&sock6).unwrap());
        let mut saw_lock_held = false;
        let removed = cleanup_stale_wayland_sockets_with_hook(dir.path(), "wayland-6", || {
            assert!(fs::symlink_metadata(&lock6).unwrap().file_type().is_file());
            let probe = fs::File::open(&lock6).unwrap();
            assert!(matches!(
                probe.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            saw_lock_held = true;
        })
        .unwrap();
        assert!(saw_lock_held);
        assert_eq!(removed, vec![sock6.clone()]);
        assert!(!sock6.exists());
        assert!(!lock6.exists());

        // If the lock and socket are replaced before unlink, refuse and keep both.
        let sock7 = dir.path().join("wayland-7");
        let lock7 = dir.path().join("wayland-7.lock");
        drop(std::os::unix::net::UnixListener::bind(&sock7).unwrap());
        let mut replacement: Option<(fs::File, std::os::unix::net::UnixListener)> = None;
        let res = cleanup_stale_wayland_sockets_with_hook(dir.path(), "wayland-7", || {
            fs::remove_file(&lock7).unwrap();
            let new_lock = fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&lock7)
                .unwrap();
            new_lock.try_lock().unwrap();
            fs::remove_file(&sock7).unwrap();
            let live = std::os::unix::net::UnixListener::bind(&sock7).unwrap();
            replacement = Some((new_lock, live));
        });
        assert!(res.is_err());
        assert!(lock7.is_file());
        assert!(std::os::unix::net::UnixStream::connect(&sock7).is_ok());
        drop(replacement);

        // Live socket with initially missing .lock leaves no stray lock file behind.
        let sock8 = dir.path().join("wayland-8");
        let lock8 = dir.path().join("wayland-8.lock");
        let _live8 = std::os::unix::net::UnixListener::bind(&sock8).unwrap();
        assert!(cleanup_stale_wayland_sockets(dir.path(), "wayland-8").is_err());
        assert!(std::os::unix::net::UnixStream::connect(&sock8).is_ok());
        assert!(!lock8.exists());
    }
}
