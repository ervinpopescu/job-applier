use crate::models::JobPosting;
use anyhow::Result;
use job_applier_core::config::get_ats_companies_config;
use reqwest::Client;
use serde_json::Value;
use tracing::warn;

/// Scrapes Greenhouse public job board REST APIs for configured companies.
pub async fn scrape_greenhouse(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let companies: Vec<String> = get_ats_companies_config()
        .get("greenhouse")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let kw = search_term.to_lowercase();
    let mut results = Vec::new();

    for company in companies {
        if results.len() >= limit {
            break;
        }
        let url = format!("https://boards-api.greenhouse.io/v1/boards/{company}/jobs?content=true");
        let resp = match http.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(_) | Err(_) => continue,
        };
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                warn!(company, error = %e, "Greenhouse JSON parse failed");
                continue;
            }
        };
        if let Some(jobs) = payload.get("jobs").and_then(|v| v.as_array()) {
            for job in jobs {
                if results.len() >= limit {
                    break;
                }
                let title = job.get("title").and_then(|v| v.as_str()).unwrap_or("");
                if !kw.is_empty() && !title.to_lowercase().contains(&kw) {
                    continue;
                }
                let location = job
                    .pointer("/location/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let job_url = job
                    .get("absolute_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let description = job
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if job_url.is_empty() {
                    continue;
                }
                let is_remote = location.to_lowercase().contains("remote");
                results.push(JobPosting {
                    title: title.to_string(),
                    company: company.clone(),
                    location,
                    job_url,
                    description,
                    site: "greenhouse".to_string(),
                    is_remote,
                });
            }
        }
    }
    Ok(results)
}

/// Scrapes Lever public postings REST APIs for configured companies.
pub async fn scrape_lever(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let companies: Vec<String> = get_ats_companies_config()
        .get("lever")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let kw = search_term.to_lowercase();
    let mut results = Vec::new();

    for company in companies {
        if results.len() >= limit {
            break;
        }
        let url = format!("https://api.lever.co/v0/postings/{company}?mode=json");
        let resp = match http.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(_) | Err(_) => continue,
        };
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Some(jobs) = payload.as_array() {
            for job in jobs {
                if results.len() >= limit {
                    break;
                }
                let title = job.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if !kw.is_empty() && !title.to_lowercase().contains(&kw) {
                    continue;
                }
                let location = job
                    .pointer("/categories/location")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let job_url = job
                    .get("hostedUrl")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let description = job
                    .get("descriptionPlain")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if job_url.is_empty() {
                    continue;
                }
                let is_remote = location.to_lowercase().contains("remote");
                results.push(JobPosting {
                    title: title.to_string(),
                    company: company.clone(),
                    location,
                    job_url,
                    description,
                    site: "lever".to_string(),
                    is_remote,
                });
            }
        }
    }
    Ok(results)
}
