use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityCheckResult {
    pub url: String,
    pub is_active: bool,
    pub status_code: Option<u16>,
    pub reason: String,
}

const CLOSED_PHRASES: &[&str] = &[
    "no longer accepting applications",
    "this job is no longer available",
    "position has been filled",
    "job posting has expired",
    "job not found",
    "page not found",
    "this role is closed",
];

/// Checks whether a job posting URL is still live and accepting applications.
pub async fn check_job_active(url: &str) -> ActivityCheckResult {
    let client = match Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36",
        )
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ActivityCheckResult {
                url: url.to_string(),
                is_active: true,
                status_code: None,
                reason: format!("client_init_error: {e}"),
            }
        }
    };

    match client.get(url).send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            if matches!(code, 404 | 410) {
                return ActivityCheckResult {
                    url: url.to_string(),
                    is_active: false,
                    status_code: Some(code),
                    reason: format!("http_{code}"),
                };
            }
            if matches!(code, 401 | 403 | 429) {
                // Fail open on anti-bot / auth walls so active postings are not falsely purged.
                return ActivityCheckResult {
                    url: url.to_string(),
                    is_active: true,
                    status_code: Some(code),
                    reason: format!("gated_http_{code}"),
                };
            }
            let body = resp.text().await.unwrap_or_default().to_lowercase();
            for phrase in CLOSED_PHRASES {
                if body.contains(phrase) {
                    return ActivityCheckResult {
                        url: url.to_string(),
                        is_active: false,
                        status_code: Some(code),
                        reason: format!("closed_phrase:{phrase}"),
                    };
                }
            }
            ActivityCheckResult {
                url: url.to_string(),
                is_active: true,
                status_code: Some(code),
                reason: "active".to_string(),
            }
        }
        Err(e) => ActivityCheckResult {
            url: url.to_string(),
            is_active: true,
            status_code: None,
            reason: format!("network_error:{e}"),
        },
    }
}

/// Resolves redirects to obtain the canonical destination URL for a job posting.
pub async fn resolve_job_url(url: &str) -> String {
    let client = match Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(6))
        .build()
    {
        Ok(c) => c,
        Err(_) => return url.to_string(),
    };
    match client.head(url).send().await {
        Ok(resp) => resp.url().to_string(),
        Err(_) => url.to_string(),
    }
}
