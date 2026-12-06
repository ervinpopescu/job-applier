use crate::autofill_script::generate_autofill_script;
use anyhow::Result;
use job_applier_core::db::{list_applications, load_candidate_profile, update_application_status};
use job_applier_core::queue::enqueue_job;
use job_applier_core::sync::safe_artifact_folder;
use job_applier_core::tracker::sync_tracker_csv;
use job_applier_core::utils::{get_project_root, parse_app_folder_info_with_cv};
use std::io::{self, Write};
use std::path::Path;

/// Interactive terminal application assistant (parity with `apply_assistant.py`).
pub fn run_interactive_assistant(custom_db_path: Option<&Path>) -> Result<()> {
    let apps = list_applications(Some("pending"), custom_db_path)?;
    if apps.is_empty() {
        println!("No pending applications in queue.");
        return Ok(());
    }

    let profile = load_candidate_profile(None);
    println!("Pending applications ({}):", apps.len());
    for (idx, app) in apps.iter().enumerate() {
        println!(
            "  [{:>2}] {} - {} ({}) [{}]",
            idx + 1,
            app.company,
            app.title,
            app.platform,
            app.id
        );
    }

    print!("\nSelect application number (or 'q' to quit): ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("q") || trimmed.is_empty() {
        return Ok(());
    }
    let idx: usize = trimmed.parse::<usize>().unwrap_or(0);
    if idx == 0 || idx > apps.len() {
        println!("Invalid selection.");
        return Ok(());
    }
    let app = &apps[idx - 1];
    let folder = safe_artifact_folder(
        &get_project_root().join("output").join("applications"),
        &app.folder_name,
    )?;
    let info = parse_app_folder_info_with_cv(&folder, &app.cv_filename);

    println!("\nSelected: {} - {}", app.company, app.title);
    println!("URL: {}", app.job_url);
    println!("CV:  {}", info.cv_path);
    println!("\nActions: [e] Enqueue auto-apply  [m] Mark done  [s] Print autofill JS  [q] Quit");
    print!("> ");
    io::stdout().flush()?;

    let mut action = String::new();
    io::stdin().read_line(&mut action)?;
    match action.trim().to_lowercase().as_str() {
        "e" => {
            let jid = enqueue_job(&app.id, &app.platform.to_lowercase(), 1, custom_db_path)?;
            println!("Enqueued automation job {jid}");
        }
        "m" => {
            update_application_status(
                &app.id,
                "applied",
                Some("manual"),
                None,
                None,
                custom_db_path,
            )?;
            let _ = sync_tracker_csv(custom_db_path, None);
            println!("Marked {} as applied.", app.id);
        }
        "s" => {
            println!(
                "{}",
                generate_autofill_script(&profile, &info.cover_letter_text)
            );
        }
        _ => {}
    }
    Ok(())
}
