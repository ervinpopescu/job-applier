use anyhow::Result;
use clap::{Parser, Subcommand};
use job_applier_automation::assistant::run_interactive_assistant;
use job_applier_automation::auth_manager::{
    check_auth_status, launch_login_browser, sync_chrome_cookies,
};
use job_applier_automation::browser::run_worker_loop;
use job_applier_automation::runtime_daemon::{
    run_runtime_daemon, run_runtime_healthcheck, RuntimeDaemonConfig,
};
use job_applier_core::db::init_db;
use job_applier_core::sync::{export_bundle, import_bundle};
use job_applier_core::utils::get_project_root;
use job_applier_ops::backup::{apply_retention_policy, create_backup, restore_backup};
use job_applier_ops::disk_guard::{check_disk_pressure, enforce_disk_pressure_guard};
use job_applier_ops::emergency_stop::{clear_emergency_stop, emergency_stop};
use job_applier_resume::pdf::generate_resume_pdf;
use job_applier_resume::public_cv::render_public_cv;
use job_applier_resume::tailor::load_master_resume;
use job_applier_scrapers::pipeline::{run_pipeline, PipelineConfig};
use job_applier_web::routes::serve_web;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "job-applier",
    version,
    about = "Autonomous job application suite (Rust)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the Axum web dashboard and API server
    Web {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8000)]
        port: u16,
    },
    /// Run the autonomous background queue worker
    Worker {
        #[arg(long, default_value_t = 3)]
        poll_interval: u64,
        #[arg(long)]
        submit: bool,
        #[arg(long)]
        once: bool,
    },
    /// Supervise Wayland, the private RFB socket, outbound proxy, and worker loop
    RuntimeDaemon,
    /// Verify the private Wayland RFB socket handshake
    RuntimeHealthcheck {
        #[arg(long, env = "WEBSOCKIFY_PORT", default_value_t = 6080)]
        port: u16,
    },
    /// Run scraping, tailoring, and PDF generation pipeline
    Pipeline {
        #[arg(long, default_value = "Cloud Architect")]
        search_term: String,
        #[arg(long)]
        remote: bool,
        #[arg(long, default_value_t = 15)]
        results_wanted: usize,
    },
    /// Compile resume JSON into a PDF
    Resume {
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Render a public CV as static HTML and PDF
    PublicCv {
        /// Explicit path to the master resume JSON
        #[arg(long)]
        input: PathBuf,
        /// Directory to create or update index.html and cv.pdf in
        #[arg(long)]
        output_dir: PathBuf,
    },
    /// Operational backup, restore, retention, disk guard, and emergency stop
    Ops {
        #[command(subcommand)]
        action: OpsAction,
    },
    /// Platform session status, login, and Chrome cookie sync
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Portable machine-to-machine zip export & import
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
    /// Interactive terminal application assistant
    Assistant,
}

#[derive(Subcommand)]
enum OpsAction {
    Backup {
        #[arg(long)]
        output_dir: Option<PathBuf>,
        #[arg(long)]
        include_profile: bool,
        #[arg(long)]
        recipient: Option<String>,
    },
    Restore {
        archive: PathBuf,
        #[arg(long, conflicts_with = "identity_file")]
        identity: Option<String>,
        #[arg(long, conflicts_with = "identity")]
        identity_file: Option<PathBuf>,
    },
    Retention {
        #[arg(long)]
        backup_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 7)]
        daily: usize,
        #[arg(long, default_value_t = 4)]
        weekly: usize,
    },
    DiskGuard {
        #[arg(long)]
        enforce: bool,
    },
    EmergencyStop {
        #[arg(long, default_value = "Operator emergency stop engaged")]
        reason: String,
    },
    Unstop {
        #[arg(long, default_value = "Operator cleared emergency stop")]
        reason: String,
    },
}

#[derive(Subcommand)]
enum AuthAction {
    Status,
    Login {
        #[arg(default_value = "linkedin")]
        platform: String,
    },
    SyncChrome,
}

#[derive(Subcommand)]
enum SyncAction {
    Export {
        #[arg(long, default_value = "job_applier_backup.zip")]
        output: PathBuf,
    },
    Import {
        #[arg(long, default_value = "job_applier_backup.zip")]
        input: PathBuf,
    },
}

fn resolve_restore_identity(
    identity: Option<String>,
    identity_file: Option<PathBuf>,
) -> Result<Option<String>> {
    if let Some(value) = identity
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        return Ok(Some(value));
    }
    identity_file
        .map(fs::read_to_string)
        .transpose()
        .map(|identity| identity.map(|value| value.trim().to_owned()))
        .map_err(Into::into)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if !matches!(cli.command, Commands::PublicCv { .. }) {
        let _ = dotenvy::dotenv();
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .init();
    }

    match cli.command {
        Commands::PublicCv { input, output_dir } => {
            render_public_cv(&input, &output_dir)?;
            println!("Generated public CV index.html and cv.pdf");
        }
        Commands::Web { host, port } => serve_web(&host, port, None).await?,
        Commands::Worker {
            poll_interval,
            submit,
            once,
        } => run_worker_loop(Duration::from_secs(poll_interval), submit, once, None, None).await?,
        Commands::RuntimeDaemon => run_runtime_daemon(RuntimeDaemonConfig::default(), None).await?,
        Commands::RuntimeHealthcheck { port } => run_runtime_healthcheck(port).await?,
        Commands::Pipeline {
            search_term,
            remote,
            results_wanted,
        } => {
            let cfg = PipelineConfig {
                search_term,
                remote_only: remote,
                results_wanted,
                ..Default::default()
            };
            let summary = run_pipeline(&cfg, None).await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Commands::Resume { input, output } => {
            let data = load_master_resume(input.as_deref())?;
            let out =
                output.unwrap_or_else(|| get_project_root().join("output").join("resume.pdf"));
            generate_resume_pdf(&data, &out)?;
            println!("Generated PDF: {}", out.display());
        }
        Commands::Ops { action } => match action {
            OpsAction::Backup {
                output_dir,
                include_profile,
                recipient,
            } => {
                let dir = output_dir.unwrap_or_else(|| get_project_root().join("backups"));
                let path = create_backup(&dir, include_profile, recipient.as_deref(), None, None)?;
                println!("Backup created: {}", path.display());
            }
            OpsAction::Restore {
                archive,
                identity,
                identity_file,
            } => {
                let identity = resolve_restore_identity(identity, identity_file)?;
                let manifest = restore_backup(&archive, identity.as_deref(), None, None)?;
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            }
            OpsAction::Retention {
                backup_dir,
                daily,
                weekly,
            } => {
                let dir = backup_dir.unwrap_or_else(|| get_project_root().join("backups"));
                let deleted = apply_retention_policy(&dir, daily, weekly)?;
                println!("Deleted {} expired backup(s).", deleted.len());
            }
            OpsAction::DiskGuard { enforce } => {
                if enforce {
                    let ok = enforce_disk_pressure_guard(None, None, None)?;
                    println!("disk_guard_ok={ok}");
                    if !ok {
                        std::process::exit(1);
                    }
                } else {
                    let status = check_disk_pressure(None, None, None);
                    println!("{}", serde_json::to_string_pretty(&status)?);
                }
            }
            OpsAction::EmergencyStop { reason } => {
                let res = emergency_stop(&reason, None, None)?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            }
            OpsAction::Unstop { reason } => {
                let res = clear_emergency_stop(&reason, None, None)?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            }
        },
        Commands::Auth { action } => match action {
            AuthAction::Status => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&check_auth_status(None))?
                );
            }
            AuthAction::Login { platform } => launch_login_browser(&platform, None)?,
            AuthAction::SyncChrome => println!("{}", sync_chrome_cookies(None)?),
        },
        Commands::Sync { action } => match action {
            SyncAction::Export { output } => {
                let manifest = export_bundle(&output, None, None)?;
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            }
            SyncAction::Import { input } => {
                init_db(None)?;
                let count = import_bundle(&input, None, None)?;
                println!("Imported {count} applications.");
            }
        },
        Commands::Assistant => run_interactive_assistant(None)?,
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_reads_age_identity_from_file_without_putting_secret_in_arguments() {
        let path = std::env::temp_dir().join(format!(
            "job-applier-age-identity-{}.txt",
            std::process::id()
        ));
        fs::write(&path, "AGE-SECRET-KEY-1TEST\n").unwrap();

        assert_eq!(
            resolve_restore_identity(None, Some(path.clone()))
                .unwrap()
                .as_deref(),
            Some("AGE-SECRET-KEY-1TEST")
        );
        assert_eq!(
            resolve_restore_identity(Some(String::new()), Some(path.clone()))
                .unwrap()
                .as_deref(),
            Some("AGE-SECRET-KEY-1TEST")
        );
        let conflict = Cli::try_parse_from([
            "job-applier",
            "ops",
            "restore",
            "backup.zip.age",
            "--identity",
            "",
            "--identity-file",
            path.to_str().unwrap(),
        ]);
        assert!(conflict.is_err());
        fs::remove_file(path).unwrap();
    }
}
