use crate::models::JobPosting;
use anyhow::{anyhow, Result};
use job_applier_core::utils::get_secret;
use reqwest::Client;
use scraper::{Html, Selector};
use serde_json::{json, Value};

/// Scrapes Jooble REST API when `JOOBLE_API_KEY` is configured.
pub async fn scrape_jooble(
    http: &Client,
    search_term: &str,
    location: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let api_key = get_secret("JOOBLE_API_KEY", "");
    if api_key.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!("https://jooble.org/api/{api_key}");
    let resp = http
        .post(&url)
        .json(&json!({ "keywords": search_term, "location": location }))
        .send()
        .await
        .map_err(|_| anyhow!("Jooble API request failed"))?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let payload: Value = resp
        .json()
        .await
        .map_err(|_| anyhow!("Jooble API response could not be decoded"))?;
    let mut out = Vec::new();
    if let Some(jobs) = payload.get("jobs").and_then(|v| v.as_array()) {
        for j in jobs.iter().take(limit) {
            let job_url = j.get("link").and_then(|v| v.as_str()).unwrap_or("");
            if job_url.is_empty() {
                continue;
            }
            let loc = j
                .get("location")
                .and_then(|v| v.as_str())
                .unwrap_or(location);
            out.push(JobPosting {
                title: j
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                company: j
                    .get("company")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown")
                    .to_string(),
                location: loc.to_string(),
                job_url: job_url.to_string(),
                description: j
                    .get("snippet")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                site: "jooble".to_string(),
                is_remote: loc.to_lowercase().contains("remote"),
            });
        }
    }
    Ok(out)
}

async fn scrape_html_board(
    http: &Client,
    url: &str,
    site: &str,
    base_origin: &str,
    link_selector: &str,
    default_location: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let resp = http.get(url).send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let html = resp.text().await?;
    let doc = Html::parse_document(&html);
    let sel = Selector::parse(link_selector).unwrap();
    let mut out = Vec::new();
    for a in doc.select(&sel) {
        if out.len() >= limit {
            break;
        }
        let href = a.value().attr("href").unwrap_or("");
        if href.is_empty() {
            continue;
        }
        let full = if href.starts_with("http") {
            href.to_string()
        } else {
            format!("{base_origin}{href}")
        };
        let title = a.text().collect::<String>().trim().to_string();
        if title.len() < 3 {
            continue;
        }
        out.push(JobPosting {
            title,
            company: site.to_string(),
            location: default_location.to_string(),
            job_url: full,
            description: String::new(),
            site: site.to_string(),
            is_remote: default_location.to_lowercase().contains("remote"),
        });
    }
    Ok(out)
}

pub async fn scrape_ejobs(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let slug = search_term.to_lowercase().replace(' ', "-");
    let url = format!("https://www.ejobs.ro/locuri-de-munca/{slug}");
    scrape_html_board(
        http,
        &url,
        "ejobs",
        "https://www.ejobs.ro",
        "a[href*='/user/locuri-de-munca/']",
        "Romania",
        limit,
    )
    .await
}

pub async fn scrape_bestjobs(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let q = url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>();
    let url = format!("https://www.bestjobs.eu/ro/locuri-de-munca?keyword={q}");
    scrape_html_board(
        http,
        &url,
        "bestjobs",
        "https://www.bestjobs.eu",
        "a[href*='/loc-de-munca/']",
        "Romania",
        limit,
    )
    .await
}

pub async fn scrape_hipo(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let q = url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>();
    let url = format!("https://www.hipo.ro/locuri-de-munca/cautajob?cuvinte={q}");
    scrape_html_board(
        http,
        &url,
        "hipo",
        "https://www.hipo.ro",
        "a[href*='/locuri-de-munca/locuri_de_munca/']",
        "Romania",
        limit,
    )
    .await
}

pub async fn scrape_undelucram(
    http: &Client,
    search_term: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let q = url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>();
    let url = format!("https://www.undelucram.ro/ro/locuri-de-munca?search={q}");
    scrape_html_board(
        http,
        &url,
        "undelucram",
        "https://www.undelucram.ro",
        "a[href*='/loc-de-munca/']",
        "Romania",
        limit,
    )
    .await
}
