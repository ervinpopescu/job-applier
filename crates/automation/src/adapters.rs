use anyhow::{Context, Result};
use async_trait::async_trait;
use chromiumoxide::cdp::browser_protocol::dom::SetFileInputFilesParams;
use chromiumoxide::cdp::js_protocol::runtime::{EvaluateParams, ExecutionContextId};
use chromiumoxide::Page;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterFillReport {
    pub adapter: String,
    pub filled_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written_fields: Vec<(usize, String)>,
    pub uploaded_cv: bool,
    pub submitted: bool,
    pub confirmation_text: Option<String>,
}

#[async_trait]
pub trait AtsAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn version(&self) -> &'static str {
        "1.0.0"
    }
    async fn fill_form(
        &self,
        page: &Page,
        safety: &FillSafety<'_>,
        profile: &Value,
        cv_path: Option<&Path>,
        cover_letter: &str,
        submit: bool,
    ) -> Result<AdapterFillReport>;
}

pub fn fill_only_enabled() -> bool {
    std::env::var("JOB_APPLIER_FILL_ONLY")
        .map(|value| is_truthy(&value))
        .unwrap_or(false)
}

fn is_truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off" | ""
    )
}

#[derive(Debug, thiserror::Error)]
#[error("browser destination rejected by policy: {0}")]
pub struct DestinationRejected(pub String);

#[derive(Debug, thiserror::Error)]
#[error("automation paused before the next browser mutation")]
pub struct WorkerPaused;

pub type MutationGuard<'a> = &'a (dyn Fn() -> Result<bool> + Send + Sync);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateDataContext {
    OfflinePreview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateMutationKind {
    Fill,
    Upload,
}

pub trait CandidateMutationRecorder: Send + Sync {
    fn record(&self, kind: CandidateMutationKind, context: CandidateDataContext);
}

pub struct FillSafety<'a> {
    pub expected_url: &'a str,
    pub mutation_guard: MutationGuard<'a>,
    pub offline_preview: bool,
    pub context: CandidateDataContext,
    pub execution_context_id: Option<ExecutionContextId>,
    pub recorder: &'a dyn CandidateMutationRecorder,
}

async fn candidate_mutation<T, F, Fut>(
    safety: &FillSafety<'_>,
    kind: CandidateMutationKind,
    action: F,
) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    ensure_mutation_allowed(safety.mutation_guard)?;
    anyhow::ensure!(
        safety.context == CandidateDataContext::OfflinePreview,
        "candidate mutations require an offline preview context"
    );
    safety.recorder.record(kind, safety.context);
    action().await
}

fn ensure_mutation_allowed(guard: MutationGuard<'_>) -> Result<()> {
    if guard()? {
        Ok(())
    } else {
        Err(WorkerPaused.into())
    }
}

fn provider_route<'a>(url: &'a url::Url, adapter: &str) -> Option<&'a str> {
    let host = url.host_str()?;
    let segments = url.path_segments()?.collect::<Vec<_>>();
    let supported = match adapter {
        "greenhouse" => {
            matches!(host, "boards.greenhouse.io" | "job-boards.greenhouse.io")
                && segments.len() >= 3
                && segments[1] == "jobs"
                && !segments[2].is_empty()
        }
        "lever" => {
            matches!(host, "jobs.lever.co" | "jobs.eu.lever.co")
                && segments.len() >= 2
                && !segments[1].is_empty()
        }
        "ashby" => host == "jobs.ashbyhq.com" && segments.len() >= 2 && !segments[1].is_empty(),
        _ => false,
    };
    supported
        .then(|| segments[0])
        .filter(|tenant| !tenant.is_empty())
}

fn first_path_segment(url: &url::Url) -> Option<&str> {
    url.path_segments()?
        .next()
        .filter(|segment| !segment.is_empty())
}

pub fn provider_url_has_tenant(expected_url: &str, adapter: &str) -> bool {
    let Ok(expected) = url::Url::parse(expected_url) else {
        return false;
    };
    !matches!(adapter, "greenhouse" | "lever" | "ashby")
        || provider_route(&expected, adapter).is_some()
}

fn provider_redirect_host(adapter: &str, host: &str) -> bool {
    match adapter {
        "greenhouse" => matches!(host, "boards.greenhouse.io" | "job-boards.greenhouse.io"),
        "lever" => matches!(host, "jobs.lever.co" | "jobs.eu.lever.co"),
        "ashby" => host == "jobs.ashbyhq.com",
        _ => false,
    }
}

pub fn request_destination_allowed(expected_url: &str, adapter: &str, target: &str) -> bool {
    let (Ok(expected), Ok(target)) = (url::Url::parse(expected_url), url::Url::parse(target))
    else {
        return false;
    };
    if target.scheme() != "https" || !target.username().is_empty() || target.password().is_some() {
        return false;
    }
    if expected.origin() == target.origin() {
        return true;
    }
    provider_route(&expected, adapter).is_some_and(|tenant| {
        target
            .host_str()
            .is_some_and(|host| provider_redirect_host(adapter, host))
            && first_path_segment(&target) == Some(tenant)
            && expected.port_or_known_default() == target.port_or_known_default()
    })
}

pub fn destination_allowed(expected_url: &str, adapter: &str, target: &str) -> bool {
    let (Ok(expected), Ok(target)) = (url::Url::parse(expected_url), url::Url::parse(target))
    else {
        return false;
    };
    if target.scheme() != "https" || !target.username().is_empty() || target.password().is_some() {
        return false;
    }
    let expected_tenant = provider_route(&expected, adapter);
    let target_tenant = provider_route(&target, adapter);
    if expected.origin() == target.origin() {
        return match expected_tenant {
            Some(tenant) => first_path_segment(&target) == Some(tenant),
            None => true,
        };
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    expected_tenant.is_some()
        && target_tenant == expected_tenant
        && provider_redirect_host(adapter, host)
        && expected.port_or_known_default() == target.port_or_known_default()
}

async fn ensure_destination(page: &Page, safety: &FillSafety<'_>, adapter: &str) -> Result<()> {
    let current = page
        .url()
        .await?
        .context("browser returned no current URL")?;
    let allowed = if safety.offline_preview {
        safety.context == CandidateDataContext::OfflinePreview && current == "about:blank"
    } else {
        destination_allowed(safety.expected_url, adapter, &current)
    };
    if !allowed {
        return Err(DestinationRejected(current).into());
    }
    Ok(())
}

async fn run_at_allowed_destination<T, F: Future<Output = T>>(
    safety: &FillSafety<'_>,
    adapter: &str,
    current_url: &str,
    action: impl FnOnce() -> F,
) -> Result<T> {
    let allowed = if safety.offline_preview {
        safety.context == CandidateDataContext::OfflinePreview && current_url == "about:blank"
    } else {
        destination_allowed(safety.expected_url, adapter, current_url)
    };
    if !allowed {
        return Err(DestinationRejected(current_url.to_string()).into());
    }
    Ok(action().await)
}

pub fn select_adapter(url: &str) -> Box<dyn AtsAdapter> {
    match url::Url::parse(url).ok().and_then(|url| {
        let host = url.host_str()?;
        match host {
            "boards.greenhouse.io" | "job-boards.greenhouse.io" => Some("greenhouse"),
            "jobs.lever.co" | "jobs.eu.lever.co" => Some("lever"),
            "jobs.ashbyhq.com" => Some("ashby"),
            _ => None,
        }
    }) {
        Some("greenhouse") => Box::new(GreenhouseAdapter),
        Some("lever") => Box::new(LeverAdapter),
        Some("ashby") => Box::new(AshbyAdapter),
        _ => Box::new(GenericAdapter),
    }
}

const LABEL_MATCH_JS: &str = "const norm = (s, extra) => (s || '').toLowerCase().replace(/[^a-z0-9\\s]+/g, ' ').replace(extra, ' ').replace(/\\s+/g, ' ').trim();
const matchesTarget = (el, extra, allowed) => {
    const labelledBy = (el.getAttribute('aria-labelledby') || '').split(/\\s+/).filter(Boolean).map(id => document.getElementById(id)?.textContent || '').join(' ');
    const labels = el.labels ? Array.from(el.labels).map(l => l.textContent || '') : [];
    const explicit = [labelledBy, el.getAttribute('aria-label') || '', ...labels].filter(s => s.trim() !== '');
    if (explicit.length > 0) return explicit.every(s => allowed.includes(norm(s, extra)));
    return [el.getAttribute('name'), el.getAttribute('id'), el.getAttribute('placeholder')].some(s => allowed.includes(norm(s, extra)));
};";

async fn upload_cv(
    page: &Page,
    cv_path: Option<&Path>,
    safety: &FillSafety<'_>,
    adapter: &str,
    written: &mut Vec<(usize, String)>,
) -> Result<bool> {
    ensure_destination(page, safety, adapter).await?;
    ensure_mutation_allowed(safety.mutation_guard)?;
    let Some(path) = cv_path.filter(|path| path.is_file()) else {
        return Ok(false);
    };
    let execution_context_id = safety
        .execution_context_id
        .context("offline fill requires its trusted isolated execution world")?;
    let mut params = EvaluateParams::new(format!(
        "(()=>{{
            {LABEL_MATCH_JS}
            const extra = /\\b(your|upload|attach|file|pdf|doc|docx)\\b/g;
            const allowed = ['resume', 'cv', 'resume cv', 'cv resume'];
            const files = Array.from(document.querySelectorAll(\"input[type='file']\"));
            const matches = files.filter(el => !el.disabled && !el.readOnly && matchesTarget(el, extra, allowed));
            if (matches.length !== 1) return null;
            const el = matches[0];
            return [files.indexOf(el), Array.from(document.querySelectorAll('input,textarea,select,[contenteditable=\"true\"]')).indexOf(el)];
        }})()"
    ));
    params.context_id = Some(execution_context_id);
    params.return_by_value = Some(true);
    params.allow_unsafe_eval_blocked_by_csp = Some(true);
    let eval = page.execute(params).await?;
    anyhow::ensure!(
        eval.result.exception_details.is_none(),
        "trusted resume input lookup failed in its isolated world"
    );
    let Some(pair) = eval
        .result
        .result
        .value
        .and_then(|v| serde_json::from_value::<(usize, usize)>(v).ok())
    else {
        return Ok(false);
    };
    let (file_pos, snapshot_idx) = pair;
    let Ok(inputs) = page.find_elements("input[type='file']").await else {
        return Ok(false);
    };
    let Some(input) = inputs.into_iter().nth(file_pos) else {
        return Ok(false);
    };
    ensure_destination(page, safety, adapter).await?;
    let current_url = page
        .url()
        .await?
        .context("browser returned no current URL")?;
    let uploaded = run_at_allowed_destination(safety, adapter, &current_url, || async {
        candidate_mutation(safety, CandidateMutationKind::Upload, || async {
            Ok(page
                .execute(
                    SetFileInputFilesParams::builder()
                        .files([path.to_string_lossy().into_owned()])
                        .object_id(input.remote_object_id.clone())
                        .build()
                        .expect("file upload parameters are complete"),
                )
                .await
                .is_ok())
        })
        .await
    })
    .await??;
    ensure_destination(page, safety, adapter).await?;
    if uploaded {
        if let Some(name) = path.file_name() {
            written.push((snapshot_idx, name.to_string_lossy().into_owned()));
        }
    }
    Ok(uploaded)
}

async fn fill_selector(
    page: &Page,
    selector: &str,
    exact_link: Option<&str>,
    value: &str,
    safety: &FillSafety<'_>,
    adapter: &str,
) -> Result<Option<usize>> {
    ensure_destination(page, safety, adapter).await?;
    ensure_mutation_allowed(safety.mutation_guard)?;
    if value.trim().is_empty() {
        return Ok(None);
    }
    let selector = serde_json::to_string(selector).expect("string serialization cannot fail");
    let exact_link =
        serde_json::to_string(&exact_link).expect("option string serialization cannot fail");
    let value = serde_json::to_string(value).expect("string serialization cannot fail");
    let expression = format!(
        "(()=>{{
            const skipTypes = ['button', 'submit', 'image', 'reset', 'hidden', 'file', 'checkbox', 'radio'];
            const isEditable = (el) => {{
                if (!el || el.disabled || el.readOnly) return false;
                const tag = el.tagName.toLowerCase();
                if (tag === 'input') return !skipTypes.includes(el.type.toLowerCase());
                return tag === 'textarea' || tag === 'select' || el.isContentEditable;
            }};
            {LABEL_MATCH_JS}
            const target = {exact_link};
            let element = null;
            if (target) {{
                const extra = /\\b(your|profile|urls?|link)\\b/g;
                const matches = Array.from(document.querySelectorAll('input, textarea')).filter(el =>
                    isEditable(el) && matchesTarget(el, extra, [target])
                );
                if (matches.length !== 1) return null;
                element = matches[0];
            }} else {{
                element = Array.from(document.querySelectorAll({selector})).find(isEditable) || null;
            }}
            if (!element) return null;
            const value = {value};
            const tag = element.tagName.toLowerCase();
            if (tag === 'input') {{
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(element, value);
            }} else if (tag === 'textarea') {{
                Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(element, value);
            }} else if (tag === 'select') {{
                if (!Array.from(element.options).some(option => option.value === value)) return null;
                Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(element, value);
            }} else if (element.isContentEditable) {{
                element.textContent = value;
            }} else {{
                return null;
            }}
            element.dispatchEvent(new Event('input', {{ bubbles: true }}));
            element.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return Array.from(document.querySelectorAll('input,textarea,select,[contenteditable=\"true\"]')).indexOf(element);
        }})()"
    );
    let current_url = page
        .url()
        .await?
        .context("browser returned no current URL")?;
    let index = run_at_allowed_destination(safety, adapter, &current_url, || async {
        candidate_mutation(safety, CandidateMutationKind::Fill, || async {
            let execution_context_id = safety
                .execution_context_id
                .context("offline fill requires its trusted isolated execution world")?;
            let mut params = EvaluateParams::new(expression);
            params.context_id = Some(execution_context_id);
            params.return_by_value = Some(true);
            params.allow_unsafe_eval_blocked_by_csp = Some(true);
            let result = page.execute(params).await?;
            anyhow::ensure!(
                result.result.exception_details.is_none(),
                "trusted offline fill script failed in its isolated world"
            );
            Ok(result
                .result
                .result
                .value
                .and_then(|value| value.as_u64())
                .map(|i| i as usize))
        })
        .await
    })
    .await??;
    ensure_destination(page, safety, adapter).await?;
    Ok(index)
}

#[derive(Debug, Deserialize)]
struct ClickTargetFacts {
    tag: String,
    input_type: String,
    action_text: String,
    inside_submit_control: bool,
}

fn click_target_allowed(target: &ClickTargetFacts, within_question: bool, fill_only: bool) -> bool {
    let choice = target.tag == "option"
        || (target.tag == "input" && matches!(target.input_type.as_str(), "radio" | "checkbox"));
    let action_text = target.action_text.to_ascii_lowercase();
    let action_match = ["apply", "submit", "send"]
        .iter()
        .any(|action| action_text.contains(action));
    (!fill_only || choice)
        && choice
        && within_question
        && !target.inside_submit_control
        && !action_match
}

async fn guarded_click<F, Fut>(
    target: &ClickTargetFacts,
    within_question: bool,
    fill_only: bool,
    click: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = bool>,
{
    if !click_target_allowed(target, within_question, fill_only) {
        return false;
    }
    click().await
}

#[allow(dead_code)]
async fn click_choice(page: &Page, question_selector: &str, target_selector: &str) -> bool {
    let Ok(question) = page.find_element(question_selector).await else {
        return false;
    };
    let Ok(target) = question.find_element(target_selector).await else {
        return false;
    };
    let Ok(result) = target
        .call_js_fn(
            "function() { return { tag: this.tagName.toLowerCase(), input_type: (this.type || '').toLowerCase(), action_text: (this.innerText || this.textContent || '').trim(), inside_submit_control: !!this.closest('button, a, input[type=submit], input[type=button], input[type=image]') }; }",
            false,
        )
        .await
    else {
        return false;
    };
    let Some(value) = result.result.value else {
        return false;
    };
    let Ok(facts) = serde_json::from_value::<ClickTargetFacts>(value) else {
        return false;
    };
    guarded_click(&facts, true, fill_only_enabled(), || async {
        target.click().await.is_ok()
    })
    .await
}

pub(crate) fn profile_field_value<'a>(profile: &'a Value, field_key: &str) -> Option<&'a str> {
    let keys: &[&str] = match field_key {
        "linkedin" => &["linkedin_url", "linkedin"],
        "github" => &["github_url", "github"],
        other => &[other],
    };
    keys.iter().find_map(|key| {
        profile
            .get(*key)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
    })
}

async fn fill_semantic_fields(
    page: &Page,
    safety: &FillSafety<'_>,
    adapter: &str,
    profile: &Value,
    cover_letter: &str,
    selectors: &[(&str, &str)],
) -> Result<(Vec<String>, Vec<(usize, String)>)> {
    let mut filled = Vec::new();
    let mut written = Vec::new();
    for &(field_key, sel) in selectors {
        let val = if field_key == "cover_letter" {
            cover_letter
        } else {
            profile_field_value(profile, field_key).unwrap_or("")
        };
        let exact_link = matches!(field_key, "linkedin" | "github").then_some(field_key);
        if let Some(index) = fill_selector(page, sel, exact_link, val, safety, adapter).await? {
            filled.push(field_key.to_string());
            written.push((index, val.to_string()));
        }
    }
    Ok((filled, written))
}

pub struct GreenhouseAdapter;
pub struct LeverAdapter;
pub struct AshbyAdapter;
pub struct GenericAdapter;

#[async_trait]
impl AtsAdapter for GreenhouseAdapter {
    fn name(&self) -> &'static str {
        "greenhouse"
    }

    async fn fill_form(
        &self,
        page: &Page,
        safety: &FillSafety<'_>,
        profile: &Value,
        cv_path: Option<&Path>,
        cover_letter: &str,
        _submit: bool,
    ) -> Result<AdapterFillReport> {
        let (filled, mut written) = fill_semantic_fields(
            page,
            safety,
            self.name(),
            profile,
            cover_letter,
            &[
                ("first_name", "#first_name, input[name*='first_name']"),
                ("last_name", "#last_name, input[name*='last_name']"),
                ("email", "#email, input[type='email']"),
                ("phone", "#phone, input[type='tel']"),
                ("linkedin", ""),
                ("github", ""),
                ("cover_letter", "textarea[name*='cover']"),
            ],
        )
        .await?;
        let uploaded_cv = upload_cv(page, cv_path, safety, self.name(), &mut written).await?;
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            written_fields: written,
            uploaded_cv,
            submitted: false,
            confirmation_text: None,
        })
    }
}

#[async_trait]
impl AtsAdapter for LeverAdapter {
    fn name(&self) -> &'static str {
        "lever"
    }

    async fn fill_form(
        &self,
        page: &Page,
        safety: &FillSafety<'_>,
        profile: &Value,
        cv_path: Option<&Path>,
        cover_letter: &str,
        _submit: bool,
    ) -> Result<AdapterFillReport> {
        let mut p = profile.clone();
        if p.get("full_name").is_none() {
            let full = format!(
                "{} {}",
                p.get("first_name").and_then(|v| v.as_str()).unwrap_or(""),
                p.get("last_name").and_then(|v| v.as_str()).unwrap_or("")
            )
            .trim()
            .to_string();
            if let Some(obj) = p.as_object_mut() {
                obj.insert("full_name".into(), Value::String(full));
            }
        }
        let (filled, mut written) = fill_semantic_fields(
            page,
            safety,
            self.name(),
            &p,
            cover_letter,
            &[
                ("full_name", "input[name='name']"),
                ("email", "input[name='email']"),
                ("phone", "input[name='phone']"),
                ("linkedin", "input[name='urls[LinkedIn]']"),
                ("github", "input[name='urls[GitHub]']"),
                ("cover_letter", "textarea[name='comments']"),
            ],
        )
        .await?;
        let uploaded_cv = upload_cv(page, cv_path, safety, self.name(), &mut written).await?;
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            written_fields: written,
            uploaded_cv,
            submitted: false,
            confirmation_text: None,
        })
    }
}

#[async_trait]
impl AtsAdapter for AshbyAdapter {
    fn name(&self) -> &'static str {
        "ashby"
    }

    async fn fill_form(
        &self,
        page: &Page,
        safety: &FillSafety<'_>,
        profile: &Value,
        cv_path: Option<&Path>,
        cover_letter: &str,
        submit: bool,
    ) -> Result<AdapterFillReport> {
        let (filled, mut written) = fill_semantic_fields(
            page,
            safety,
            self.name(),
            profile,
            cover_letter,
            &[
                (
                    "first_name",
                    "input[name*='name'], input[placeholder*='Name']",
                ),
                ("email", "input[type='email']"),
                ("phone", "input[type='tel']"),
                ("linkedin", ""),
                ("github", ""),
                ("cover_letter", "textarea"),
            ],
        )
        .await?;
        let uploaded_cv = upload_cv(page, cv_path, safety, self.name(), &mut written).await?;
        let _ = submit;
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            written_fields: written,
            uploaded_cv,
            submitted: false,
            confirmation_text: None,
        })
    }
}

#[async_trait]
impl AtsAdapter for GenericAdapter {
    fn name(&self) -> &'static str {
        "generic"
    }

    async fn fill_form(
        &self,
        page: &Page,
        safety: &FillSafety<'_>,
        profile: &Value,
        cv_path: Option<&Path>,
        cover_letter: &str,
        _submit: bool,
    ) -> Result<AdapterFillReport> {
        let (filled, mut written) = fill_semantic_fields(
            page,
            safety,
            self.name(),
            profile,
            cover_letter,
            &[
                ("first_name", "input[name*='first'], input[id*='first']"),
                ("last_name", "input[name*='last'], input[id*='last']"),
                ("email", "input[type='email'], input[name*='email']"),
                ("phone", "input[type='tel'], input[name*='phone']"),
                ("linkedin", ""),
                ("github", ""),
                (
                    "cover_letter",
                    "textarea[name*='cover'], textarea[id*='cover']",
                ),
            ],
        )
        .await?;
        let uploaded_cv = upload_cv(page, cv_path, safety, self.name(), &mut written).await?;
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            written_fields: written,
            uploaded_cv,
            submitted: false,
            confirmation_text: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fill_and_upload_mutations_are_recorded_only_for_offline_preview_context() {
        #[derive(Default)]
        struct MockCdpRecorder(
            std::sync::Mutex<Vec<(CandidateMutationKind, CandidateDataContext)>>,
        );
        impl CandidateMutationRecorder for MockCdpRecorder {
            fn record(&self, kind: CandidateMutationKind, context: CandidateDataContext) {
                self.0.lock().unwrap().push((kind, context));
            }
        }

        let recorder = MockCdpRecorder::default();
        let guard = || Ok(true);
        let mut calls = Vec::new();
        let safety = FillSafety {
            expected_url: "https://jobs.example/apply",
            mutation_guard: &guard,
            offline_preview: true,
            context: CandidateDataContext::OfflinePreview,
            execution_context_id: None,
            recorder: &recorder,
        };
        for kind in [CandidateMutationKind::Fill, CandidateMutationKind::Upload] {
            candidate_mutation(&safety, kind, || async {
                calls.push(kind);
                Ok(())
            })
            .await
            .unwrap();
        }
        assert_eq!(
            calls,
            [CandidateMutationKind::Fill, CandidateMutationKind::Upload]
        );
        assert_eq!(
            *recorder.0.lock().unwrap(),
            [
                (
                    CandidateMutationKind::Fill,
                    CandidateDataContext::OfflinePreview
                ),
                (
                    CandidateMutationKind::Upload,
                    CandidateDataContext::OfflinePreview
                ),
            ]
        );
    }

    #[test]
    fn destination_policy_rejects_unrelated_hosts_and_schemes_but_allows_tenant_bound_provider_redirects(
    ) {
        let expected = "https://boards.greenhouse.io/acme/jobs/42";
        assert!(!provider_url_has_tenant(
            "https://boards.greenhouse.io/",
            "greenhouse"
        ));
        assert!(provider_url_has_tenant(expected, "greenhouse"));
        assert!(destination_allowed(
            "https://boards.greenhouse.io/",
            "greenhouse",
            "https://boards.greenhouse.io/"
        ));
        assert!(!destination_allowed(
            expected,
            "greenhouse",
            "https://evil.example/acme/jobs/42"
        ));
        assert!(destination_allowed(
            expected,
            "greenhouse",
            "https://boards.greenhouse.io/acme/jobs/42"
        ));
        assert!(!destination_allowed(
            expected,
            "greenhouse",
            "http://boards.greenhouse.io/acme/jobs/42"
        ));
        assert!(!destination_allowed(
            expected,
            "greenhouse",
            "https://boards.greenhouse.io/other/jobs/42"
        ));
        assert!(!destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "https://boards.greenhouse.io/other/jobs/42"
        ));
        assert!(destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "https://job-boards.greenhouse.io/acme/jobs/42"
        ));
        assert!(!destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "https://job-boards.greenhouse.io:444/acme/jobs/42"
        ));
        assert!(request_destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "https://job-boards.greenhouse.io/acme/assets/application.css"
        ));
        assert!(!request_destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "http://boards.greenhouse.io/assets/application.css"
        ));
        assert!(!request_destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "data:text/html,blocked"
        ));
        assert!(!destination_allowed(
            "https://boards.greenhouse.io/acme/jobs/42",
            "greenhouse",
            "https://boards.greenhouse.io/other/jobs/42"
        ));
    }

    #[test]
    fn provider_grants_require_supported_hosts_and_job_routes() {
        for (url, adapter) in [
            ("https://boards.greenhouse.io/acme/jobs/42", "greenhouse"),
            (
                "https://job-boards.greenhouse.io/acme/jobs/42",
                "greenhouse",
            ),
            ("https://jobs.lever.co/acme/42", "lever"),
            ("https://jobs.eu.lever.co/acme/42", "lever"),
            ("https://jobs.ashbyhq.com/acme/42", "ashby"),
        ] {
            assert_eq!(select_adapter(url).name(), adapter, "{url}");
            assert!(provider_url_has_tenant(url, adapter), "{url}");
        }
        for spoof in [
            "https://evil.example/greenhouse.io/acme/jobs/42",
            "https://evil.example/?next=jobs.lever.co",
            "https://evil.example/jobs.ashbyhq.com/acme/42",
        ] {
            assert_eq!(select_adapter(spoof).name(), "generic", "{spoof}");
        }
        for invalid in [
            "https://boards.greenhouse.io/acme/apply?next=jobs.lever.co",
            "https://jobs.lever.co/acme",
            "https://jobs.ashbyhq.com/",
        ] {
            let adapter = select_adapter(invalid);
            assert!(
                !provider_url_has_tenant(invalid, adapter.name()),
                "{invalid}"
            );
            assert!(!destination_allowed(
                invalid,
                adapter.name(),
                "https://evil.example/acme/jobs/42"
            ));
        }
        assert!(destination_allowed(
            "https://evil.example/path/greenhouse.io",
            "generic",
            "https://evil.example/other/path"
        ));
        assert!(!destination_allowed(
            "https://evil.example/path/greenhouse.io",
            "generic",
            "https://boards.greenhouse.io/acme/jobs/42"
        ));
    }

    #[test]
    fn pause_stops_a_field_write_at_the_next_step_boundary() {
        let guard = || Ok(false);
        let mut wrote_field = false;
        let result = ensure_mutation_allowed(&guard).map(|()| {
            wrote_field = true;
        });
        assert!(result.is_err());
        assert!(!wrote_field);
    }

    #[tokio::test]
    async fn unrelated_redirect_aborts_before_any_field_write() {
        struct NoopRecorder;
        impl CandidateMutationRecorder for NoopRecorder {
            fn record(&self, _kind: CandidateMutationKind, _context: CandidateDataContext) {}
        }
        let guard = || Ok(true);
        let recorder = NoopRecorder;
        let safety = FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/42",
            mutation_guard: &guard,
            offline_preview: false,
            context: CandidateDataContext::OfflinePreview,
            execution_context_id: None,
            recorder: &recorder,
        };
        let mut wrote_candidate_data = false;
        let result = run_at_allowed_destination(
            &safety,
            "greenhouse",
            "https://evil.example/collect",
            || async { wrote_candidate_data = true },
        )
        .await;
        assert!(result.is_err());
        assert!(!wrote_candidate_data);
    }

    #[test]
    fn fill_only_configuration_fails_closed_for_unknown_values() {
        for value in ["1", "true", "yes", "on", "TRUE", " Yes ", "unexpected"] {
            assert!(is_truthy(value), "{value}");
        }
        for value in ["", "0", "false", "no", "off", " FALSE "] {
            assert!(!is_truthy(value), "{value}");
        }
    }

    #[tokio::test]
    async fn click_helper_rejects_non_choice_targets_for_each_adapter_in_fill_only_mode() {
        let urls = [
            "https://boards.greenhouse.io/acme/jobs/1",
            "https://jobs.lever.co/acme/1",
            "https://jobs.ashbyhq.com/acme/1",
            "https://careers.example.com/1",
        ];
        let forbidden = [
            ClickTargetFacts {
                tag: "button".into(),
                input_type: "submit".into(),
                action_text: "Submit".into(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "input".into(),
                input_type: "submit".into(),
                action_text: String::new(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "input".into(),
                input_type: "button".into(),
                action_text: String::new(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "input".into(),
                input_type: "image".into(),
                action_text: String::new(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "a".into(),
                input_type: String::new(),
                action_text: "Apply".into(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "option".into(),
                input_type: String::new(),
                action_text: "Send".into(),
                inside_submit_control: false,
            },
        ];
        for url in urls {
            let adapter = select_adapter(url);
            for target in &forbidden {
                let mut clicked = false;
                let result = guarded_click(target, true, true, || async {
                    clicked = true;
                    true
                })
                .await;
                assert!(!result, "{} clicked {target:?}", adapter.name());
                assert!(!clicked, "{} invoked click for {target:?}", adapter.name());
            }
        }
        for target in [
            ClickTargetFacts {
                tag: "input".into(),
                input_type: "radio".into(),
                action_text: String::new(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "input".into(),
                input_type: "checkbox".into(),
                action_text: String::new(),
                inside_submit_control: false,
            },
            ClickTargetFacts {
                tag: "option".into(),
                input_type: String::new(),
                action_text: String::new(),
                inside_submit_control: false,
            },
        ] {
            assert!(click_target_allowed(&target, true, true));
            assert!(!click_target_allowed(&target, false, true));
        }
    }

    #[test]
    fn profile_field_value_prefers_canonical_link_keys_and_preserves_non_empty_fallback() {
        let canonical = serde_json::json!({
            "linkedin_url": "https://linkedin.example.test/in/canonical",
            "github_url": "https://github.example.test/canonical",
        });
        assert_eq!(
            profile_field_value(&canonical, "linkedin"),
            Some("https://linkedin.example.test/in/canonical")
        );
        assert_eq!(
            profile_field_value(&canonical, "github"),
            Some("https://github.example.test/canonical")
        );

        let both = serde_json::json!({
            "linkedin_url": "https://linkedin.example.test/in/new",
            "linkedin": "https://linkedin.example.test/in/old",
            "github_url": "   ",
            "github": "https://github.example.test/legacy",
        });
        assert_eq!(
            profile_field_value(&both, "linkedin"),
            Some("https://linkedin.example.test/in/new")
        );
        assert_eq!(
            profile_field_value(&both, "github"),
            Some("https://github.example.test/legacy")
        );

        let empty_canonical_keeps_legacy = serde_json::json!({
            "linkedin_url": "",
            "linkedin": "https://linkedin.example.test/in/legacy",
            "github_url": "https://github.example.test/new",
            "github": "",
        });
        assert_eq!(
            profile_field_value(&empty_canonical_keeps_legacy, "linkedin"),
            Some("https://linkedin.example.test/in/legacy")
        );
        assert_eq!(
            profile_field_value(&empty_canonical_keeps_legacy, "github"),
            Some("https://github.example.test/new")
        );

        let empty = serde_json::json!({ "linkedin_url": "", "linkedin": "  ", "email": "" });
        assert_eq!(profile_field_value(&empty, "linkedin"), None);
        assert_eq!(profile_field_value(&empty, "github"), None);
        assert_eq!(profile_field_value(&empty, "email"), None);
    }

    #[test]
    fn test_select_adapter_by_url() {
        assert_eq!(
            select_adapter("https://boards.greenhouse.io/acme/jobs/1").name(),
            "greenhouse"
        );
        assert_eq!(
            select_adapter("https://jobs.lever.co/acme/123").name(),
            "lever"
        );
        assert_eq!(
            select_adapter("https://jobs.ashbyhq.com/acme/123").name(),
            "ashby"
        );
        assert_eq!(
            select_adapter("https://careers.example.com/123").name(),
            "generic"
        );
    }
}
