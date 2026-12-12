use crate::models::JobPosting;
use anyhow::Result;
use reqwest::Client;
use scraper::{Html, Selector};

/// Native Rust LinkedIn public guest job search scraper.
pub async fn scrape_linkedin(
    http: &Client,
    search_term: &str,
    location: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let url = format!(
        "https://www.linkedin.com/jobs-guest/jobs/api/seeMoreJobPostings/search?keywords={}&location={}&start=0",
        url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>(),
        url::form_urlencoded::byte_serialize(location.as_bytes()).collect::<String>(),
    );
    let resp = http.get(&url).send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let html = resp.text().await?;
    Ok(parse_linkedin_cards(&html, limit))
}

pub fn parse_linkedin_cards(html: &str, limit: usize) -> Vec<JobPosting> {
    let doc = Html::parse_document(html);
    let card_sel = Selector::parse("li").unwrap();
    let title_sel = Selector::parse("h3.base-search-card__title").unwrap();
    let company_sel = Selector::parse("h4.base-search-card__subtitle").unwrap();
    let loc_sel = Selector::parse("span.job-search-card__location").unwrap();
    let link_sel = Selector::parse("a.base-card__full-link").unwrap();

    let mut out = Vec::new();
    for card in doc.select(&card_sel) {
        if out.len() >= limit {
            break;
        }
        let Some(link) = card
            .select(&link_sel)
            .next()
            .and_then(|e| e.value().attr("href"))
        else {
            continue;
        };
        let title = card
            .select(&title_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        let company = card
            .select(&company_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        let loc = card
            .select(&loc_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        if title.is_empty() || link.is_empty() {
            continue;
        }
        let is_remote = loc.to_lowercase().contains("remote");
        out.push(JobPosting {
            title,
            company,
            location: loc,
            job_url: link.to_string(),
            description: String::new(),
            site: "linkedin".to_string(),
            is_remote,
        });
    }
    out
}

/// Native Rust Indeed job search scraper.
pub async fn scrape_indeed(
    http: &Client,
    search_term: &str,
    location: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let domain = if location.to_lowercase().contains("romania")
        || location.to_lowercase().contains("bucharest")
    {
        "ro.indeed.com"
    } else if location.to_lowercase().contains("uk") {
        "uk.indeed.com"
    } else if location.to_lowercase().contains("germany") {
        "de.indeed.com"
    } else {
        "www.indeed.com"
    };
    let url = format!(
        "https://{domain}/jobs?q={}&l={}",
        url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>(),
        url::form_urlencoded::byte_serialize(location.as_bytes()).collect::<String>(),
    );
    let resp = http.get(&url).send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let html = resp.text().await?;
    let doc = Html::parse_document(&html);
    let card_sel = Selector::parse("div.job_seen_beacon").unwrap();
    let title_sel = Selector::parse("h2.jobTitle a").unwrap();
    let company_sel = Selector::parse("span[data-testid='company-name']").unwrap();
    let loc_sel = Selector::parse("div[data-testid='text-location']").unwrap();

    let mut out = Vec::new();
    for card in doc.select(&card_sel) {
        if out.len() >= limit {
            break;
        }
        let Some(a) = card.select(&title_sel).next() else {
            continue;
        };
        let href = a.value().attr("href").unwrap_or("");
        let full_url = if href.starts_with("http") {
            href.to_string()
        } else {
            format!("https://{domain}{href}")
        };
        let title = a.text().collect::<String>().trim().to_string();
        let company = card
            .select(&company_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_else(|| "Unknown".to_string());
        let loc = card
            .select(&loc_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_else(|| location.to_string());
        if title.is_empty() {
            continue;
        }
        let is_remote = loc.to_lowercase().contains("remote");
        out.push(JobPosting {
            title,
            company,
            location: loc,
            job_url: full_url,
            description: String::new(),
            site: "indeed".to_string(),
            is_remote,
        });
    }
    Ok(out)
}

/// Native Rust Google Jobs search scraper.
pub async fn scrape_google_jobs(
    http: &Client,
    search_term: &str,
    location: &str,
    limit: usize,
) -> Result<Vec<JobPosting>> {
    let q = format!("{search_term} jobs in {location}");
    let url = format!(
        "https://www.google.com/search?q={}&ibp=htl;jobs",
        url::form_urlencoded::byte_serialize(q.as_bytes()).collect::<String>()
    );
    let resp = http.get(&url).send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let html = resp.text().await?;
    let doc = Html::parse_document(&html);
    let link_sel = Selector::parse("a[href]").unwrap();
    let mut out = Vec::new();
    for a in doc.select(&link_sel) {
        if out.len() >= limit {
            break;
        }
        let href = a.value().attr("href").unwrap_or("");
        if !href.starts_with("http") || href.contains("google.com") {
            continue;
        }
        let title = a.text().collect::<String>().trim().to_string();
        if title.len() < 4 || !title.to_lowercase().contains(&search_term.to_lowercase()) {
            continue;
        }
        out.push(JobPosting {
            title,
            company: "Google Jobs".to_string(),
            location: location.to_string(),
            job_url: href.to_string(),
            description: String::new(),
            site: "google".to_string(),
            is_remote: location.to_lowercase().contains("remote"),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_linkedin_cards() {
        let html = r#"
        <ul>
          <li>
            <a class="base-card__full-link" href="https://www.linkedin.com/jobs/view/12345"></a>
            <h3 class="base-search-card__title">Senior Rust Engineer</h3>
            <h4 class="base-search-card__subtitle">Acme Labs</h4>
            <span class="job-search-card__location">Bucharest, Romania (Remote)</span>
          </li>
        </ul>"#;
        let jobs = parse_linkedin_cards(html, 10);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].title, "Senior Rust Engineer");
        assert_eq!(jobs[0].company, "Acme Labs");
        assert!(jobs[0].is_remote);
    }
}
