use anyhow::{Context, Result};
use async_trait::async_trait;
use chromiumoxide::cdp::browser_protocol::dom::SetFileInputFilesParams;
use chromiumoxide::cdp::js_protocol::runtime::{EvaluateParams, ExecutionContextId};
use chromiumoxide::Page;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilledControl {
    pub key: String,
    #[serde(default)]
    pub control_indices: Vec<usize>,
    pub name: String,
    pub id: String,
    pub field_type: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterFillReport {
    pub adapter: String,
    pub filled_fields: Vec<String>,
    #[serde(skip_serializing, default)]
    pub filled_controls: Vec<FilledControl>,
    pub uploaded_cv: bool,
    pub submitted: bool,
    pub confirmation_text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawFilledControl {
    control_indices: Vec<usize>,
    name: String,
    id: String,
    field_type: String,
    value: String,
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

async fn upload_cv(
    page: &Page,
    cv_path: Option<&Path>,
    safety: &FillSafety<'_>,
    adapter: &str,
) -> Result<Option<FilledControl>> {
    ensure_destination(page, safety, adapter).await?;
    ensure_mutation_allowed(safety.mutation_guard)?;
    let Some(path) = cv_path.filter(|path| path.is_file()) else {
        return Ok(None);
    };
    let Ok(input) = page.find_element("input[type='file']").await else {
        return Ok(None);
    };
    ensure_destination(page, safety, adapter).await?;
    let current_url = page
        .url()
        .await?
        .context("browser returned no current URL")?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("cv.pdf")
        .to_string();
    let uploaded = run_at_allowed_destination(safety, adapter, &current_url, || async {
        candidate_mutation(safety, CandidateMutationKind::Upload, || async {
            let ok = page
                .execute(
                    SetFileInputFilesParams::builder()
                        .files([path.to_string_lossy().into_owned()])
                        .object_id(input.remote_object_id.clone())
                        .build()
                        .expect("file upload parameters are complete"),
                )
                .await
                .is_ok();
            if !ok {
                return Ok(None);
            }
            let Some(execution_context_id) = safety.execution_context_id else {
                return Ok(Some(FilledControl {
                    key: "cv".into(),
                    control_indices: Vec::new(),
                    name: String::new(),
                    id: String::new(),
                    field_type: "file".into(),
                    value: filename.clone(),
                }));
            };
            let mut params = EvaluateParams::new(
                r#"(() => {
                    const allControls = Array.from(document.querySelectorAll('input,textarea,select,[contenteditable="true"]'));
                    const fileInput = document.querySelector('input[type="file"]');
                    if (!fileInput) return null;
                    const idx = allControls.indexOf(fileInput);
                    return {
                        control_indices: idx >= 0 ? [idx] : [],
                        name: fileInput.getAttribute('name') || fileInput.id || '',
                        id: fileInput.id || '',
                        field_type: 'file',
                        value: ''
                    };
                })()"#,
            );
            params.context_id = Some(execution_context_id);
            params.return_by_value = Some(true);
            params.allow_unsafe_eval_blocked_by_csp = Some(true);
            let result = page.execute(params).await?;
            let parsed = match result.result.result.value {
                Some(Value::Null) | None => None,
                Some(raw) => serde_json::from_value::<RawFilledControl>(raw).ok(),
            };
            Ok(Some(match parsed {
                Some(control) => FilledControl {
                    key: "cv".into(),
                    control_indices: control.control_indices,
                    name: control.name,
                    id: control.id,
                    field_type: "file".into(),
                    value: filename.clone(),
                },
                None => FilledControl {
                    key: "cv".into(),
                    control_indices: Vec::new(),
                    name: String::new(),
                    id: String::new(),
                    field_type: "file".into(),
                    value: filename.clone(),
                },
            }))
        })
        .await
    })
    .await??;
    ensure_destination(page, safety, adapter).await?;
    Ok(uploaded)
}

async fn fill_selector(
    page: &Page,
    field_key: &str,
    selector: &str,
    value: &str,
    safety: &FillSafety<'_>,
    adapter: &str,
) -> Result<Option<FilledControl>> {
    ensure_destination(page, safety, adapter).await?;
    ensure_mutation_allowed(safety.mutation_guard)?;
    if value.trim().is_empty() {
        return Ok(None);
    }
    let selector = serde_json::to_string(selector).expect("string serialization cannot fail");
    let value = serde_json::to_string(value).expect("string serialization cannot fail");
    let expression = format!(
        "(()=>{{
            const reserved = (globalThis.__jaReservedControls ||= new WeakSet());
            const candidates = Array.from(document.querySelectorAll({selector}));
            const element = candidates.find((el) => !el.disabled && !el.readOnly && !reserved.has(el));
            if (!element) return null;
            const value = {value};
            const tag = element.tagName.toLowerCase();
            let selectedText = value;
            if (tag === 'input') {{
                if (['button', 'submit', 'image', 'reset', 'hidden', 'file', 'checkbox', 'radio'].includes(element.type.toLowerCase())) return null;
                const beforeVal = element.value;
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(element, value);
                const actual = (element.value || '').trim();
                const invalid = (element.validity && element.validity.badInput) || (typeof element.checkValidity === 'function' && !element.checkValidity());
                if (!actual || invalid) {{
                    if (element.value !== beforeVal) {{
                        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(element, beforeVal);
                    }}
                    return null;
                }}
                selectedText = actual;
            }} else if (tag === 'textarea') {{
                const beforeVal = element.value;
                Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(element, value);
                const actual = (element.value || '').trim();
                const invalid = typeof element.checkValidity === 'function' && !element.checkValidity();
                if (!actual || invalid) {{
                    if (element.value !== beforeVal) {{
                        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(element, beforeVal);
                    }}
                    return null;
                }}
                selectedText = actual;
            }} else if (tag === 'select') {{
                const opt = Array.from(element.options).find(option => option.value === value);
                if (!opt) return null;
                Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(element, value);
                selectedText = (opt.getAttribute('label') || opt.textContent || opt.label || opt.value || '').trim();
            }} else if (element.isContentEditable) {{
                element.textContent = value;
                const actual = (element.textContent || '').trim();
                if (!actual) return null;
                selectedText = actual;
            }} else {{
                return null;
            }}
            element.dispatchEvent(new Event('input', {{ bubbles: true }}));
            element.dispatchEvent(new Event('change', {{ bubbles: true }}));
            const allControls = Array.from(document.querySelectorAll('input,textarea,select,[contenteditable=\"true\"]'));
            const idx = allControls.indexOf(element);
            const fieldType = tag === 'input'
                ? (element.type || 'text').toLowerCase()
                : tag === 'select'
                    ? (element.multiple ? 'select-multiple' : 'select-one')
                    : tag === 'textarea'
                        ? 'textarea'
                        : 'contenteditable';
            return {{
                control_indices: idx >= 0 ? [idx] : [],
                name: element.getAttribute('name') || element.id || '',
                id: element.id || '',
                field_type: fieldType,
                value: selectedText
            }};
        }})()"
    );
    let current_url = page
        .url()
        .await?
        .context("browser returned no current URL")?;
    let filled = run_at_allowed_destination(safety, adapter, &current_url, || async {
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
            let parsed = match result.result.result.value {
                Some(Value::Null) | None => None,
                Some(raw) => Some(serde_json::from_value::<RawFilledControl>(raw)?),
            };
            Ok(parsed.map(|control| FilledControl {
                key: field_key.to_string(),
                control_indices: control.control_indices,
                name: control.name,
                id: control.id,
                field_type: control.field_type,
                value: control.value,
            }))
        })
        .await
    })
    .await??;
    ensure_destination(page, safety, adapter).await?;
    Ok(filled)
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct ClickTargetFacts {
    tag: String,
    input_type: String,
    action_text: String,
    inside_submit_control: bool,
}

#[cfg(test)]
fn click_target_allowed(
    target: &ClickTargetFacts,
    within_question: bool,
    _fill_only: bool,
) -> bool {
    let choice = target.tag == "option"
        || (target.tag == "input" && matches!(target.input_type.as_str(), "radio" | "checkbox"));
    let action_text = target.action_text.to_ascii_lowercase();
    let action_match = ["apply", "submit", "send"]
        .iter()
        .any(|action| action_text.contains(action));
    choice && within_question && !target.inside_submit_control && !action_match
}

#[cfg(test)]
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

pub(crate) fn normalize_exact_text(input: &str) -> String {
    let nfc = icu_normalizer::ComposingNormalizer::new_nfc().normalize(input);
    let mut collapsed = String::with_capacity(nfc.len());
    let mut prev_ws = true;
    for ch in nfc.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                collapsed.push(lc);
            }
            prev_ws = false;
        }
    }
    let mut text = collapsed.trim().to_string();
    loop {
        let before_len = text.len();
        for suffix in [
            "(required)",
            "[required]",
            "* required",
            ": required",
            "? required",
            "- required",
        ] {
            if let Some(stripped) = text.strip_suffix(suffix) {
                text = stripped.trim().to_string();
            }
        }
        let trimmed_end = text.trim_end_matches(['*', ':', '?']).trim();
        if trimmed_end.len() != text.len() {
            text = trimmed_end.to_string();
        }
        if text.len() == before_len {
            break;
        }
    }
    text
}

pub(crate) fn parse_site_field_id_key(key: &str) -> Option<(String, String)> {
    let trimmed = key.trim();
    let rest = trimmed
        .strip_prefix("field:")
        .or_else(|| trimmed.strip_prefix("FIELD:"))?;
    let (site, field_id) = rest.split_once(':')?;
    let site = site.trim().to_ascii_lowercase();
    let field_id = field_id.trim().to_string();
    if site.is_empty() || field_id.is_empty() || site.chars().any(char::is_whitespace) {
        return None;
    }
    Some((site, field_id))
}

fn canonical_approval_key(key: &str) -> String {
    if let Some((site, field_id)) = parse_site_field_id_key(key) {
        format!("field:{site}:{field_id}")
    } else {
        key.trim().to_lowercase()
    }
}

pub(crate) fn is_short_approval_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() || parse_site_field_id_key(trimmed).is_some() {
        return false;
    }
    !trimmed.chars().any(char::is_whitespace)
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ApprovedAnswerEntry {
    pub(crate) key: String,
    pub(crate) value: String,
    pub(crate) scope_rank: u8,
}

#[derive(Debug, Serialize)]
struct PreparedApprovedAnswer {
    key: String,
    normalized_question: String,
    site_field_id: Option<String>,
    value: String,
    scope_rank: u8,
}

pub(crate) fn extract_approved_answers(profile: &Value) -> Vec<ApprovedAnswerEntry> {
    let mut by_key: std::collections::BTreeMap<String, ApprovedAnswerEntry> =
        std::collections::BTreeMap::new();
    if let Some(arr) = profile
        .get("approved_answer_entries")
        .and_then(Value::as_array)
    {
        for item in arr {
            let Some(key_raw) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            let Some(val_raw) = item.get("value").and_then(Value::as_str) else {
                continue;
            };
            let key = canonical_approval_key(key_raw);
            let value = val_raw.trim().to_string();
            if key.is_empty() || value.is_empty() {
                continue;
            }
            let scope_rank = item
                .get("scope_rank")
                .and_then(Value::as_u64)
                .map(|r| r.min(u8::MAX as u64) as u8)
                .unwrap_or(1);
            match by_key.get(&key) {
                Some(existing) if existing.scope_rank >= scope_rank => {}
                _ => {
                    by_key.insert(
                        key.clone(),
                        ApprovedAnswerEntry {
                            key,
                            value,
                            scope_rank,
                        },
                    );
                }
            }
        }
    }
    if let Some(map) = profile.get("approved_answers").and_then(Value::as_object) {
        for (k, v) in map {
            let Some(val_raw) = v.as_str() else {
                continue;
            };
            let key = canonical_approval_key(k);
            let value = val_raw.trim().to_string();
            if key.is_empty() || value.is_empty() {
                continue;
            }
            by_key.entry(key.clone()).or_insert(ApprovedAnswerEntry {
                key,
                value,
                scope_rank: 1,
            });
        }
    }
    by_key.into_values().collect()
}

async fn fill_approved_answers(
    page: &Page,
    entries: &[ApprovedAnswerEntry],
    safety: &FillSafety<'_>,
    adapter: &str,
) -> Result<Vec<FilledControl>> {
    ensure_destination(page, safety, adapter).await?;
    ensure_mutation_allowed(safety.mutation_guard)?;
    let current_site = url::Url::parse(safety.expected_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    let prepared: Vec<PreparedApprovedAnswer> = entries
        .iter()
        .filter_map(|entry| {
            let val = entry.value.trim();
            if val.is_empty() {
                return None;
            }
            if let Some((site, field_id)) = parse_site_field_id_key(&entry.key) {
                if current_site.as_deref() == Some(site.as_str()) {
                    return Some(PreparedApprovedAnswer {
                        key: entry.key.clone(),
                        normalized_question: String::new(),
                        site_field_id: Some(field_id),
                        value: val.to_string(),
                        scope_rank: entry.scope_rank,
                    });
                }
                return None;
            }
            if is_short_approval_key(&entry.key) {
                return None;
            }
            let normalized_question = normalize_exact_text(&entry.key);
            if normalized_question.is_empty() {
                return None;
            }
            Some(PreparedApprovedAnswer {
                key: entry.key.clone(),
                normalized_question,
                site_field_id: None,
                value: val.to_string(),
                scope_rank: entry.scope_rank,
            })
        })
        .collect();
    let entries_json =
        serde_json::to_string(&prepared).expect("prepared entries serialization cannot fail");
    let expression = format!(
        r#"(()=>{{
            const entries = {entries_json};
            const filledSelects = (globalThis.__jaFilledSelects ||= new WeakSet());
            const reservedControls = (globalThis.__jaReservedControls ||= new WeakSet());
            const allControls = Array.from(document.querySelectorAll('input,textarea,select,[contenteditable="true"]'));

            const normText = (s) => {{
                let t = (s || '').normalize('NFC').toLowerCase().replace(/\s+/g, ' ').trim();
                let prev;
                do {{
                    prev = t;
                    t = t
                        .replace(/\s*(?:\(\s*required\s*\)|\[\s*required\s*\]|(?:[*?:]|-)\s*required)\s*$/i, '')
                        .replace(/[*?:]+\s*$/, '')
                        .trim();
                }} while (t !== prev);
                return t;
            }};
            const parseClearBool = (s) => {{
                const t = normText(s);
                if (t === 'yes' || t === 'true') return true;
                if (t === 'no' || t === 'false') return false;
                return null;
            }};
            const isVisibleNode = (node) => {{
                if (!node || node.nodeType !== 1) return false;
                if (node.closest('[hidden], [aria-hidden="true"]')) return false;
                const style = window.getComputedStyle(node);
                if (!style || style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                const rect = node.getBoundingClientRect();
                return rect.width > 0 || rect.height > 0;
            }};
            const visibleTextOf = (root) => {{
                if (!root || !isVisibleNode(root)) return '';
                const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
                const parts = [];
                let n;
                while ((n = walker.nextNode())) {{
                    if (n.parentElement && isVisibleNode(n.parentElement)) {{
                        const t = (n.nodeValue || '').trim();
                        if (t) parts.push(t);
                    }}
                }}
                return parts.join(' ').trim();
            }};
            const resolveAriaLabelledBy = (el) => {{
                const ids = (el.getAttribute('aria-labelledby') || '').trim().split(/\s+/).filter(Boolean);
                if (ids.length === 0) return {{ text: '', conflict: false }};
                const parts = [];
                for (const id of ids) {{
                    const nodes = Array.from(document.querySelectorAll('[id="' + CSS.escape(id) + '"]'));
                    if (nodes.length === 0) continue;
                    const visibleTexts = [];
                    let sawHidden = false;
                    for (const node of nodes) {{
                        if (!isVisibleNode(node)) {{
                            sawHidden = true;
                        }} else {{
                            const vt = visibleTextOf(node);
                            if (vt) visibleTexts.push(vt);
                        }}
                    }}
                    if (sawHidden) return {{ text: '', conflict: true }};
                    const uniq = new Set(visibleTexts.map(normText).filter(Boolean));
                    if (uniq.size > 1) return {{ text: '', conflict: true }};
                    if (visibleTexts.length > 0) parts.push(visibleTexts[0]);
                }}
                return {{ text: parts.join(' ').trim(), conflict: false }};
            }};
            const elementLabel = (el) => {{
                const candidates = [];
                if (el.labels && el.labels.length > 0) {{
                    const visibleParts = [];
                    for (const lb of el.labels) {{
                        if (!isVisibleNode(lb)) return '';
                        const txt = visibleTextOf(lb);
                        if (txt) visibleParts.push(txt);
                    }}
                    if (visibleParts.length > 0) candidates.push(visibleParts.join(' '));
                }} else {{
                    const wrap = el.closest('label');
                    if (wrap) {{
                        if (!isVisibleNode(wrap)) return '';
                        const txt = visibleTextOf(wrap);
                        if (txt) candidates.push(txt);
                    }}
                }}
                const lby = resolveAriaLabelledBy(el);
                if (lby.conflict) return '';
                if (lby.text) candidates.push(lby.text);
                const aria = (el.getAttribute('aria-label') || '').trim();
                if (aria) candidates.push(aria);
                const uniq = new Set(candidates.map(normText).filter(Boolean));
                if (uniq.size !== 1) return '';
                return candidates[0];
            }};
            const groupContext = (el) => {{
                const candidates = [];
                const fs = el.closest('fieldset');
                if (fs) {{
                    const legend = fs.querySelector('legend');
                    if (legend) {{
                        if (!isVisibleNode(legend)) return '';
                        const txt = visibleTextOf(legend);
                        if (txt) candidates.push(txt);
                    }}
                }}
                const rg = el.closest('[role="radiogroup"], [role="group"]');
                if (rg) {{
                    const lby = resolveAriaLabelledBy(rg);
                    if (lby.conflict) return '';
                    if (lby.text) candidates.push(lby.text);
                    const aria = (rg.getAttribute('aria-label') || '').trim();
                    if (aria) candidates.push(aria);
                }}
                const uniq = new Set(candidates.map(normText).filter(Boolean));
                if (uniq.size !== 1) return '';
                return candidates[0];
            }};
            const matchesControl = (entry, controlIds, questionText) => {{
                if (entry.site_field_id) {{
                    return controlIds.some((id) => id === entry.site_field_id);
                }}
                if (!entry.normalized_question) return false;
                return Boolean(questionText) && normText(questionText) === entry.normalized_question;
            }};
            const findMatchingOption = (options, answer) => {{
                const target = normText(answer);
                if (!target) return null;
                const matches = options.filter((entry) =>
                    entry.labels.some((lbl) => normText(lbl) === target)
                );
                return matches.length === 1 ? matches[0].item : null;
            }};
            const dispatch = (el) => {{
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            }};
            const isActionControl = (el) => {{
                if (el.disabled || el.readOnly) return true;
                if (el.closest('button, a, [role="button"]')) return true;
                return false;
            }};
            const controlTypeOf = (el) => {{
                const tag = el.tagName.toLowerCase();
                if (tag === 'input') return (el.type || 'text').toLowerCase();
                if (tag === 'select') return el.multiple ? 'select-multiple' : 'select-one';
                if (tag === 'textarea') return 'textarea';
                return 'contenteditable';
            }};
            const recordResult = (key, elements, primaryEl, selectedText) => {{
                const indices = elements
                    .map((el) => allControls.indexOf(el))
                    .filter((idx) => idx >= 0);
                return {{
                    key,
                    control_indices: indices,
                    name: primaryEl.getAttribute('name') || primaryEl.id || '',
                    id: primaryEl.id || '',
                    field_type: controlTypeOf(primaryEl),
                    value: (selectedText || '').trim()
                }};
            }};

            const controls = [];
            const formKeys = new WeakMap();
            let formSeq = 0;
            const formKeyOf = (el) => {{
                if (!el.form) return 'f0';
                if (!formKeys.has(el.form)) formKeys.set(el.form, 'f' + (++formSeq));
                return formKeys.get(el.form);
            }};
            const containerKeys = new WeakMap();
            let containerSeq = 0;
            const containerKeyOf = (el, sel) => {{
                const c = el.closest(sel);
                if (!c) return 'c0';
                if (!containerKeys.has(c)) containerKeys.set(c, 'c' + (++containerSeq));
                return containerKeys.get(c);
            }};

            // 1. Select dropdowns
            const isPlaceholderOption = (opt) =>
                !opt || opt.disabled || (opt.value || '').trim() === '' || /^(select|choose|--|please\b)/i.test((opt.textContent || '').trim());
            const allSelects = [];
            for (const sel of document.querySelectorAll('select')) {{
                if (isActionControl(sel)) continue;
                allSelects.push(sel);
                const controlIds = sel.id ? [sel.id] : [];
                const questionText = elementLabel(sel) || groupContext(sel);
                const cur = sel.selectedIndex >= 0 ? sel.options[sel.selectedIndex] : null;
                const hasPlaceholder = Array.from(sel.options).some(isPlaceholderOption);
                const alreadyFilled = Boolean(cur && !isPlaceholderOption(cur) && (hasPlaceholder || cur.defaultSelected || sel.selectedIndex > 0 || filledSelects.has(sel)));
                controls.push({{
                    uid: controls.length,
                    kind: 'select',
                    elements: [sel],
                    controlIds,
                    questionText,
                    alreadyFilled,
                    apply: (proposal) => {{
                        const selectable = Array.from(sel.options).filter((opt) => !isPlaceholderOption(opt));
                        const match = findMatchingOption(
                            selectable.map((opt) => ({{
                                item: opt,
                                labels: opt.getAttribute('label') ? [opt.label] : [opt.textContent, opt.label]
                            }})),
                            proposal.entry.value
                        );
                        if (!match) return null;
                        const matchingValCount = Array.from(sel.options).filter(
                            (opt) => !opt.disabled && opt.value === match.value
                        ).length;
                        if (matchingValCount !== 1) return null;
                        const prevIdx = sel.selectedIndex;
                        Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(sel, match.value);
                        const actualOpt = sel.selectedIndex >= 0 ? sel.options[sel.selectedIndex] : null;
                        if (actualOpt !== match) {{
                            sel.selectedIndex = prevIdx;
                            return null;
                        }}
                        filledSelects.add(sel);
                        dispatch(sel);
                        const selectedText = (actualOpt.getAttribute('label') || actualOpt.textContent || actualOpt.label || actualOpt.value || '').trim();
                        return recordResult(proposal.entry.key, [sel], sel, selectedText);
                    }}
                }});
            }}

            // 2. Radio button groups (scoped by form + name; reject names split across legends)
            const radioGroups = new Map();
            const radioGroupContainers = new Map();
            let anonRadioIdx = 0;
            for (const radio of document.querySelectorAll('input[type="radio"]')) {{
                if (isActionControl(radio)) continue;
                const fKey = formKeyOf(radio);
                const cKey = containerKeyOf(radio, 'fieldset, [role="radiogroup"]');
                const gkey = radio.name
                    ? (fKey + ':name:' + radio.name)
                    : (cKey !== 'c0' ? (fKey + ':grp:' + cKey) : ('single:' + (++anonRadioIdx)));
                if (!radioGroups.has(gkey)) {{
                    radioGroups.set(gkey, []);
                    radioGroupContainers.set(gkey, new Set());
                }}
                radioGroups.get(gkey).push(radio);
                radioGroupContainers.get(gkey).add(cKey);
            }}
            for (const [gkey, group] of radioGroups.entries()) {{
                if (radioGroupContainers.get(gkey).size > 1) continue;
                const controlIds = group.map((r) => r.id).filter(Boolean);
                const questionText = groupContext(group[0]);
                const alreadyFilled = group.some((r) => r.checked);
                controls.push({{
                    uid: controls.length,
                    kind: 'radio-group',
                    elements: group,
                    controlIds,
                    questionText,
                    alreadyFilled,
                    apply: (proposal) => {{
                        const target = findMatchingOption(
                            group.map((r) => ({{
                                item: r,
                                labels: [elementLabel(r)]
                            }})),
                            proposal.entry.value
                        );
                        if (!target) return null;
                        target.checked = true;
                        dispatch(target);
                        if (!target.checked) return null;
                        const selectedText = (elementLabel(target) || proposal.entry.value).trim();
                        return recordResult(proposal.entry.key, group, target, selectedText);
                    }}
                }});
            }}

            // 3. Checkboxes (groups scoped by form + fieldset/group + name; boolean only on standalone)
            const checkboxes = Array.from(document.querySelectorAll('input[type="checkbox"]'))
                .filter((cb) => !isActionControl(cb));
            const cbGroups = new Map();
            let anonCbIdx = 0;
            for (const cb of checkboxes) {{
                const fKey = formKeyOf(cb);
                const cKey = containerKeyOf(cb, 'fieldset, [role="group"]');
                const gkey = cb.name
                    ? (fKey + ':' + cKey + ':name:' + cb.name)
                    : (cKey !== 'c0' ? (fKey + ':cbgrp:' + cKey) : ('cbsingle:' + (++anonCbIdx)));
                if (!cbGroups.has(gkey)) cbGroups.set(gkey, []);
                cbGroups.get(gkey).push(cb);
            }}
            for (const group of cbGroups.values()) {{
                if (group.length > 1) {{
                    const groupCtrl = {{
                        uid: controls.length,
                        kind: 'checkbox-group',
                        elements: group,
                        controlIds: [],
                        questionText: groupContext(group[0]),
                        alreadyFilled: group.some((c) => c.checked),
                        apply: (proposal, directProposalsByCb) => {{
                            const target = findMatchingOption(
                                group.map((c) => ({{
                                    item: c,
                                    labels: [elementLabel(c)]
                                }})),
                                proposal.entry.value
                            );
                            if (!target || target.checked) return null;
                            const directList = directProposalsByCb.get(target);
                            if (directList && directList.length > 0) {{
                                const maxDirectScope = Math.max(...directList.map((p) => p.scopeRank));
                                if (maxDirectScope >= proposal.scopeRank) {{
                                    const topDirect = directList.filter((p) => p.scopeRank === maxDirectScope);
                                    const allowsCheck = topDirect.every((p) => parseClearBool(p.entry.value) === true);
                                    if (!allowsCheck) return null;
                                }}
                            }}
                            target.checked = true;
                            dispatch(target);
                            if (!target.checked) return null;
                            const selectedText = (elementLabel(target) || proposal.entry.value).trim();
                            return recordResult(proposal.entry.key, [target], target, selectedText);
                        }}
                    }};
                    controls.push(groupCtrl);
                    for (const cb of group) {{
                        controls.push({{
                            uid: controls.length,
                            kind: 'checkbox-member',
                            parentGroupUid: groupCtrl.uid,
                            elements: [cb],
                            controlIds: cb.id ? [cb.id] : [],
                            questionText: elementLabel(cb),
                            alreadyFilled: Boolean(cb.checked),
                            apply: (proposal) => {{
                                const b = parseClearBool(proposal.entry.value);
                                if (b === true) {{
                                    cb.checked = true;
                                    dispatch(cb);
                                    if (!cb.checked) return null;
                                    const selectedText = (elementLabel(cb) || proposal.entry.value).trim();
                                    return recordResult(proposal.entry.key, [cb], cb, selectedText);
                                }}
                                if (b === false && !cb.required) {{
                                    return recordResult(proposal.entry.key, [cb], cb, proposal.entry.value);
                                }}
                                return null;
                            }}
                        }});
                    }}
                }} else {{
                    const cb = group[0];
                    controls.push({{
                        uid: controls.length,
                        kind: 'checkbox-single',
                        elements: [cb],
                        controlIds: cb.id ? [cb.id] : [],
                        questionText: elementLabel(cb) || groupContext(cb),
                        alreadyFilled: Boolean(cb.checked),
                        apply: (proposal) => {{
                            const b = parseClearBool(proposal.entry.value);
                            if (b === true) {{
                                cb.checked = true;
                                dispatch(cb);
                                if (!cb.checked) return null;
                                return recordResult(proposal.entry.key, [cb], cb, proposal.entry.value);
                            }}
                            if (b === false && !cb.required) {{
                                return recordResult(proposal.entry.key, [cb], cb, proposal.entry.value);
                            }}
                            return null;
                        }}
                    }});
                }}
            }}

            // 4. Text, number, date, email, textarea, and contenteditable inputs
            const forbiddenInputTypes = new Set(['button', 'submit', 'image', 'reset', 'hidden', 'file', 'password', 'checkbox', 'radio']);
            for (const el of document.querySelectorAll('input, textarea, [contenteditable="true"]')) {{
                if (isActionControl(el)) continue;
                const tag = el.tagName.toLowerCase();
                if (tag === 'input' && forbiddenInputTypes.has((el.type || 'text').toLowerCase())) continue;
                const existing = (tag === 'input' || tag === 'textarea')
                    ? (el.value || '').trim()
                    : (el.textContent || '').trim();
                controls.push({{
                    uid: controls.length,
                    kind: 'text',
                    elements: [el],
                    controlIds: el.id ? [el.id] : [],
                    questionText: elementLabel(el) || groupContext(el),
                    alreadyFilled: existing.length > 0,
                    apply: (proposal) => {{
                        const answer = proposal.entry.value;
                        let actual = '';
                        if (tag === 'input') {{
                            const beforeVal = el.value;
                            if ((el.type || '').toLowerCase() === 'number' && !Number.isFinite(Number(answer))) return null;
                            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, answer);
                            actual = (el.value || '').trim();
                            const invalid = (el.validity && el.validity.badInput) || (typeof el.checkValidity === 'function' && !el.checkValidity());
                            if (!actual || actual === beforeVal || invalid) {{
                                if (el.value !== beforeVal) {{
                                    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, beforeVal);
                                }}
                                return null;
                            }}
                        }} else if (tag === 'textarea') {{
                            const beforeVal = el.value;
                            Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, answer);
                            actual = (el.value || '').trim();
                            const invalid = typeof el.checkValidity === 'function' && !el.checkValidity();
                            if (!actual || invalid) {{
                                if (el.value !== beforeVal) {{
                                    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, beforeVal);
                                }}
                                return null;
                            }}
                        }} else if (el.isContentEditable) {{
                            el.textContent = answer;
                            actual = (el.textContent || '').trim();
                            if (!actual) return null;
                        }} else {{
                            return null;
                        }}
                        dispatch(el);
                        return recordResult(proposal.entry.key, [el], el, actual);
                    }}
                }});
            }}

            // Exact-match-only resolution at the question-control level first.
            const proposalsByControl = new Map();
            const directProposalsByCb = new WeakMap();
            const pushProposal = (ctrl, proposal) => {{
                if (!proposalsByControl.has(ctrl.uid)) {{
                    proposalsByControl.set(ctrl.uid, []);
                }}
                proposalsByControl.get(ctrl.uid).push(proposal);
                if (ctrl.kind === 'checkbox-member') {{
                    const cb = ctrl.elements[0];
                    if (!directProposalsByCb.has(cb)) directProposalsByCb.set(cb, []);
                    directProposalsByCb.get(cb).push(proposal);
                }}
            }};
            for (const entry of entries) {{
                const matched = [];
                for (const ctrl of controls) {{
                    if (matchesControl(entry, ctrl.controlIds, ctrl.questionText)) {{
                        matched.push(ctrl);
                    }}
                }}
                if (matched.length === 0) continue;
                if (matched.length > 1) {{
                    for (const ctrl of matched) {{
                        for (const el of ctrl.elements || []) reservedControls.add(el);
                    }}
                    continue;
                }}
                pushProposal(matched[0], {{
                    entry,
                    scopeRank: entry.scope_rank || 1
                }});
            }}

            const effectiveValueKey = (ctrl, p) => {{
                if (ctrl.kind === 'checkbox-single' || ctrl.kind === 'checkbox-member') {{
                    const b = parseClearBool(p.entry.value);
                    return b === true ? '__check__' : b === false ? '__uncheck__' : '__raw__:' + p.entry.value.trim();
                }}
                if (ctrl.kind === 'text') {{
                    return p.entry.value.trim();
                }}
                return normText(p.entry.value);
            }};

            const results = [];
            for (const ctrl of controls) {{
                const proposals = proposalsByControl.get(ctrl.uid);
                if (!proposals || proposals.length === 0) continue;
                for (const el of ctrl.elements || []) reservedControls.add(el);
                const maxScope = Math.max(...proposals.map((p) => p.scopeRank));
                const topScope = proposals.filter((p) => p.scopeRank === maxScope);
                const distinctValues = new Set(topScope.map((p) => effectiveValueKey(ctrl, p)));
                if (distinctValues.size > 1) continue;
                if (ctrl.alreadyFilled) continue;
                if (ctrl.kind === 'checkbox-member') {{
                    const groupProposals = proposalsByControl.get(ctrl.parentGroupUid);
                    if (groupProposals && groupProposals.length > 0) {{
                        const maxGroupScope = Math.max(...groupProposals.map((p) => p.scopeRank));
                        if (maxGroupScope > maxScope) continue;
                    }}
                }}
                const applied = ctrl.apply(topScope[0], directProposalsByCb);
                if (applied) results.push(applied);
            }}

            // Clear implicit browser-defaulted first option on unmatched placeholderless selects.
            for (const sel of allSelects) {{
                if (filledSelects.has(sel)) continue;
                const hasPlaceholder = Array.from(sel.options).some(isPlaceholderOption);
                if (!hasPlaceholder && sel.selectedIndex === 0 && sel.options[0] && !sel.options[0].defaultSelected) {{
                    sel.selectedIndex = -1;
                }}
            }}
            return results;
        }})()"#
    );
    let current_url = page
        .url()
        .await?
        .context("browser returned no current URL")?;
    #[derive(Debug, Deserialize)]
    struct RawKeyedFilledControl {
        key: String,
        control_indices: Vec<usize>,
        name: String,
        id: String,
        field_type: String,
        value: String,
    }
    let filled = run_at_allowed_destination(safety, adapter, &current_url, || async {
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
                "trusted offline screening fill script failed in its isolated world"
            );
            let parsed: Vec<RawKeyedFilledControl> = match result.result.result.value {
                Some(Value::Null) | None => Vec::new(),
                Some(raw) => serde_json::from_value(raw)?,
            };
            Ok(parsed
                .into_iter()
                .map(|control| FilledControl {
                    key: control.key,
                    control_indices: control.control_indices,
                    name: control.name,
                    id: control.id,
                    field_type: control.field_type,
                    value: control.value,
                })
                .collect::<Vec<_>>())
        })
        .await
    })
    .await??;
    ensure_destination(page, safety, adapter).await?;
    Ok(filled)
}

async fn fill_semantic_fields(
    page: &Page,
    safety: &FillSafety<'_>,
    adapter: &str,
    profile: &Value,
    cover_letter: &str,
    selectors: &[(&str, &str)],
) -> Result<(Vec<String>, Vec<FilledControl>)> {
    let mut filled = Vec::new();
    let mut controls = Vec::new();
    let all_approved = extract_approved_answers(profile);
    for control in fill_approved_answers(page, &all_approved, safety, adapter).await? {
        if !filled.iter().any(|k| k == &control.key) {
            filled.push(control.key.clone());
        }
        controls.push(control);
    }
    for &(field_key, sel) in selectors {
        let val = if field_key == "cover_letter" {
            cover_letter
        } else {
            profile
                .get(field_key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
        };
        if let Some(control) = fill_selector(page, field_key, sel, val, safety, adapter).await? {
            filled.push(field_key.to_string());
            controls.push(control);
        }
    }
    Ok((filled, controls))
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
        let (filled, mut filled_controls) = fill_semantic_fields(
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
                (
                    "linkedin",
                    "input[autocomplete='url'], input[name*='linkedin']",
                ),
                ("cover_letter", "textarea[name*='cover']"),
            ],
        )
        .await?;
        let uploaded_cv_control = upload_cv(page, cv_path, safety, self.name()).await?;
        let uploaded_cv = uploaded_cv_control.is_some();
        if let Some(control) = uploaded_cv_control {
            filled_controls.push(control);
        }
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            filled_controls,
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
        let (filled, mut filled_controls) = fill_semantic_fields(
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
        let uploaded_cv_control = upload_cv(page, cv_path, safety, self.name()).await?;
        let uploaded_cv = uploaded_cv_control.is_some();
        if let Some(control) = uploaded_cv_control {
            filled_controls.push(control);
        }
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            filled_controls,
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
        let (filled, mut filled_controls) = fill_semantic_fields(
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
                ("linkedin", "input[placeholder*='LinkedIn']"),
                (
                    "cover_letter",
                    "textarea[name*='cover'], textarea[id*='cover'], textarea[placeholder*='Cover'], textarea[aria-label*='Cover']",
                ),
            ],
        )
        .await?;
        let uploaded_cv_control = upload_cv(page, cv_path, safety, self.name()).await?;
        let uploaded_cv = uploaded_cv_control.is_some();
        if let Some(control) = uploaded_cv_control {
            filled_controls.push(control);
        }
        let _ = submit;
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            filled_controls,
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
        let (filled, mut filled_controls) = fill_semantic_fields(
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
                ("linkedin", "input[name*='linkedin']"),
                (
                    "cover_letter",
                    "textarea[name*='cover'], textarea[id*='cover']",
                ),
            ],
        )
        .await?;
        let uploaded_cv_control = upload_cv(page, cv_path, safety, self.name()).await?;
        let uploaded_cv = uploaded_cv_control.is_some();
        if let Some(control) = uploaded_cv_control {
            filled_controls.push(control);
        }
        Ok(AdapterFillReport {
            adapter: self.name().into(),
            filled_fields: filled,
            filled_controls,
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

    #[test]
    fn exact_question_normalization_and_short_key_detection() {
        assert_eq!(
            normalize_exact_text("  Will you require  visa sponsorship? * "),
            "will you require visa sponsorship"
        );
        assert_eq!(
            normalize_exact_text("Work authorization (required):"),
            "work authorization"
        );
        assert_eq!(
            normalize_exact_text("Is visa sponsorship required?"),
            "is visa sponsorship required"
        );
        // Unicode NFC: decomposed e + combining acute == composed é
        assert_eq!(
            normalize_exact_text("Re\u{0301}sume\u{0301}:"),
            normalize_exact_text("R\u{00e9}sum\u{00e9}?")
        );
        assert!(is_short_approval_key("sponsorship_required"));
        assert!(is_short_approval_key("work-auth"));
        assert!(is_short_approval_key("authorized"));
        assert!(is_short_approval_key("first_name"));
        assert!(!is_short_approval_key("Will you require visa sponsorship?"));
        assert!(!is_short_approval_key(
            "field:boards.greenhouse.io:VisaHolder"
        ));
        assert_eq!(
            parse_site_field_id_key("field:boards.greenhouse.io:VisaHolder"),
            Some(("boards.greenhouse.io".to_string(), "VisaHolder".to_string()))
        );

        let profile = serde_json::json!({
            "approved_answers": {
                "sponsorship_required": " No ",
                "empty_val": "   ",
                "Work authorization?": "Yes"
            }
        });
        assert_eq!(
            extract_approved_answers(&profile),
            vec![
                ApprovedAnswerEntry {
                    key: "sponsorship_required".to_string(),
                    value: "No".to_string(),
                    scope_rank: 1,
                },
                ApprovedAnswerEntry {
                    key: "work authorization?".to_string(),
                    value: "Yes".to_string(),
                    scope_rank: 1,
                },
            ]
        );
    }
}
