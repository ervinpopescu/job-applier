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
use job_applier_core::locks::{ProfileOwnershipLock, RuntimeSingletonLock};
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

    if cfg.display_backend == "wayland" {
        let runtime_dir = PathBuf::from(
            std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp/job-applier-runtime".into()),
        );
        fs::create_dir_all(&runtime_dir)?;
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))?;
        let wayland_name = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-1".into());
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
}
