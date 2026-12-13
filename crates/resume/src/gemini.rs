use anyhow::{bail, Context, Result};
use job_applier_core::utils::get_secret;
use reqwest::{redirect::Policy, Client, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tracing::warn;

pub const DEFAULT_GEMINI_MODEL: &str = "gemini-3.8-flash";
const FALLBACK_MODEL: &str = "gemini-2.5-flash";

fn should_stop_gemini_redirect(status: StatusCode) -> bool {
    status.is_redirection()
}

fn gemini_redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if should_stop_gemini_redirect(attempt.status()) {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

fn build_gemini_request(
    http: &Client,
    api_key: &str,
    model: &str,
    body: &Value,
) -> Result<reqwest::Request> {
    Ok(http
        .post(format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
        ))
        .header("x-goog-api-key", api_key)
        .json(body)
        .build()?)
}

#[derive(Clone)]
pub struct GeminiClient {
    http: Client,
    api_key: String,
    model: String,
}

impl GeminiClient {
    pub fn from_env() -> Option<Self> {
        let api_key = get_secret("GOOGLE_API_KEY", "");
        if api_key.is_empty() {
            return None;
        }
        let model = std::env::var("GEMINI_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GEMINI_MODEL.to_string());
        Some(Self::new(api_key, model))
    }

    pub fn new(api_key: String, model: String) -> Self {
        let http = Client::builder()
            .redirect(gemini_redirect_policy())
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client");
        Self {
            http,
            api_key,
            model,
        }
    }

    pub async fn generate_text(&self, prompt: &str, json_mode: bool) -> Result<String> {
        let models = if self.model == FALLBACK_MODEL {
            vec![self.model.as_str()]
        } else {
            vec![self.model.as_str(), FALLBACK_MODEL]
        };

        let mut last_err = anyhow::anyhow!("No Gemini models attempted");
        for model in models {
            for attempt in 0..3u64 {
                match self.call_once(model, prompt, json_mode).await {
                    Ok(text) => return Ok(text),
                    Err(e) => {
                        warn!(model, attempt, error = %e, "Gemini call failed; retrying");
                        last_err = e;
                        tokio::time::sleep(Duration::from_millis(500 * (1 << attempt))).await;
                    }
                }
            }
        }
        Err(last_err)
    }

    async fn call_once(&self, model: &str, prompt: &str, json_mode: bool) -> Result<String> {
        let mut body = json!({
            "contents": [{
                "parts": [{ "text": prompt }]
            }]
        });
        if json_mode {
            body["generationConfig"] = json!({
                "responseMimeType": "application/json"
            });
        }

        let request = build_gemini_request(&self.http, &self.api_key, model, &body)?;
        let resp = self
            .http
            .execute(request)
            .await
            .context("sending Gemini request")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Gemini HTTP {status}: {text}");
        }

        let payload: Value = resp.json().await.context("parsing Gemini JSON")?;
        let text = payload
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(|v| v.as_str())
            .context("Gemini response missing text part")?;
        Ok(text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{build_gemini_request, should_stop_gemini_redirect};
    use reqwest::{Client, StatusCode};
    use serde_json::json;

    #[test]
    fn gemini_api_key_is_sent_in_header_not_url() {
        let key = "synthetic-test-key";
        let request = build_gemini_request(&Client::new(), key, "test-model", &json!({})).unwrap();
        assert!(request.url().query().is_none());
        assert!(!request.url().as_str().contains(key));
        assert_eq!(request.headers()["x-goog-api-key"], key);
    }

    #[test]
    fn gemini_redirect_policy_stops_on_synthetic_redirect_response() {
        let mut responses = [StatusCode::TEMPORARY_REDIRECT, StatusCode::OK].into_iter();
        let mut observed = Vec::new();
        for status in responses.by_ref() {
            observed.push(status);
            if should_stop_gemini_redirect(status) {
                break;
            }
        }

        assert_eq!(observed, [StatusCode::TEMPORARY_REDIRECT]);
        assert_eq!(responses.next(), Some(StatusCode::OK));
    }
}
