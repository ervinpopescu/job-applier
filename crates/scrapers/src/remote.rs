use crate::models::JobPosting;
use anyhow::Result;
use reqwest::Client;
use serde_json::Value;

/// Scrapes Remotive public JSON API for remote tech roles.
pub async fn scrape_remote_jobs(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let q = url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>();
    let url = format!("https://remotive.com/api/remote-jobs?search={q}");
    let resp = http.get(&url).send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let payload: Value = resp.json().await?;
    let mut out = Vec::new();
    if let Some(jobs) = payload.get("jobs").and_then(|v| v.as_array()) {
        for j in jobs.iter().take(limit) {
            let job_url = j.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if job_url.is_empty() {
                continue;
            }
            out.push(JobPosting {
                title: j
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                company: j
                    .get("company_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown")
                    .to_string(),
                location: j
                    .get("candidate_required_location")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Remote")
                    .to_string(),
                job_url: job_url.to_string(),
                description: j
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                site: "remote".to_string(),
                is_remote: true,
            });
        }
    }
    Ok(out)
}
