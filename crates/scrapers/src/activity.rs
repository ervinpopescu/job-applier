use anyhow::{bail, Context, Result};
use job_applier_core::egress::resolve_and_validate_egress;
use reqwest::{Client, Method, Response};
use serde::{Deserialize, Serialize};
use std::{future::Future, time::Duration};
use url::Url;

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

async fn checked_client(target: &str, timeout: Duration) -> Result<Client> {
    let url = Url::parse(target).context("invalid job URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("unsafe job URL");
    }
    let host = url.host_str().context("job URL has no hostname")?;
    let port = url.port_or_known_default().context("job URL has no port")?;
    let address = resolve_and_validate_egress(host, port).await?;
    Ok(Client::builder()
        .no_proxy()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve(host, address)
        .user_agent(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36",
        )
        .build()?)
}

struct CheckedHop<T> {
    response_url: Url,
    location: Option<String>,
    is_redirection: bool,
    response: T,
}

async fn send_checked_with<C, T, P, PF, S, SF>(
    url: &str,
    method: Method,
    mut authorize: P,
    mut send: S,
) -> Result<T>
where
    P: FnMut(Url) -> PF,
    PF: Future<Output = Result<C>>,
    S: FnMut(C, Url, Method) -> SF,
    SF: Future<Output = Result<CheckedHop<T>>>,
{
    let mut current = Url::parse(url).context("invalid job URL")?;
    for _ in 0..=6 {
        let policy = authorize(current.clone()).await?;
        let hop = send(policy, current, method.clone()).await?;
        if !hop.is_redirection {
            return Ok(hop.response);
        }
        let Some(location) = hop.location else {
            return Ok(hop.response);
        };
        current = hop.response_url.join(&location)?;
    }
    bail!("too many job URL redirects")
}

async fn send_checked(url: &str, method: Method, timeout: Duration) -> Result<Response> {
    send_checked_with(
        url,
        method,
        |current| async move { checked_client(current.as_str(), timeout).await },
        |client, current, method| async move {
            let response = client.request(method, current).send().await?;
            Ok(CheckedHop {
                response_url: response.url().clone(),
                location: response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
                is_redirection: response.status().is_redirection(),
                response,
            })
        },
    )
    .await
}

/// Checks whether a job posting URL is still live and accepting applications.
pub async fn check_job_active(url: &str) -> ActivityCheckResult {
    match send_checked(url, Method::GET, Duration::from_secs(12)).await {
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
        Err(_) => ActivityCheckResult {
            url: url.to_string(),
            is_active: true,
            status_code: None,
            reason: "network_error".to_string(),
        },
    }
}

/// Resolves redirects to obtain the canonical destination URL for a job posting.
pub async fn resolve_job_url(url: &str) -> String {
    match send_checked(url, Method::HEAD, Duration::from_secs(10)).await {
        Ok(resp) => resp.url().to_string(),
        Err(_) => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{checked_client, send_checked_with, CheckedHop};
    use reqwest::Method;
    use std::{collections::VecDeque, future::ready, time::Duration};
    use url::Url;

    #[tokio::test]
    async fn checked_fetch_authorizes_each_synthetic_redirect_hop() {
        let first = Url::parse("https://first.invalid/job").unwrap();
        let second = Url::parse("https://second.invalid/apply").unwrap();
        let mut responses = VecDeque::from([
            CheckedHop {
                response_url: first.clone(),
                location: Some(second.to_string()),
                is_redirection: true,
                response: "redirect",
            },
            CheckedHop {
                response_url: second.clone(),
                location: None,
                is_redirection: false,
                response: "terminal",
            },
        ]);
        let mut authorized = Vec::new();
        let result = send_checked_with(
            first.as_str(),
            Method::GET,
            |url| {
                authorized.push(url);
                ready(Ok(()))
            },
            |(), _, _| {
                ready(
                    responses
                        .pop_front()
                        .ok_or_else(|| anyhow::anyhow!("no mock response")),
                )
            },
        )
        .await
        .unwrap();

        assert_eq!(result, "terminal");
        assert_eq!(authorized, [first, second]);
        assert!(responses.is_empty());
    }

    #[tokio::test]
    async fn job_url_validation_reuses_outbound_egress_policy() {
        for url in ["http://127.0.0.1/", "https://example.test:8899/"] {
            assert!(
                checked_client(url, Duration::from_secs(1)).await.is_err(),
                "{url}"
            );
        }
        assert!(checked_client("file:///tmp/test", Duration::from_secs(1))
            .await
            .is_err());
        assert!(
            checked_client("https://user:pass@example.test/", Duration::from_secs(1))
                .await
                .is_err()
        );
    }
}
