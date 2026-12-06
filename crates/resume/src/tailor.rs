use crate::gemini::GeminiClient;
use crate::pdf::generate_resume_pdf;
use anyhow::Result;
use job_applier_core::sync::{ensure_no_symlink_components, safe_artifact_file};
use job_applier_core::utils::{get_project_root, sanitize_name};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailoredBundle {
    pub tailored_resume: Value,
    pub cover_letter: String,
    pub pdf_path: PathBuf,
    pub folder_path: PathBuf,
}

pub fn load_master_resume(custom_path: Option<&Path>) -> Result<Value> {
    let path = custom_path
        .map(PathBuf::from)
        .unwrap_or_else(|| get_project_root().join("data").join("master_resume.json"));
    if path.is_file() {
        let raw = fs::read_to_string(&path)?;
        return Ok(serde_json::from_str(&raw)?);
    }
    let example = get_project_root()
        .join("data")
        .join("master_resume.example.json");
    let raw = fs::read_to_string(example)?;
    Ok(serde_json::from_str(&raw)?)
}

/// Tailors a master resume JSON and cover letter for a target job via Gemini,
/// falling back gracefully to the master resume when API access is unavailable.
pub async fn tailor_and_generate(
    master_resume: &Value,
    company: &str,
    title: &str,
    job_description: &str,
    job_url: &str,
    output_dir: &Path,
) -> Result<TailoredBundle> {
    ensure_no_symlink_components(output_dir)?;
    fs::create_dir_all(output_dir)?;
    ensure_no_symlink_components(output_dir)?;

    let (tailored_resume, cover_letter) = if let Some(client) = GeminiClient::from_env() {
        let prompt = format!(
            "You are an expert technical recruiter and resume editor. Tailor the following JSON resume \
             for the role '{title}' at '{company}'. Preserve factual accuracy and all keys. \
             Return a JSON object with keys `resume` (tailored resume JSON) and `cover_letter` (concise 3-paragraph plain text).\n\n\
             JOB DESCRIPTION:\n{job_description}\n\nMASTER RESUME JSON:\n{}",
            serde_json::to_string(master_resume)?
        );
        match client.generate_text(&prompt, true).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(parsed) => {
                    let res = parsed
                        .get("resume")
                        .cloned()
                        .unwrap_or_else(|| master_resume.clone());
                    let cl = parsed
                        .get("cover_letter")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    (res, cl)
                }
                Err(e) => {
                    warn!(error = %e, "Failed parsing Gemini tailored JSON; using master resume");
                    (master_resume.clone(), String::new())
                }
            },
            Err(e) => {
                warn!(error = %e, "Gemini tailoring failed; falling back to master resume");
                (master_resume.clone(), String::new())
            }
        }
    } else {
        (master_resume.clone(), String::new())
    };

    fs::write(
        safe_artifact_file(output_dir, "tailored_resume.json")?,
        serde_json::to_string_pretty(&tailored_resume)?,
    )?;
    fs::write(safe_artifact_file(output_dir, "APPLY_HERE.txt")?, job_url)?;
    if !cover_letter.is_empty() {
        fs::write(
            safe_artifact_file(output_dir, "cover_letter.txt")?,
            &cover_letter,
        )?;
    }

    let cv_name = format!("CV_{}.pdf", sanitize_name(company));
    let pdf_path = safe_artifact_file(output_dir, &cv_name)?;
    generate_resume_pdf(&tailored_resume, &pdf_path)?;

    Ok(TailoredBundle {
        tailored_resume,
        cover_letter,
        pdf_path,
        folder_path: output_dir.to_path_buf(),
    })
}
