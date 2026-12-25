use crate::ats::{scrape_greenhouse, scrape_lever};
use crate::job_boards::{scrape_google_jobs, scrape_indeed, scrape_linkedin};
use crate::models::JobPosting;
use crate::region::RegionScope;
use crate::regional::{
    scrape_bestjobs, scrape_ejobs, scrape_hipo, scrape_jooble, scrape_undelucram,
};
use crate::remote::scrape_remote_jobs;
use anyhow::Result;
use chrono::Utc;
use job_applier_core::db::{
    canonicalize_url, detect_platform_from_url, is_job_processed, mark_job_processed,
    upsert_application, ApplicationRecord,
};
use job_applier_core::tracker::sync_tracker_csv;
use job_applier_core::utils::{get_project_root, now_local_str, sanitize_name};
use job_applier_resume::tailor::{load_master_resume, tailor_and_generate};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineConfig {
    pub search_term: String,
    pub locations: Vec<String>,
    pub sites: Vec<String>,
    pub results_wanted: usize,
    pub region: String,
    pub strict_region: bool,
    pub remote_only: bool,
    /// Extra locations accepted on top of the region keywords.
    #[serde(default)]
    pub countries: Vec<String>,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            search_term: "Cloud Architect".to_string(),
            locations: vec!["Bucharest".to_string()],
            sites: vec![
                "linkedin".into(),
                "indeed".into(),
                "greenhouse".into(),
                "lever".into(),
                "remote".into(),
                "ejobs".into(),
                "bestjobs".into(),
            ],
            results_wanted: 15,
            region: "EMEA".to_string(),
            strict_region: true,
            remote_only: false,
            countries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineSummary {
    pub scraped: usize,
    pub created: usize,
    pub skipped_processed: usize,
    pub skipped_region: usize,
}

pub async fn scrape_all(cfg: &PipelineConfig) -> Result<Vec<JobPosting>> {
    let http = Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36",
        )
        .build()?;

    let mut all = Vec::new();
    let sites: Vec<String> = cfg.sites.iter().map(|s| s.to_lowercase()).collect();

    for loc in &cfg.locations {
        if sites.iter().any(|s| s == "linkedin") {
            match scrape_linkedin(&http, &cfg.search_term, loc, cfg.results_wanted).await {
                Ok(mut v) => all.append(&mut v),
                Err(e) => warn!(site = "linkedin", error = %e, "scraper failed"),
            }
        }
        if sites.iter().any(|s| s == "indeed") {
            match scrape_indeed(&http, &cfg.search_term, loc, cfg.results_wanted).await {
                Ok(mut v) => all.append(&mut v),
                Err(e) => warn!(site = "indeed", error = %e, "scraper failed"),
            }
        }
        if sites.iter().any(|s| s == "google") {
            match scrape_google_jobs(&http, &cfg.search_term, loc, cfg.results_wanted).await {
                Ok(mut v) => all.append(&mut v),
                Err(e) => warn!(site = "google", error = %e, "scraper failed"),
            }
        }
        if sites.iter().any(|s| s == "jooble") {
            match scrape_jooble(&http, &cfg.search_term, loc, cfg.results_wanted).await {
                Ok(mut v) => all.append(&mut v),
                Err(e) => warn!(site = "jooble", error = %e, "scraper failed"),
            }
        }
    }

    if sites.iter().any(|s| s == "greenhouse") {
        if let Ok(mut v) = scrape_greenhouse(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }
    if sites.iter().any(|s| s == "lever") {
        if let Ok(mut v) = scrape_lever(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }
    if sites.iter().any(|s| s == "remote") {
        if let Ok(mut v) = scrape_remote_jobs(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }
    if sites.iter().any(|s| s == "ejobs") {
        if let Ok(mut v) = scrape_ejobs(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }
    if sites.iter().any(|s| s == "bestjobs") {
        if let Ok(mut v) = scrape_bestjobs(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }
    if sites.iter().any(|s| s == "hipo") {
        if let Ok(mut v) = scrape_hipo(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }
    if sites.iter().any(|s| s == "undelucram") {
        if let Ok(mut v) = scrape_undelucram(&http, &cfg.search_term, cfg.results_wanted).await {
            all.append(&mut v);
        }
    }

    Ok(all)
}

/// Runs the end-to-end scraping, filtering, CV tailoring, PDF generation, and DB/CSV persistence pipeline.
pub async fn run_pipeline(
    cfg: &PipelineConfig,
    custom_db_path: Option<&Path>,
) -> Result<PipelineSummary> {
    let scope = RegionScope::new(&cfg.region, cfg.strict_region).with_countries(&cfg.countries);
    let master_resume = load_master_resume(None)?;
    let scraped_jobs = scrape_all(cfg).await?;
    let apps_root = get_project_root().join("output").join("applications");

    let mut seen_urls = HashSet::new();
    let mut created = 0usize;
    let mut skipped_processed = 0usize;
    let mut skipped_region = 0usize;

    for job in &scraped_jobs {
        if cfg.remote_only && !job.is_remote {
            skipped_region += 1;
            continue;
        }
        if !scope.matches(&job.location, &job.description) {
            skipped_region += 1;
            continue;
        }
        let canon = canonicalize_url(&job.job_url);
        if canon.is_empty() || !seen_urls.insert(canon.clone()) {
            continue;
        }
        if is_job_processed(&canon, custom_db_path)? {
            skipped_processed += 1;
            continue;
        }

        let stamp = Utc::now().format("%Y%m%d%H%M%S");
        let folder_name = format!(
            "{}_{}_{}",
            sanitize_name(&job.company),
            sanitize_name(&job.title),
            stamp
        );
        let folder_path = apps_root.join(&folder_name);

        let bundle = tailor_and_generate(
            &master_resume,
            &job.company,
            &job.title,
            &job.description,
            &canon,
            &folder_path,
        )
        .await?;

        let now = now_local_str();
        let rec = ApplicationRecord {
            id: folder_name.clone(),
            company: job.company.clone(),
            title: job.title.clone(),
            job_url: canon.clone(),
            platform: detect_platform_from_url(&canon),
            status: "pending".to_string(),
            submission_type: "manual".to_string(),
            folder_name: folder_name.clone(),
            cv_filename: bundle
                .pdf_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string(),
            has_cover_letter: !bundle.cover_letter.is_empty(),
            proof_screenshot: String::new(),
            notes: String::new(),
            has_artifacts: true,
            created_at: now.clone(),
            updated_at: now,
        };
        upsert_application(&rec, custom_db_path)?;
        mark_job_processed(&canon, Some(&rec.id), custom_db_path)?;
        created += 1;
        info!(app_id = %rec.id, company = %rec.company, "Generated tailored application");
    }

    let _ = sync_tracker_csv(custom_db_path, None);

    Ok(PipelineSummary {
        scraped: scraped_jobs.len(),
        created,
        skipped_processed,
        skipped_region,
    })
}
