use crate::adapters::{
    destination_allowed, fill_only_enabled, provider_url_has_tenant, select_adapter,
    CandidateDataContext, CandidateMutationKind, CandidateMutationRecorder, FillSafety,
    WorkerPaused,
};
use crate::auth_manager::get_default_profile_dir;
use crate::network_security::{
    clear_job_egress_allowlist, configured_proxy_port, ensure_proxy_listening,
    set_job_egress_allowlist, validate_browser_url,
};
use crate::ntfy::dispatch_outbox;
use ammonia::Builder as HtmlSanitizer;
use anyhow::{Context, Result};
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::dom::{GetDocumentParams, GetOuterHtmlParams};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams,
};
use chromiumoxide::cdp::browser_protocol::network::{
    BlockPattern, ErrorReason, SetBlockedUrLsParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
    AddScriptToEvaluateOnNewDocumentParams, CreateIsolatedWorldParams, SetDocumentContentParams,
};
use chromiumoxide::cdp::browser_protocol::target::{
    CloseTargetParams, EventAttachedToTarget, GetTargetsParams, SetAutoAttachParams, TargetId,
    TargetInfo,
};
use chromiumoxide::cdp::js_protocol::runtime::RunIfWaitingForDebuggerParams;
use chromiumoxide::page::ScreenshotParams;
use futures_util::StreamExt;
use job_applier_core::db::{get_application, load_candidate_profile};
use job_applier_core::locks::ProfileOwnershipLock;
use job_applier_core::queue::{
    claim_next_job, clear_worker_browser_snapshot, complete_worker_job, heartbeat_job,
    publish_worker_browser_snapshot, record_event, redact_error_message,
    release_job_after_launch_failure, renew_quiesced_job, set_runtime_pause, transition_job_state,
    worker_runtime_paused, AutomationJob,
};
use job_applier_core::sync::{safe_artifact_file, safe_artifact_folder};
use job_applier_core::utils::{
    get_project_root, now_utc_str, parse_app_folder_info, persisted_cv_path,
    require_matching_artifact_url,
};
use job_applier_ops::disk_guard::enforce_disk_pressure_guard;
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tracing::{error, info, warn};

const MAX_CONSECUTIVE_WORKER_FAILURES: usize = 3;

#[derive(Debug)]
struct BrowserLaunchError(anyhow::Error);

impl std::fmt::Display for BrowserLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for BrowserLaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

struct EgressAllowlistGuard;

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl std::ops::Deref for AbortOnDrop {
    type Target = tokio::task::JoinHandle<()>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Drop for EgressAllowlistGuard {
    fn drop(&mut self) {
        clear_job_egress_allowlist();
    }
}

fn completed_job_state(fill_only: bool) -> &'static str {
    if fill_only {
        "skipped"
    } else {
        "needs_review"
    }
}

fn effective_fill_only(_submit_requested: bool, _configured_fill_only: bool) -> bool {
    true
}

async fn clear_snapshot_only_after_exit_is_confirmed<F, C>(
    confirm_exit: F,
    clear_snapshot: C,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
    C: FnOnce() -> Result<()>,
{
    confirm_exit.await?;
    clear_snapshot()
}

fn close_grace_deadline(close_failed: bool, now: tokio::time::Instant) -> tokio::time::Instant {
    if close_failed {
        now
    } else {
        now + Duration::from_secs(10)
    }
}

async fn close_browser_and_confirm_exit(
    browser: &mut Browser,
    handler_task: &tokio::task::JoinHandle<()>,
) -> Result<()> {
    let close_error = browser.close().await.err();
    handler_task.abort();
    let deadline = close_grace_deadline(close_error.is_some(), tokio::time::Instant::now());
    let exit_confirmed = loop {
        if browser.try_wait()?.is_some() {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            if close_error.is_some() {
                warn!("Chromium CDP close failed; terminating the owned process immediately");
            } else {
                warn!("Chromium did not exit after CDP close; terminating the owned process");
            }
            match browser.kill().await {
                Some(result) => result?,
                None => break false,
            }
            break true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    anyhow::ensure!(exit_confirmed, "Chromium process exit was not confirmed");
    if let Some(error) = close_error {
        warn!(%error, "Chromium CDP close request failed after process exit was confirmed");
    }
    Ok(())
}

async fn abort_browser_watchers(
    _browser: &mut Browser,
    _handler_task: &tokio::task::JoinHandle<()>,
    target_guard_task: &tokio::task::JoinHandle<()>,
    _job: &AutomationJob,
    _custom_db_path: Option<&Path>,
) -> Result<()> {
    target_guard_task.abort();
    Ok(())
}

async fn install_unguarded_target_denylist(
    browser: &Browser,
    page: &chromiumoxide::Page,
    violation: Arc<Mutex<Option<String>>>,
) -> Result<(
    UnboundedReceiver<Arc<EventAttachedToTarget>>,
    tokio::task::JoinHandle<()>,
)> {
    let mut events = browser.event_listener::<EventAttachedToTarget>().await?;
    let mut page_events = page.event_listener::<EventAttachedToTarget>().await?;
    let params = SetAutoAttachParams::builder()
        .auto_attach(true)
        .wait_for_debugger_on_start(true)
        .flatten(true)
        .build()
        .map_err(anyhow::Error::msg)?;
    browser.execute(params.clone()).await?;
    page.execute(params).await?;

    let page = page.clone();
    let (sender, receiver) = unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                event = events.next() => event,
                event = page_events.next() => event,
            };
            let Some(event) = event else { break };
            if &event.target_info.target_id == page.target_id() {
                if event.waiting_for_debugger
                    && page
                        .execute(RunIfWaitingForDebuggerParams::default())
                        .await
                        .is_err()
                {
                    *violation.lock().unwrap() =
                        Some("main browser target could not be resumed".into());
                    break;
                }
            } else if sender.send(event).is_err() {
                break;
            }
        }
    });
    Ok((receiver, task))
}

async fn close_unguarded_target_with<F>(
    reason: String,
    violation: &Arc<Mutex<Option<String>>>,
    close: F,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    *violation.lock().unwrap() = Some(reason);
    close.await
}

fn is_browser_owned_target(target: &TargetInfo) -> bool {
    matches!(target.r#type.as_str(), "browser" | "browser_ui")
        || target.url.starts_with("chrome://")
        || target.url.starts_with("chrome-untrusted://")
}

/// Targets that cannot do work outside the request policy, so they do not
/// reject the job:
/// - Chrome's own start-up targets, which exist before the guard is installed.
///   A target that the page opens is always paused first.
/// - Paused iframes. Chromium reports a blocked cross-site iframe as a new
///   target. It never runs, because nothing resumes it. Do not close it:
///   `Target.closeTarget` on an iframe closes the complete job page.
fn is_contained_target(event: &EventAttachedToTarget) -> bool {
    if event.waiting_for_debugger {
        event.target_info.r#type == "iframe"
    } else {
        is_browser_owned_target(&event.target_info)
    }
}

async fn close_unguarded_target(
    browser: &Browser,
    event: Arc<EventAttachedToTarget>,
    violation: &Arc<Mutex<Option<String>>>,
) -> Result<()> {
    if is_contained_target(&event) {
        return Ok(());
    }
    let reason = format!(
        "unguarded browser target: type={}, url={}",
        event.target_info.r#type, event.target_info.url
    );
    close_unguarded_target_with(reason, violation, async {
        browser
            .execute(CloseTargetParams::new(event.target_info.target_id.clone()))
            .await?;
        Ok(())
    })
    .await
}

async fn close_unguarded_targets(
    browser: &Browser,
    targets: &mut UnboundedReceiver<Arc<EventAttachedToTarget>>,
    violation: &Arc<Mutex<Option<String>>>,
) -> Result<()> {
    while let Ok(event) = targets.try_recv() {
        close_unguarded_target(browser, event, violation).await?;
    }
    Ok(())
}

async fn goto_with_target_denylist(
    browser: &Browser,
    page: &chromiumoxide::Page,
    url: &str,
    targets: &mut UnboundedReceiver<Arc<EventAttachedToTarget>>,
    violation: &Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let navigation = page.goto(url);
    tokio::pin!(navigation);
    loop {
        tokio::select! {
            result = &mut navigation => {
                result?;
                return Ok(());
            }
            target = targets.recv(), if !targets.is_closed() => {
                if let Some(target) = target {
                    close_unguarded_target(browser, target, violation).await?;
                }
            }
        }
    }
}

fn is_submit_endpoint(target_url: &str) -> bool {
    let Ok(url) = url::Url::parse(target_url) else {
        return false;
    };
    let submit_segments = ["apply", "apply_now", "submit", "submit_application"];
    url.path_segments().is_some_and(|mut segments| {
        segments.any(|segment| submit_segments.contains(&segment.to_ascii_lowercase().as_str()))
    }) || url.query_pairs().any(|(key, _)| {
        matches!(
            key.to_ascii_lowercase().as_str(),
            "apply" | "submit" | "submit_application"
        )
    })
}

fn is_blocked_submission_request(method: &str, target_url: &str) -> bool {
    !matches!(method, "GET" | "HEAD") || (method == "GET" && is_submit_endpoint(target_url))
}

fn request_allowed_for_job(
    expected_url: &str,
    adapter: &str,
    resource_type: Option<&str>,
    method: &str,
    has_post_data: Option<bool>,
    target_url: &str,
) -> bool {
    if is_blocked_submission_request(method, target_url)
        || has_post_data == Some(true)
        || resource_type == Some("EventSource")
    {
        return false;
    }
    match resource_type {
        Some("Image" | "Stylesheet" | "Font" | "Media" | "Script") => {
            crate::adapters::request_destination_allowed(expected_url, adapter, target_url)
        }
        Some("Document" | "Iframe" | "XHR" | "Fetch" | "Ping") => {
            destination_allowed(expected_url, adapter, target_url)
        }
        _ => false,
    }
}

/// The policy blocks every request that `request_allowed_for_job` refuses. Only
/// some of them also reject the job: the page tried to leave the job
/// destination, or something tried to submit. A blocked subresource, such as a
/// favicon, font, tracker or embedded frame, cannot do either.
fn blocked_request_rejects_job(
    is_main_frame: bool,
    resource_type: &str,
    method: &str,
    has_post_data: Option<bool>,
    target_url: &str,
) -> bool {
    let is_document = resource_type == "Document";
    let is_static = matches!(
        resource_type,
        "Image" | "Stylesheet" | "Font" | "Media" | "Script"
    );
    let sends_data = !matches!(method, "GET" | "HEAD") || has_post_data == Some(true);
    (is_document && (is_main_frame || sends_data)) || (!is_static && is_submit_endpoint(target_url))
}

/// Host and path of a blocked URL. Queries of trackers can hold identifiers.
fn url_without_query(target_url: &str) -> String {
    target_url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn form_submit_guard_script() -> &'static str {
    r#"(()=>{window.addEventListener('submit',event=>{event.preventDefault();event.stopImmediatePropagation()},true);for(const name of ['submit','requestSubmit'])Object.defineProperty(HTMLFormElement.prototype,name,{value:function(){},writable:false,configurable:false});Object.defineProperty(navigator,'sendBeacon',{value:function(){return false},writable:false,configurable:false})})();"#
}

fn transport_policy_script(_expected_url: &str, _adapter: &str) -> String {
    r#"(()=>{for(const name of ["WebSocket","WebTransport","EventSource","Worker","SharedWorker"])if(window[name])Object.defineProperty(window,name,{value:class{constructor(){throw new DOMException("Transport or worker blocked by job policy","SecurityError")}},writable:false,configurable:false});for(const name of ["RTCPeerConnection","webkitRTCPeerConnection"])if(window[name])Object.defineProperty(window,name,{value:class{constructor(){throw new DOMException("WebRTC is blocked by job policy","SecurityError")}},writable:false,configurable:false})})();"#.into()
}

async fn install_transport_policy(
    page: &chromiumoxide::Page,
    expected_url: &str,
    adapter: &str,
) -> Result<()> {
    page.execute(AddScriptToEvaluateOnNewDocumentParams::new(
        transport_policy_script(expected_url, adapter),
    ))
    .await?;
    page.execute(AddScriptToEvaluateOnNewDocumentParams::new(
        form_submit_guard_script(),
    ))
    .await?;
    Ok(())
}

struct RequestPolicyAudit<'a> {
    job_id: &'a str,
    app_id: &'a str,
    custom_db_path: Option<&'a Path>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct PreviewField {
    label: String,
    #[serde(default)]
    question_text: String,
    name: String,
    field_type: String,
    required: bool,
}

#[derive(Debug, Deserialize)]
struct OfflineSnapshot {
    html: String,
    fields: Vec<PreviewField>,
}

#[derive(Debug, Serialize)]
struct PreviewFieldProposal<'a> {
    name: &'a str,
    label: &'a str,
    field_type: &'a str,
    required: bool,
    proposed_value: Option<String>,
    matched_confidence: &'static str,
}

struct NoopCandidateMutationRecorder;

impl CandidateMutationRecorder for NoopCandidateMutationRecorder {
    fn record(&self, _kind: CandidateMutationKind, _context: CandidateDataContext) {}
}

static NOOP_CANDIDATE_MUTATION_RECORDER: NoopCandidateMutationRecorder =
    NoopCandidateMutationRecorder;

const SAFE_SNAPSHOT_ELEMENTS: &[&str] = &[
    "a",
    "article",
    "aside",
    "b",
    "blockquote",
    "br",
    "button",
    "caption",
    "code",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "em",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "i",
    "input",
    "label",
    "legend",
    "li",
    "main",
    "ol",
    "optgroup",
    "option",
    "p",
    "pre",
    "section",
    "select",
    "small",
    "span",
    "strong",
    "summary",
    "table",
    "tbody",
    "td",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "tr",
    "u",
    "ul",
];

fn snapshot_fields(html: &str) -> Result<Vec<PreviewField>> {
    let document = Html::parse_document(html);
    let selector = Selector::parse("input,textarea,select,[contenteditable=\"true\"]")
        .map_err(|error| anyhow::anyhow!("invalid offline form selector: {error}"))?;
    let labels = Selector::parse("label")
        .map_err(|error| anyhow::anyhow!("invalid offline label selector: {error}"))?;
    let legends = Selector::parse("legend")
        .map_err(|error| anyhow::anyhow!("invalid offline legend selector: {error}"))?;
    Ok(document
        .select(&selector)
        .map(|field| {
            let id = field.attr("id");
            let group_legend = field
                .ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .find(|ancestor| ancestor.value().name() == "fieldset")
                .and_then(|fieldset| {
                    fieldset
                        .select(&legends)
                        .map(|legend| legend.text().collect::<String>().trim().to_owned())
                        .find(|text| !text.is_empty())
                })
                .or_else(|| {
                    field
                        .ancestors()
                        .filter_map(scraper::ElementRef::wrap)
                        .find(|ancestor| {
                            matches!(ancestor.attr("role"), Some("radiogroup" | "group"))
                        })
                        .and_then(|group| group.attr("aria-label").map(str::to_owned))
                        .map(|text| text.trim().to_owned())
                        .filter(|text| !text.is_empty())
                });
            let label = field
                .attr("aria-label")
                .map(str::to_owned)
                .or_else(|| {
                    id.and_then(|field_id| {
                        document
                            .select(&labels)
                            .filter(|label| {
                                label.attr("for") == Some(field_id)
                                    || label
                                        .descendent_elements()
                                        .any(|descendant| descendant.attr("id") == Some(field_id))
                            })
                            .map(|label| label.text().collect::<String>().trim().to_owned())
                            .find(|label| !label.is_empty())
                    })
                })
                .or_else(|| {
                    field
                        .ancestors()
                        .filter_map(scraper::ElementRef::wrap)
                        .find(|ancestor| ancestor.value().name() == "label")
                        .map(|label| label.text().collect::<String>().trim().to_owned())
                        .filter(|text| !text.is_empty())
                })
                .or_else(|| group_legend.clone())
                .unwrap_or_default();
            let tag = field.value().name();
            let field_type = match tag {
                "input" => field.attr("type").unwrap_or("text").to_owned(),
                "select" if field.attr("multiple").is_some() => "select-multiple".into(),
                "select" => "select-one".into(),
                "textarea" => "textarea".into(),
                _ => "contenteditable".into(),
            };
            let question_text = if field_type == "radio" {
                group_legend.unwrap_or_else(|| label.clone())
            } else if !label.is_empty() {
                label.clone()
            } else {
                group_legend.unwrap_or_default()
            };
            PreviewField {
                label,
                question_text,
                name: field.attr("name").or(id).unwrap_or_default().to_owned(),
                field_type,
                required: field.attr("required").is_some(),
            }
        })
        .collect())
}

fn sanitize_snapshot_html(raw: &str) -> Result<OfflineSnapshot> {
    let tag_attributes = HashMap::from([
        (
            "input",
            HashSet::from([
                "accept",
                "autocomplete",
                "disabled",
                "form",
                "max",
                "maxlength",
                "min",
                "minlength",
                "multiple",
                "name",
                "placeholder",
                "pattern",
                "readonly",
                "required",
                "type",
            ]),
        ),
        ("label", HashSet::from(["for"])),
        ("option", HashSet::from(["disabled", "label", "value"])),
        (
            "select",
            HashSet::from(["disabled", "form", "multiple", "name", "required", "size"]),
        ),
        (
            "textarea",
            HashSet::from([
                "cols",
                "disabled",
                "form",
                "maxlength",
                "minlength",
                "name",
                "placeholder",
                "readonly",
                "required",
                "rows",
                "wrap",
            ]),
        ),
    ]);
    let generic_attributes = [
        "class",
        "contenteditable",
        "id",
        "lang",
        "role",
        "title",
        "tabindex",
        "aria-label",
        "aria-labelledby",
        "aria-describedby",
        "aria-required",
        "aria-invalid",
        "aria-hidden",
        "aria-expanded",
        "aria-controls",
    ]
    .into_iter()
    .collect();
    let clean_content_tags = [
        "audio", "base", "embed", "frame", "iframe", "img", "link", "math", "meta", "noscript",
        "object", "portal", "script", "source", "style", "svg", "template", "track", "video",
    ]
    .into_iter()
    .collect();
    let clean = HtmlSanitizer::default()
        .tags(SAFE_SNAPSHOT_ELEMENTS.iter().copied().collect())
        .clean_content_tags(clean_content_tags)
        .tag_attributes(tag_attributes)
        .generic_attributes(generic_attributes)
        .clean(raw)
        .to_string();
    let clean = Regex::new(r"(?is)(<textarea\b[^>]*>).*?</textarea\s*>")?
        .replace_all(&clean, "$1</textarea>")
        .into_owned();
    let document = Html::parse_document(&clean);
    let body = document
        .root_element()
        .descendent_elements()
        .find(|element| element.value().name() == "body")
        .context("live-page DOM has no body element")?;
    let body_html = body.inner_html();
    let fields = snapshot_fields(&body_html)?;
    let html = format!(
        "<!doctype html><html><head><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'none'; connect-src 'none'; img-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none'; style-src 'unsafe-inline'\"></head><body>{body_html}</body></html>"
    );
    Ok(OfflineSnapshot { html, fields })
}

async fn capture_offline_snapshot(page: &chromiumoxide::Page) -> Result<OfflineSnapshot> {
    let document = page
        .execute(GetDocumentParams::builder().depth(1).build())
        .await?;
    let markup = page
        .execute(
            GetOuterHtmlParams::builder()
                .node_id(document.result.root.node_id)
                .build(),
        )
        .await?;
    sanitize_snapshot_html(&markup.result.outer_html)
}

fn offline_request_allowed(_method: &str, _target_url: &str) -> bool {
    false
}

async fn install_offline_request_blocker(
    page: &chromiumoxide::Page,
    violation: Arc<Mutex<Option<String>>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut events = page.event_listener::<EventRequestPaused>().await?;
    page.execute(
        SetBlockedUrLsParams::builder()
            .url_patterns([
                BlockPattern::new("ws://*", true),
                BlockPattern::new("wss://*", true),
                BlockPattern::new("webtransport://*", true),
            ])
            .build(),
    )
    .await?;
    page.execute(EnableParams::builder().build()).await?;
    let page = page.clone();
    Ok(tokio::spawn(async move {
        while let Some(event) = events.next().await {
            if offline_request_allowed(&event.request.method, &event.request.url) {
                if page
                    .execute(ContinueRequestParams::new(event.request_id.clone()))
                    .await
                    .is_err()
                {
                    break;
                }
            } else {
                *violation.lock().unwrap() = Some(event.request.url.clone());
                if page
                    .execute(FailRequestParams::new(
                        event.request_id.clone(),
                        ErrorReason::BlockedByClient,
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }))
}

fn write_offline_preview_artifacts(
    app_folder: &Path,
    screenshot: &[u8],
    report: &Value,
) -> Result<()> {
    std::fs::create_dir_all(app_folder)?;
    std::fs::write(
        safe_artifact_file(app_folder, "submission_fill_only.png")?,
        screenshot,
    )?;
    std::fs::write(
        safe_artifact_file(app_folder, "offline_fill_preview.json")?,
        serde_json::to_vec_pretty(report)?,
    )?;
    Ok(())
}

fn proposal_value(
    key: &str,
    profile: &Value,
    cover_letter: &str,
    cv_path: Option<&Path>,
) -> Option<String> {
    match key {
        "cover_letter" => Some(cover_letter.to_owned()).filter(|value| !value.is_empty()),
        "full_name" => {
            let first = profile.get("first_name")?.as_str().unwrap_or_default();
            let last = profile.get("last_name")?.as_str().unwrap_or_default();
            Some(format!("{first} {last}").trim().to_owned()).filter(|value| !value.is_empty())
        }
        "cv" => cv_path
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned()),
        "first_name" | "last_name" | "email" | "phone" | "linkedin" | "github" => profile
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned),
        _ => profile
            .get("approved_answers")
            .and_then(|answers| answers.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                profile
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
            })
            .map(str::to_owned),
    }
}

fn field_matches_key(field: &PreviewField, key: &str) -> bool {
    let raw = format!("{} {}", field.name, field.label);
    let haystack = raw
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect::<String>();
    let aliases: &[&str] = match key {
        "first_name" => &["firstname", "givenname"],
        "last_name" => &["lastname", "familyname", "surname"],
        "full_name" => &["fullname", "name"],
        "email" => &["email"],
        "phone" => &["phone", "mobile"],
        "linkedin" => &["linkedin"],
        "github" => &["github"],
        "cover_letter" => &["coverletter", "comments"],
        _ => {
            if crate::adapters::is_short_approval_key(key) {
                return false;
            }
            let question = if field.question_text.is_empty() {
                &field.label
            } else {
                &field.question_text
            };
            let normalized_question = crate::adapters::normalize_exact_text(question);
            let normalized_key = crate::adapters::normalize_exact_text(key);
            return !normalized_question.is_empty() && normalized_question == normalized_key;
        }
    };
    aliases.iter().any(|needle| haystack.contains(needle))
}

fn build_preview_report(
    job_url: &str,
    profile: &Value,
    cover_letter: &str,
    cv_path: Option<&Path>,
    snapshot: &OfflineSnapshot,
    fill: &crate::adapters::AdapterFillReport,
) -> Result<Value> {
    let use_recorded_controls = !fill.filled_controls.is_empty();
    let has_recorded_cv_control = fill
        .filled_controls
        .iter()
        .any(|control| control.field_type == "file" && !control.control_indices.is_empty());
    let fields = snapshot
        .fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let proposal = if field.field_type == "file" {
                if has_recorded_cv_control {
                    fill.filled_controls
                        .iter()
                        .find(|control| control.control_indices.contains(&index))
                        .map(|control| control.value.clone())
                        .filter(|value| !value.trim().is_empty())
                } else if fill.uploaded_cv {
                    proposal_value("cv", profile, cover_letter, cv_path)
                } else {
                    None
                }
            } else if use_recorded_controls {
                fill.filled_controls
                    .iter()
                    .find(|control| control.control_indices.contains(&index))
                    .map(|control| control.value.clone())
                    .filter(|value| !value.trim().is_empty())
            } else {
                fill.filled_fields
                    .iter()
                    .find(|key| field_matches_key(field, key))
                    .and_then(|key| proposal_value(key, profile, cover_letter, cv_path))
            };
            PreviewFieldProposal {
                name: &field.name,
                label: &field.label,
                field_type: &field.field_type,
                required: field.required,
                matched_confidence: if proposal.is_some() { "high" } else { "none" },
                proposed_value: proposal,
            }
        })
        .collect::<Vec<_>>();
    let unanswered_questions = snapshot
        .fields
        .iter()
        .zip(fields.iter())
        .filter(|(_, proposal)| {
            proposal.proposed_value.is_none()
                && !matches!(
                    proposal.field_type,
                    "hidden" | "submit" | "button" | "reset" | "image"
                )
        })
        .map(|(source, proposal)| {
            let question_text = if source.question_text.is_empty() {
                source.label.as_str()
            } else {
                source.question_text.as_str()
            };
            serde_json::json!({
                "name": proposal.name,
                "label": proposal.label,
                "question_text": question_text,
                "type": proposal.field_type,
                "required": proposal.required
            })
        })
        .collect::<Vec<_>>();
    let approvals_needing_exact_question = crate::adapters::extract_approved_answers(profile)
        .into_iter()
        .filter(|entry| crate::adapters::is_short_approval_key(&entry.key))
        .map(|entry| {
            serde_json::json!({
                "key": entry.key,
                "status": "needs the exact question"
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({
        "generated_at": now_utc_str(),
        "job_url": job_url,
        "adapter": fill.adapter,
        "filled_fields": fill.filled_fields,
        "cv_uploaded_offline": fill.uploaded_cv,
        "submitted": false,
        "fields": fields,
        "unanswered_questions": unanswered_questions,
        "approvals_needing_exact_question": approvals_needing_exact_question
    }))
}

async fn install_request_policy(
    page: &chromiumoxide::Page,
    expected_url: &str,
    adapter: &str,
    audit: RequestPolicyAudit<'_>,
    violation: Arc<Mutex<Option<String>>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut events = page.event_listener::<EventRequestPaused>().await?;
    page.execute(
        SetBlockedUrLsParams::builder()
            .url_patterns([
                BlockPattern::new("ws://*", true),
                BlockPattern::new("wss://*", true),
                BlockPattern::new("webtransport://*", true),
            ])
            .build(),
    )
    .await?;
    page.execute(EnableParams::builder().build()).await?;
    let page = page.clone();
    let expected_url = expected_url.to_string();
    let adapter = adapter.to_string();
    let job_id = audit.job_id.to_string();
    let app_id = audit.app_id.to_string();
    let custom_db_path = audit.custom_db_path.map(Path::to_path_buf);
    let main_frame_id = page.target_id().inner().clone();
    Ok(tokio::spawn(async move {
        let mut recorded_blocks = HashSet::new();
        while let Some(event) = events.next().await {
            let method = event.request.method.as_str();
            let resource_type = event.resource_type.as_ref();
            let allowed = request_allowed_for_job(
                &expected_url,
                &adapter,
                Some(resource_type),
                method,
                event.request.has_post_data,
                &event.request.url,
            );
            let result = if allowed {
                page.execute(ContinueRequestParams::new(event.request_id.clone()))
                    .await
                    .map(|_| ())
            } else {
                let rejects_job = blocked_request_rejects_job(
                    event.frame_id.inner() == &main_frame_id,
                    resource_type,
                    method,
                    event.request.has_post_data,
                    &event.request.url,
                );
                if rejects_job {
                    *violation.lock().unwrap() = Some(event.request.url.clone());
                    if is_blocked_submission_request(method, &event.request.url) {
                        let details =
                            serde_json::json!({"method": method, "url": event.request.url});
                        if record_event(
                            Some(&job_id),
                            Some(&app_id),
                            "blocked_submit_attempt",
                            "WARN",
                            "blocked_submit_attempt",
                            "Blocked a browser submission request under the Rust fill-only policy.",
                            Some(&details),
                            custom_db_path.as_deref(),
                        )
                        .is_err()
                        {
                            *violation.lock().unwrap() =
                                Some("blocked submission audit event could not be recorded".into());
                        }
                    }
                } else {
                    let host = url::Url::parse(&event.request.url)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_owned))
                        .unwrap_or_else(|| "an unknown host".into());
                    // One event for each host and type: a page can repeat a tracker request often.
                    if recorded_blocks.insert((host.clone(), resource_type.to_owned())) {
                        let details = serde_json::json!({
                            "method": method,
                            "resource_type": resource_type,
                            "url": url_without_query(&event.request.url),
                        });
                        if let Err(error) = record_event(
                            Some(&job_id),
                            Some(&app_id),
                            "request_blocked",
                            "INFO",
                            "request_blocked",
                            &format!(
                                "Blocked a {resource_type} request to {host}; the job continues."
                            ),
                            Some(&details),
                            custom_db_path.as_deref(),
                        ) {
                            warn!(%error, %job_id, "Could not record a blocked browser request");
                        }
                    }
                }
                page.execute(FailRequestParams::new(
                    event.request_id.clone(),
                    ErrorReason::BlockedByClient,
                ))
                .await
                .map(|_| ())
            };
            if result.is_err() {
                *violation.lock().unwrap() = Some("request interception command failed".into());
                break;
            }
        }
    }))
}

struct OfflinePreviewInput<'a> {
    live_page: &'a chromiumoxide::Page,
    app_folder: &'a Path,
    job_url: &'a str,
    profile: &'a Value,
    cv_path: Option<&'a Path>,
    cover_letter: &'a str,
    job: &'a AutomationJob,
    worker_id: &'a str,
    custom_db_path: Option<&'a Path>,
    mutation_guard: &'a (dyn Fn() -> Result<bool> + Send + Sync),
}

fn offline_chromium_args() -> &'static [(&'static str, Option<&'static str>)] {
    &[
        ("proxy-server", Some("http://127.0.0.1:1")),
        ("proxy-bypass-list", Some("<-loopback>")),
        ("host-resolver-rules", Some("MAP * ~NOTFOUND")),
        (
            "force-webrtc-ip-handling-policy",
            Some("disable_non_proxied_udp"),
        ),
        ("disable-features", Some("WebTransport,DnsOverHttps")),
        ("disable-background-networking", None),
        ("disable-extensions", None),
        ("disable-service-worker", None),
    ]
}

fn offline_browser_config(profile_dir: &Path) -> Result<BrowserConfig> {
    let mut builder = BrowserConfig::builder()
        .user_data_dir(profile_dir)
        .no_sandbox()
        .new_headless_mode()
        .respect_https_errors()
        .surface_invalid_messages();
    for &(key, value) in offline_chromium_args() {
        builder = match value {
            Some(val) => builder.arg((key, val)),
            None => builder.arg(key),
        };
    }
    builder
        .build()
        .map_err(|error| anyhow::anyhow!("offline BrowserConfig build failed: {error}"))
}

fn live_chromium_args() -> &'static [(&'static str, Option<&'static str>)] {
    &[
        (
            "force-webrtc-ip-handling-policy",
            Some("disable_non_proxied_udp"),
        ),
        (
            "disable-features",
            Some("WebTransport,ServiceWorker,WebSocketStream,DnsOverHttps"),
        ),
        ("disable-service-worker", None),
        ("disable-background-networking", None),
        ("disable-extensions", None),
    ]
}

fn live_browser_config(
    profile_dir: &Path,
    proxy_port: u16,
    display_backend: Option<&str>,
    x11_display: Option<&str>,
) -> Result<BrowserConfig> {
    live_browser_config_with_executable(profile_dir, proxy_port, display_backend, x11_display, None)
}

fn live_browser_config_with_executable(
    profile_dir: &Path,
    proxy_port: u16,
    display_backend: Option<&str>,
    x11_display: Option<&str>,
    executable: Option<&Path>,
) -> Result<BrowserConfig> {
    let mut builder = BrowserConfig::builder()
        .user_data_dir(profile_dir)
        .no_sandbox()
        .respect_https_errors()
        .surface_invalid_messages();
    if let Some(path) = executable {
        builder = builder.chrome_executable(path);
    }
    for &(key, value) in live_chromium_args() {
        builder = match value {
            Some(val) => builder.arg((key, val)),
            None => builder.arg(key),
        };
    }
    for (key, value) in crate::auth_manager::protected_chromium_arg_pairs(proxy_port) {
        builder = builder.arg((key, value.as_str()));
    }
    if display_backend == Some("wayland") {
        builder = builder
            .with_head()
            .arg(("ozone-platform", "wayland"))
            .window_size(1920, 1080);
    } else if x11_display.is_some_and(|val| !val.is_empty()) {
        builder = builder.with_head();
    } else {
        builder = builder.new_headless_mode();
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("BrowserConfig build failed: {e}"))
}

fn offline_baseline_allowed_target_ids(
    targets: &[TargetInfo],
    page_target_id: &TargetId,
) -> HashSet<TargetId> {
    let mut allowed_ids = HashSet::from([page_target_id.clone()]);
    allowed_ids.extend(
        targets
            .iter()
            .filter(|target| is_browser_owned_target(target))
            .map(|target| target.target_id.clone()),
    );
    allowed_ids
}

fn offline_startup_newtab_ids(targets: &[TargetInfo]) -> Vec<TargetId> {
    targets
        .iter()
        .filter(|target| target.r#type == "page" && target.url.starts_with("chrome://newtab"))
        .map(|target| target.target_id.clone())
        .collect()
}

fn offline_targets_to_deny<'a>(
    targets: &'a [TargetInfo],
    allowed_ids: &HashSet<TargetId>,
) -> Vec<&'a TargetInfo> {
    targets
        .iter()
        .filter(|target| !allowed_ids.contains(&target.target_id))
        .collect()
}

async fn poll_offline_targets(
    browser: &Browser,
    allowed_ids: &HashSet<TargetId>,
    violation: &Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let targets = browser
        .execute(GetTargetsParams::default())
        .await?
        .result
        .target_infos;
    let denied = offline_targets_to_deny(&targets, allowed_ids);
    if denied.is_empty() {
        return Ok(());
    }
    let mut close_error = None;
    for target in denied {
        *violation.lock().unwrap() = Some(format!(
            "offline preview target poll denied target: type={}, url={}",
            target.r#type, target.url
        ));
        if let Err(error) = browser
            .execute(CloseTargetParams::new(target.target_id.clone()))
            .await
        {
            // Another target guard or browser shutdown already closed this target.
            if !error.to_string().contains("No target with given id found") {
                close_error = Some(error);
            }
        }
    }
    if let Some(error) = close_error {
        *violation.lock().unwrap() = Some("offline target poll could not close a target".into());
        return Err(error.into());
    }
    let reason = violation
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "offline target poll closed an unexpected target".into());
    anyhow::bail!("{reason}")
}

async fn install_offline_target_guard(
    browser: &Browser,
    page: &chromiumoxide::Page,
    violation: Arc<Mutex<Option<String>>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let params = SetAutoAttachParams::builder()
        .auto_attach(true)
        .wait_for_debugger_on_start(true)
        .flatten(true)
        .build()
        .map_err(anyhow::Error::msg)?;
    let browser_url = browser.websocket_address().clone();
    let page_for_task = page.clone();
    let page_target_id = page.target_id().clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<std::result::Result<(), String>>();
    let task = tokio::spawn(async move {
        let (browser, mut handler) = match Browser::connect(browser_url).await {
            Ok(browser) => browser,
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
        };
        let handler_task = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(cause) = event {
                    error!(%cause, "offline target-control Chromium handler failed");
                    break;
                }
            }
        });
        let mut page_events = match page_for_task
            .event_listener::<EventAttachedToTarget>()
            .await
        {
            Ok(events) => events,
            Err(error) => {
                handler_task.abort();
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
        };
        if ready_tx.send(Ok(())).is_err() {
            handler_task.abort();
            return;
        }
        while let Some(event) = page_events.next().await {
            if event.target_info.target_id == page_target_id {
                if event.waiting_for_debugger
                    && page_for_task
                        .execute(RunIfWaitingForDebuggerParams::default())
                        .await
                        .is_err()
                {
                    *violation.lock().unwrap() =
                        Some("offline page target could not be resumed".into());
                    break;
                }
            } else {
                let reason = format!(
                    "offline preview denied attached target: type={}, url={}",
                    event.target_info.r#type, event.target_info.url
                );
                *violation.lock().unwrap() = Some(reason);
                if browser
                    .execute(CloseTargetParams::new(event.target_info.target_id.clone()))
                    .await
                    .is_err()
                {
                    *violation.lock().unwrap() =
                        Some("offline attached target could not be closed".into());
                    break;
                }
            }
        }
        handler_task.abort();
    });
    ready_rx
        .await
        .context("offline target guard task stopped before subscribing")?
        .map_err(anyhow::Error::msg)?;
    page.execute(params).await?;
    Ok(task)
}

struct OfflinePreviewSession {
    browser: Browser,
    handler_task: tokio::task::JoinHandle<()>,
    policy_task: tokio::task::JoinHandle<()>,
    target_guard_task: tokio::task::JoinHandle<()>,
    allowed_target_ids: HashSet<TargetId>,
    page: chromiumoxide::Page,
    execution_context_id: chromiumoxide::cdp::js_protocol::runtime::ExecutionContextId,
    violation: Arc<Mutex<Option<String>>>,
    _profile: tempfile::TempDir,
}

impl OfflinePreviewSession {
    async fn launch(html: String) -> Result<Self> {
        let profile = tempfile::tempdir()?;
        let config = offline_browser_config(profile.path())?;
        let (mut browser, mut handler) = Browser::launch(config)
            .await
            .context("launching isolated offline-preview Chromium")?;
        let handler_task = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(cause) = event {
                    error!(%cause, "offline-preview Chromium handler failed");
                    break;
                }
            }
        });
        let page = match browser.new_page("about:blank").await {
            Ok(page) => page,
            Err(error) => {
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                return Err(error.into());
            }
        };
        let violation = Arc::new(Mutex::new(None));
        let target_guard_task =
            match install_offline_target_guard(&browser, &page, violation.clone()).await {
                Ok(task) => task,
                Err(error) => {
                    close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                    return Err(error);
                }
            };
        let policy_task = match install_offline_request_blocker(&page, violation.clone()).await {
            Ok(task) => task,
            Err(error) => {
                target_guard_task.abort();
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                return Err(error);
            }
        };
        let targets = match browser.execute(GetTargetsParams::default()).await {
            Ok(targets) => targets.result.target_infos,
            Err(error) => {
                policy_task.abort();
                target_guard_task.abort();
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                return Err(error.into());
            }
        };
        let allowed_target_ids = offline_baseline_allowed_target_ids(&targets, page.target_id());
        let startup_newtabs = offline_startup_newtab_ids(&targets);
        if let Err(error) = poll_offline_targets(&browser, &allowed_target_ids, &violation).await {
            policy_task.abort();
            target_guard_task.abort();
            close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
            return Err(error);
        }
        for target_id in startup_newtabs {
            if let Err(error) = browser.execute(CloseTargetParams::new(target_id)).await {
                policy_task.abort();
                target_guard_task.abort();
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                return Err(error.into());
            }
        }
        let frame_id = match page.mainframe().await {
            Ok(Some(frame_id)) => frame_id,
            Ok(None) => {
                policy_task.abort();
                target_guard_task.abort();
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                anyhow::bail!("offline preview page has no main frame");
            }
            Err(error) => {
                policy_task.abort();
                target_guard_task.abort();
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                return Err(error.into());
            }
        };
        if let Err(error) = page
            .execute(SetDocumentContentParams::new(frame_id.clone(), html))
            .await
        {
            policy_task.abort();
            target_guard_task.abort();
            close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
            return Err(error.into());
        }
        if let Err(error) = poll_offline_targets(&browser, &allowed_target_ids, &violation).await {
            policy_task.abort();
            target_guard_task.abort();
            close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
            return Err(error);
        }
        let execution_context_id = match page
            .execute(
                CreateIsolatedWorldParams::builder()
                    .frame_id(frame_id)
                    .world_name("job-applier-offline-filler")
                    .build()
                    .map_err(anyhow::Error::msg)?,
            )
            .await
        {
            Ok(result) => result.result.execution_context_id,
            Err(error) => {
                policy_task.abort();
                target_guard_task.abort();
                close_browser_and_confirm_exit(&mut browser, &handler_task).await?;
                return Err(error.into());
            }
        };
        Ok(Self {
            browser,
            handler_task,
            policy_task,
            target_guard_task,
            allowed_target_ids,
            page,
            execution_context_id,
            violation,
            _profile: profile,
        })
    }

    async fn check_targets(&self) -> Result<()> {
        poll_offline_targets(&self.browser, &self.allowed_target_ids, &self.violation).await
    }

    async fn close(&mut self) -> Result<()> {
        let target_check = self.check_targets().await;
        self.policy_task.abort();
        self.target_guard_task.abort();
        close_browser_and_confirm_exit(&mut self.browser, &self.handler_task).await?;
        target_check?;
        if let Some(target) = self.violation.lock().unwrap().clone() {
            anyhow::bail!("offline preview policy violation: {target}");
        }
        Ok(())
    }
}

fn resolve_snapshot_url(live_url: Option<&str>, fallback_job_url: &str) -> String {
    live_url
        .map(str::trim)
        .filter(|url| !url.is_empty() && *url != "about:blank")
        .unwrap_or(fallback_job_url)
        .to_string()
}

fn profile_with_fresh_approved_answers(
    base_profile: &Value,
    job_id: &str,
    custom_db_path: Option<&Path>,
) -> Value {
    let mut fresh = base_profile.clone();
    if let Some(obj) = fresh.as_object_mut() {
        obj.remove("approved_answers");
        obj.remove("approved_answer_entries");
    }
    if let Ok(approved) =
        job_applier_core::queue::load_scoped_approved_answers_for_job(job_id, custom_db_path)
    {
        merge_scoped_approved_answers(&mut fresh, &approved);
    }
    fresh
}

async fn run_offline_adapter_fill(
    adapter: &dyn crate::adapters::AtsAdapter,
    session: &mut OfflinePreviewSession,
    safety: &FillSafety<'_>,
    input: &OfflinePreviewInput<'_>,
) -> Result<(crate::adapters::AdapterFillReport, Value)> {
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(30),
    );
    let mut policy_checks = tokio::time::interval(Duration::from_millis(100));
    loop {
        session.check_targets().await?;
        let active_profile =
            profile_with_fresh_approved_answers(input.profile, &input.job.id, input.custom_db_path);
        let result = {
            let fill_form = adapter.fill_form(
                &session.page,
                safety,
                &active_profile,
                input.cv_path,
                input.cover_letter,
                false,
            );
            tokio::pin!(fill_form);
            loop {
                tokio::select! {
                    _ = policy_checks.tick() => {
                        if let Some(target) = session.violation.lock().unwrap().clone() {
                            anyhow::bail!("offline-preview network request blocked: {target}");
                        }
                    }
                    result = &mut fill_form => break result,
                    _ = heartbeat.tick() => {
                        if !heartbeat_job(
                            &input.job.id,
                            input.worker_id,
                            input.job.fencing_generation,
                            120,
                            input.custom_db_path,
                        ).unwrap_or(false) && !worker_runtime_paused(input.custom_db_path).unwrap_or(false) {
                            anyhow::bail!("automation job lease lost while filling the offline preview");
                        }
                    }
                }
            }
        };
        session.check_targets().await?;
        match result {
            Ok(report) => {
                if let Some(target) = session.violation.lock().unwrap().clone() {
                    anyhow::bail!("offline-preview network request blocked: {target}");
                }
                return Ok((report, active_profile));
            }
            Err(error) if error.downcast_ref::<WorkerPaused>().is_some() => {
                wait_for_worker_resume(
                    input.live_page,
                    input.job,
                    input.worker_id,
                    input.custom_db_path,
                )
                .await?;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn run_offline_preview(
    adapter: &dyn crate::adapters::AtsAdapter,
    input: &OfflinePreviewInput<'_>,
) -> Result<(crate::adapters::AdapterFillReport, Value)> {
    let live_url = input.live_page.url().await?;
    let snapshot_url = resolve_snapshot_url(live_url.as_deref(), input.job_url);
    let snapshot = capture_offline_snapshot(input.live_page).await?;
    let mut session = OfflinePreviewSession::launch(snapshot.html.clone()).await?;
    let bound_input = OfflinePreviewInput {
        job_url: &snapshot_url,
        ..*input
    };
    complete_offline_preview(adapter, &bound_input, &snapshot, &mut session).await
}

/// Captures the full page: the form is usually below the job description.
async fn capture_preview_screenshot(page: &chromiumoxide::Page) -> Result<Vec<u8>> {
    page.screenshot(ScreenshotParams::builder().full_page(true).build())
        .await
        .context("capturing offline preview screenshot")
}

async fn complete_offline_preview(
    adapter: &dyn crate::adapters::AtsAdapter,
    input: &OfflinePreviewInput<'_>,
    snapshot: &OfflineSnapshot,
    session: &mut OfflinePreviewSession,
) -> Result<(crate::adapters::AdapterFillReport, Value)> {
    let result = fill_offline_preview(adapter, input, snapshot, session).await;
    let close_result = session.close().await;
    close_result?;
    let (fill, report, screenshot) = result?;
    write_offline_preview_artifacts(input.app_folder, &screenshot, &report)?;
    Ok((fill, report))
}

async fn fill_offline_preview(
    adapter: &dyn crate::adapters::AtsAdapter,
    input: &OfflinePreviewInput<'_>,
    snapshot: &OfflineSnapshot,
    session: &mut OfflinePreviewSession,
) -> Result<(crate::adapters::AdapterFillReport, Value, Vec<u8>)> {
    let safety = FillSafety {
        expected_url: input.job_url,
        mutation_guard: input.mutation_guard,
        offline_preview: true,
        context: CandidateDataContext::OfflinePreview,
        execution_context_id: Some(session.execution_context_id),
        recorder: &NOOP_CANDIDATE_MUTATION_RECORDER,
    };
    let (fill, active_profile) = run_offline_adapter_fill(adapter, session, &safety, input).await?;
    session.check_targets().await?;
    let screenshot = capture_preview_screenshot(&session.page).await?;
    session.check_targets().await?;
    let report = build_preview_report(
        input.job_url,
        &active_profile,
        input.cover_letter,
        input.cv_path,
        snapshot,
        &fill,
    )?;
    session.check_targets().await?;
    Ok((fill, report, screenshot))
}

async fn wait_for_worker_resume(
    page: &chromiumoxide::Page,
    job: &AutomationJob,
    worker_id: &str,
    custom_db_path: Option<&Path>,
) -> Result<()> {
    loop {
        let paused = worker_runtime_paused(custom_db_path)?;
        let url = page
            .url()
            .await?
            .context("browser returned no URL while waiting at the takeover boundary")?;
        let title = page.get_title().await?.unwrap_or_default();
        if !publish_worker_browser_snapshot(
            &job.id,
            worker_id,
            job.fencing_generation,
            &url,
            &title,
            paused,
            custom_db_path,
        )? {
            anyhow::bail!("automation job lease lost while publishing browser snapshot");
        }
        if !paused {
            if heartbeat_job(
                &job.id,
                worker_id,
                job.fencing_generation,
                120,
                custom_db_path,
            )? {
                return Ok(());
            }
            if !worker_runtime_paused(custom_db_path)? {
                anyhow::bail!("automation job lease lost after pause was cleared");
            }
            continue;
        }
        if !renew_quiesced_job(
            &job.id,
            worker_id,
            job.fencing_generation,
            120,
            custom_db_path,
        )? {
            anyhow::bail!("automation job lease lost while quiesced");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn reject_browser_policy(
    job: &AutomationJob,
    worker_id: &str,
    reason: &str,
    candidate_data_may_have_been_sent: bool,
    custom_db_path: Option<&Path>,
) -> Result<()> {
    if !transition_job_state(
        &job.id,
        "failed_permanent",
        Some(worker_id),
        Some(job.fencing_generation),
        Some("policy_rejected"),
        Some("POLICY_REJECTED"),
        Some(reason),
        custom_db_path,
    )? {
        anyhow::bail!("automation job lease lost before policy rejection was recorded");
    }
    let _ = record_event(
        Some(&job.id),
        Some(&job.app_id),
        "policy_rejected",
        "WARN",
        "policy_rejected",
        if candidate_data_may_have_been_sent {
            "Browser destination rejected by security policy; candidate data may have been sent before the block."
        } else {
            "Browser destination rejected by security policy before form filling; no candidate data was sent."
        },
        Some(&serde_json::json!({"reason": reason})),
        custom_db_path,
    );
    Ok(())
}

/// Rust submission remains disabled until `safety_guard` has Python parity.
fn autonomous_submission_enabled(_submit_requested: bool) -> bool {
    false
}

/// Executes a single claimed automation job using Chromium CDP (`chromiumoxide`).
pub async fn execute_job(
    job: &AutomationJob,
    worker_id: &str,
    submit: bool,
    custom_db_path: Option<&Path>,
    profile_lock: Option<&ProfileOwnershipLock>,
) -> Result<()> {
    let Some(app) = get_application(&job.app_id, custom_db_path)? else {
        if !transition_job_state(
            &job.id,
            "failed_permanent",
            Some(worker_id),
            Some(job.fencing_generation),
            Some("missing_application"),
            Some("APP_NOT_FOUND"),
            Some("Application record not found"),
            custom_db_path,
        )? {
            anyhow::bail!("automation job lease lost before missing-application transition");
        }
        return Ok(());
    };

    let adapter = select_adapter(&app.job_url);
    if !provider_url_has_tenant(&app.job_url, adapter.name()) {
        return reject_browser_policy(
            job,
            worker_id,
            "provider ATS URL is missing its tenant path",
            false,
            custom_db_path,
        );
    }
    if let Err(error) = validate_browser_url(&app.job_url).await {
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    let fill_only = effective_fill_only(submit, fill_only_enabled());
    set_job_egress_allowlist(&app.job_url, adapter.name())?;
    let _egress_allowlist_guard = EgressAllowlistGuard;

    let profile_dir = get_default_profile_dir();
    let app_folder = safe_artifact_folder(
        &get_project_root().join("output").join("applications"),
        &app.folder_name,
    )?;
    let folder_info = parse_app_folder_info(&app_folder);
    require_matching_artifact_url(&app_folder, &app.job_url)?;
    let cv_path = persisted_cv_path(&app_folder, &app.cv_filename)?;
    let profile = load_candidate_profile(None);

    let proxy_port = configured_proxy_port();
    ensure_proxy_listening(proxy_port).await.map_err(|error| {
        BrowserLaunchError(error.context(format!(
            "outbound security proxy is not listening on 127.0.0.1:{proxy_port}; retry once the runtime proxy is started"
        )))
    })?;

    let profile_lock = profile_lock
        .context("profile ownership lock must be held before launching Chromium")
        .map_err(BrowserLaunchError)?;
    let removed_locks = profile_lock
        .cleanup_stale_chromium_singleton_locks()
        .map_err(|error| {
            BrowserLaunchError(
                anyhow::Error::new(error).context("cleaning stale Chromium singleton locks"),
            )
        })?;
    if !removed_locks.is_empty() {
        warn!(profile_dir = %profile_dir.display(), removed = ?removed_locks, "Removed stale Chromium singleton lock files before launch");
    }

    if !transition_job_state(
        &job.id,
        "navigating",
        Some(worker_id),
        Some(job.fencing_generation),
        Some("launching_browser"),
        None,
        None,
        custom_db_path,
    )? {
        anyhow::bail!("automation job lease lost before browser launch");
    }

    let display_backend = std::env::var("JOB_APPLIER_DISPLAY_BACKEND").ok();
    let x11_display = std::env::var("DISPLAY").ok();
    let config = live_browser_config(
        &profile_dir,
        proxy_port,
        display_backend.as_deref(),
        x11_display.as_deref(),
    )?;

    if !publish_worker_browser_snapshot(
        &job.id,
        worker_id,
        job.fencing_generation,
        &app.job_url,
        "",
        false,
        custom_db_path,
    )? {
        anyhow::bail!("automation job lease lost before browser launch");
    }
    let (mut browser, mut handler) = match Browser::launch(config).await {
        Ok(result) => result,
        Err(error) => {
            clear_worker_browser_snapshot(&job.id, job.fencing_generation, custom_db_path)?;
            return Err(BrowserLaunchError(
                anyhow::Error::new(error).context("launching Chromium via CDP"),
            )
            .into());
        }
    };
    let handler_task = tokio::spawn(async move {
        while let Some(ev) = handler.next().await {
            if let Err(cause) = ev {
                error!(%cause, "live Chromium handler failed");
                break;
            }
        }
    });

    let post_launch_result: Result<()> = async {
    let page = match browser.new_page("about:blank").await {
        Ok(page) => page,
        Err(error) => return Err(error.into()),
    };
    let policy_violation = Arc::new(Mutex::new(None));
    let (mut unguarded_targets, target_guard_task) =
        match install_unguarded_target_denylist(&browser, &page, policy_violation.clone()).await {
            Ok(guard) => guard,
            Err(error) => {
                return reject_browser_policy(
                    job,
                    worker_id,
                    &error.to_string(),
                    false,
                    custom_db_path,
                );
            }
        };
    let target_guard_task = AbortOnDrop(target_guard_task);
    let policy_task = match install_request_policy(
        &page,
        &app.job_url,
        adapter.name(),
        RequestPolicyAudit {
            job_id: &job.id,
            app_id: &app.id,
            custom_db_path,
        },
        policy_violation.clone(),
    )
    .await
    {
        Ok(task) => AbortOnDrop(task),
        Err(error) => {
            abort_browser_watchers(
                &mut browser,
                &handler_task,
                &target_guard_task,
                job,
                custom_db_path,
            )
            .await?;
            return reject_browser_policy(
                job,
                worker_id,
                &error.to_string(),
                false,
                custom_db_path,
            );
        }
    };
    if let Err(error) = install_transport_policy(&page, &app.job_url, adapter.name()).await {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    if let Err(error) = goto_with_target_denylist(
        &browser,
        &page,
        &app.job_url,
        &mut unguarded_targets,
        &policy_violation,
    )
    .await
    {
        let violation = policy_violation.lock().unwrap().clone();
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        if let Some(target) = violation {
            return reject_browser_policy(job, worker_id, &target, false, custom_db_path);
        }
        return Err(error);
    }
    if let Err(error) =
        close_unguarded_targets(&browser, &mut unguarded_targets, &policy_violation).await
    {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    let final_url = page
        .url()
        .await?
        .context("browser returned no final URL after navigation")?;
    if let Err(error) = validate_browser_url(&final_url).await {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    if !destination_allowed(&app.job_url, adapter.name(), &final_url) {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &final_url, false, custom_db_path);
    }
    let request_violation = { policy_violation.lock().unwrap().clone() };
    if let Some(target) = request_violation {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &target, false, custom_db_path);
    }
    if !heartbeat_job(
        &job.id,
        worker_id,
        job.fencing_generation,
        120,
        custom_db_path,
    )? {
        if worker_runtime_paused(custom_db_path)? {
            if let Err(error) = wait_for_worker_resume(&page, job, worker_id, custom_db_path).await
            {
                policy_task.abort();
                abort_browser_watchers(
                    &mut browser,
                    &handler_task,
                    &target_guard_task,
                    job,
                    custom_db_path,
                )
                .await?;
                return Err(error);
            }
        } else {
            policy_task.abort();
            abort_browser_watchers(
                &mut browser,
                &handler_task,
                &target_guard_task,
                job,
                custom_db_path,
            )
            .await?;
            anyhow::bail!("automation job lease lost after navigation");
        }
    }
    if let Err(error) =
        close_unguarded_targets(&browser, &mut unguarded_targets, &policy_violation).await
    {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    let target_violation = { policy_violation.lock().unwrap().clone() };
    if let Some(target) = target_violation {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        return reject_browser_policy(job, worker_id, &target, false, custom_db_path);
    }
    let title = page.get_title().await?.unwrap_or_default();
    if !publish_worker_browser_snapshot(
        &job.id,
        worker_id,
        job.fencing_generation,
        &final_url,
        &title,
        false,
        custom_db_path,
    )? {
        policy_task.abort();
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        anyhow::bail!("automation job lease lost while publishing browser snapshot");
    }

    if !transition_job_state(
        &job.id,
        "filling",
        Some(worker_id),
        Some(job.fencing_generation),
        Some("filling_form"),
        None,
        None,
        custom_db_path,
    )
    .unwrap_or(false)
    {
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        anyhow::bail!("automation job lease lost before form filling");
    }

    let _allow_submit = autonomous_submission_enabled(submit);
    if submit {
        warn!(job_id = %job.id, "Autonomous submission is disabled in the Rust worker; filling only");
    }

    let mutation_guard = || -> Result<bool> {
        if heartbeat_job(
            &job.id,
            worker_id,
            job.fencing_generation,
            120,
            custom_db_path,
        )? {
            Ok(true)
        } else if worker_runtime_paused(custom_db_path)? {
            Ok(false)
        } else {
            anyhow::bail!("automation job lease lost before field mutation")
        }
    };
    let (report, preview_report) = {
        let preview_input = OfflinePreviewInput {
            live_page: &page,
            app_folder: &app_folder,
            job_url: &app.job_url,
            profile: &profile,
            cv_path: cv_path.as_deref(),
            cover_letter: &folder_info.cover_letter_text,
            job,
            worker_id,
            custom_db_path,
            mutation_guard: &mutation_guard,
        };
        match run_offline_preview(adapter.as_ref(), &preview_input).await {
            Ok((report, preview)) => (report, Some(preview)),
            Err(error) => {
                policy_task.abort();
                abort_browser_watchers(
                    &mut browser,
                    &handler_task,
                    &target_guard_task,
                    job,
                    custom_db_path,
                )
                .await?;
                return Err(error);
            }
        }
    };

    if fill_only {
        if let Err(error) =
            close_unguarded_targets(&browser, &mut unguarded_targets, &policy_violation).await
        {
            policy_task.abort();
            abort_browser_watchers(
                &mut browser,
                &handler_task,
                &target_guard_task,
                job,
                custom_db_path,
            )
            .await?;
            return reject_browser_policy(
                job,
                worker_id,
                &error.to_string(),
                false,
                custom_db_path,
            );
        }
        let request_violation = { policy_violation.lock().unwrap().clone() };
        if let Some(target) = request_violation {
            policy_task.abort();
            abort_browser_watchers(
                &mut browser,
                &handler_task,
                &target_guard_task,
                job,
                custom_db_path,
            )
            .await?;
            return reject_browser_policy(job, worker_id, &target, false, custom_db_path);
        }
    }

    if handler_task.is_finished() {
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        anyhow::bail!("live Chromium handler terminated before completion");
    }

    let next_state = completed_job_state(fill_only);
    if !complete_worker_job(
        &job.id,
        &app.id,
        worker_id,
        job.fencing_generation,
        next_state,
        if fill_only {
            "fill_only_completed"
        } else {
            "completed"
        },
        fill_only.then_some("filled_only"),
        custom_db_path,
    )? {
        abort_browser_watchers(
            &mut browser,
            &handler_task,
            &target_guard_task,
            job,
            custom_db_path,
        )
        .await?;
        anyhow::bail!("automation job lease lost before completion transition");
    }
    if submit {
        let details = serde_json::json!({"outcome": "submission_disabled"});
        record_event(
            Some(&job.id),
            Some(&app.id),
            "submission_disabled",
            "WARN",
            next_state,
            "Rust autonomous submission is disabled; the application form was completed fill-only.",
            Some(&details),
            custom_db_path,
        )?;
    }
    if let Some(preview) = &preview_report {
        let details = serde_json::json!({
            "report": "offline_fill_preview.json",
            "screenshot": "submission_fill_only.png",
            "field_count": preview.get("fields").and_then(Value::as_array).map_or(0, Vec::len),
            "unanswered_count": preview.get("unanswered_questions").and_then(Value::as_array).map_or(0, Vec::len)
        });
        record_event(
            Some(&job.id),
            Some(&app.id),
            "offline_preview_ready",
            "INFO",
            next_state,
            "Offline fill preview and structured field report are ready for manual completion.",
            Some(&details),
            custom_db_path,
        )?;
    }
    let completion_details = job_completed_event_details(&report);
    record_event(
        Some(&job.id),
        Some(&app.id),
        "job_completed",
        "INFO",
        next_state,
        &format!(
            "Filled {} fields (submitted={})",
            report.filled_fields.len(),
            report.submitted
        ),
        Some(&completion_details),
        custom_db_path,
    )?;

    policy_task.abort();
    abort_browser_watchers(
        &mut browser,
        &handler_task,
        &target_guard_task,
        job,
        custom_db_path,
    )
    .await?;
    Ok(())
    }
    .await;

    if let Err(cleanup_error) = clear_snapshot_only_after_exit_is_confirmed(
        close_browser_and_confirm_exit(&mut browser, &handler_task),
        || {
            clear_worker_browser_snapshot(&job.id, job.fencing_generation, custom_db_path)
                .map_err(Into::into)
        },
    )
    .await
    {
        return Err(post_launch_result
            .err()
            .unwrap_or(cleanup_error)
            .context("Browser shutdown or snapshot cleanup failed; recovery state is retained"));
    }
    post_launch_result
}

fn record_worker_job_failure(
    job: &AutomationJob,
    worker_id: &str,
    err: &anyhow::Error,
    consecutive_failures: &mut usize,
    custom_db_path: Option<&Path>,
) {
    let error_chain = redact_error_message(&format!("{err:#}"), 512);
    let is_launch_error = err.downcast_ref::<BrowserLaunchError>().is_some();
    let error_code = if is_launch_error {
        "BROWSER_LAUNCH_ERROR"
    } else {
        "EXECUTION_ERROR"
    };

    error!(job_id = %job.id, error = %error_chain, "Automation job execution failed");

    if is_launch_error {
        let _ = release_job_after_launch_failure(
            &job.id,
            worker_id,
            job.fencing_generation,
            error_code,
            &error_chain,
            custom_db_path,
        );
        *consecutive_failures = 0;
        let _ = set_runtime_pause(true, custom_db_path);
        let details = serde_json::json!({"error_code": error_code});
        let _ = record_event(
            Some(&job.id),
            Some(&job.app_id),
            "browser_launch_circuit_open",
            "ERROR",
            "circuit_breaker",
            &format!("Paused automation after Chromium launch failure: {error_chain}"),
            Some(&details),
            custom_db_path,
        );
        return;
    }

    let _ = transition_job_state(
        &job.id,
        "failed_retryable",
        Some(worker_id),
        Some(job.fencing_generation),
        Some("error"),
        Some(error_code),
        Some(&error_chain),
        custom_db_path,
    );

    *consecutive_failures += 1;
    let details = serde_json::json!({"error_code": error_code});
    let _ = record_event(
        Some(&job.id),
        Some(&job.app_id),
        "job_failed",
        "ERROR",
        "error",
        &error_chain,
        Some(&details),
        custom_db_path,
    );

    if *consecutive_failures >= MAX_CONSECUTIVE_WORKER_FAILURES {
        *consecutive_failures = 0;
        let _ = set_runtime_pause(true, custom_db_path);
        let _ = record_event(
            Some(&job.id),
            Some(&job.app_id),
            "worker_circuit_open",
            "ERROR",
            "circuit_breaker",
            &format!(
                "Paused automation after {MAX_CONSECUTIVE_WORKER_FAILURES} consecutive job failures: {error_chain}"
            ),
            Some(&details),
            custom_db_path,
        );
    }
}

/// Autonomous background queue worker loop.
pub async fn run_worker_loop(
    poll_interval: Duration,
    submit: bool,
    once: bool,
    custom_db_path: Option<&Path>,
    profile_lock: Option<&ProfileOwnershipLock>,
) -> Result<()> {
    let mut owned_lock = if profile_lock.is_none() {
        let mut lock = ProfileOwnershipLock::new(&get_default_profile_dir(), "worker");
        lock.acquire()?;
        Some(lock)
    } else {
        None
    };
    let active_lock = profile_lock.or(owned_lock.as_ref());

    let worker_id = format!("rust-worker-{}", std::process::id());
    info!(worker_id, submit, "Starting autonomous queue worker");
    let mut consecutive_failures = 0usize;

    loop {
        if !enforce_disk_pressure_guard(custom_db_path, None, None).unwrap_or(true) {
            warn!("Disk pressure guard engaged; skipping worker poll");
        } else {
            let _ = dispatch_outbox(custom_db_path).await;
            match claim_next_job(&worker_id, 180, custom_db_path) {
                Ok(Some(job)) => {
                    info!(job_id = %job.id, app_id = %job.app_id, "Claimed automation job");
                    match execute_job(&job, &worker_id, submit, custom_db_path, active_lock).await {
                        Ok(()) => {
                            consecutive_failures = 0;
                        }
                        Err(e) => {
                            record_worker_job_failure(
                                &job,
                                &worker_id,
                                &e,
                                &mut consecutive_failures,
                                custom_db_path,
                            );
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => error!(error = %format!("{e:#}"), "Failed claiming next job"),
            }
        }

        if once {
            break;
        }
        tokio::time::sleep(poll_interval).await;
    }

    if let Some(lock) = owned_lock.as_mut() {
        lock.release();
    }
    Ok(())
}

const KNOWN_COMPLETION_EVENT_FIELD_KEYS: &[&str] = &[
    "first_name",
    "last_name",
    "full_name",
    "email",
    "phone",
    "linkedin",
    "github",
    "cover_letter",
    "sponsorship_required",
    "work_auth",
    "work_authorization",
    "notice_period",
    "relocation_consent",
    "salary_expectation",
    "citizenship_status",
    "security_clearance",
];

fn job_completed_event_details(report: &crate::adapters::AdapterFillReport) -> Value {
    let mut known_fields = Vec::new();
    let mut custom_questions_filled_count = 0usize;
    for key in &report.filled_fields {
        if KNOWN_COMPLETION_EVENT_FIELD_KEYS.contains(&key.as_str()) {
            known_fields.push(key.clone());
        } else {
            custom_questions_filled_count += 1;
        }
    }
    serde_json::json!({
        "adapter": report.adapter,
        "filled_fields": known_fields,
        "custom_questions_filled_count": custom_questions_filled_count,
        "uploaded_cv": report.uploaded_cv,
        "submitted": report.submitted,
        "confirmation_text": report.confirmation_text,
    })
}

fn merge_scoped_approved_answers(
    profile: &mut serde_json::Value,
    answers: &[job_applier_core::queue::ScopedApprovedAnswer],
) {
    if answers.is_empty() {
        return;
    }
    let map: std::collections::HashMap<String, String> = answers
        .iter()
        .map(|entry| (entry.key.clone(), entry.value.clone()))
        .collect();
    merge_approved_answers(profile, &map);
    if let Some(obj) = profile.as_object_mut() {
        obj.insert(
            "approved_answer_entries".to_string(),
            serde_json::to_value(answers).unwrap_or(serde_json::Value::Array(Vec::new())),
        );
    }
}

fn merge_approved_answers(
    profile: &mut serde_json::Value,
    answers: &std::collections::HashMap<String, String>,
) {
    if answers.is_empty() {
        return;
    }
    let Some(obj) = profile.as_object_mut() else {
        return;
    };
    let approved_map: serde_json::Map<String, serde_json::Value> = answers
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    obj.insert(
        "approved_answers".to_string(),
        serde_json::Value::Object(approved_map),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        autonomous_submission_enabled, build_preview_report,
        clear_snapshot_only_after_exit_is_confirmed, close_browser_and_confirm_exit,
        close_unguarded_target_with, completed_job_state, effective_fill_only, field_matches_key,
        form_submit_guard_script, is_blocked_submission_request, is_submit_endpoint,
        live_browser_config, live_chromium_args, offline_baseline_allowed_target_ids,
        offline_chromium_args, offline_request_allowed, offline_startup_newtab_ids,
        offline_targets_to_deny, request_allowed_for_job, sanitize_snapshot_html,
        transport_policy_script, write_offline_preview_artifacts, OfflineSnapshot, PreviewField,
    };
    #[cfg(target_os = "linux")]
    use super::{live_browser_config_with_executable, offline_browser_config};

    #[test]
    fn offline_target_denylist_uses_recorded_baseline_ids() {
        use chromiumoxide::cdp::browser_protocol::target::{TargetId, TargetInfo};

        let target = |id: &str, kind: &str, url: &str| {
            TargetInfo::builder()
                .target_id(TargetId::new(id))
                .r#type(kind)
                .title("")
                .url(url)
                .attached(false)
                .can_access_opener(false)
                .build()
                .unwrap()
        };
        let page_id = TargetId::new("offline-page");
        let baseline = vec![
            target("browser", "browser", ""),
            target("offline-page", "page", "about:blank"),
            target(
                "browser-ui",
                "browser_ui",
                "chrome://omnibox-popup.top-chrome/",
            ),
            target("launcher-newtab", "page", "chrome://newtab/"),
        ];
        let allowed = offline_baseline_allowed_target_ids(&baseline, &page_id);
        assert!(allowed.contains(&TargetId::new("browser-ui")));
        assert!(allowed.contains(&TargetId::new("launcher-newtab")));
        assert_eq!(
            offline_startup_newtab_ids(&baseline),
            vec![TargetId::new("launcher-newtab")],
            "a baseline launcher newtab is recorded for immediate closure"
        );

        let later_targets = [
            baseline,
            vec![
                target(
                    "new-browser-ui",
                    "browser_ui",
                    "chrome://omnibox-popup.top-chrome/",
                ),
                target("popup", "page", "about:blank"),
                target("new-chrome-page", "page", "chrome://newtab/"),
            ],
        ]
        .concat();
        let denied = offline_targets_to_deny(&later_targets, &allowed);
        assert_eq!(
            denied
                .iter()
                .map(|target| target.target_id.clone())
                .collect::<Vec<_>>(),
            vec![
                TargetId::new("new-browser-ui"),
                TargetId::new("popup"),
                TargetId::new("new-chrome-page"),
            ]
        );
    }

    #[tokio::test]
    async fn failed_exit_confirmation_keeps_the_browser_snapshot_open() {
        let cleared = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clear_flag = Arc::clone(&cleared);
        let result = clear_snapshot_only_after_exit_is_confirmed(
            async { Err(anyhow::anyhow!("injected process wait failure")) },
            move || {
                clear_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        assert!(result.is_err());
        assert!(!cleared.load(std::sync::atomic::Ordering::SeqCst));

        let result = clear_snapshot_only_after_exit_is_confirmed(async { Ok(()) }, || {
            cleared.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(result.is_ok());
        assert!(cleared.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn child_target_close_failure_marks_policy_violation_and_aborts() {
        let violation = Arc::new(std::sync::Mutex::new(None));
        let result = close_unguarded_target_with(
            "unguarded browser target: type=worker".into(),
            &violation,
            async { Err(anyhow::anyhow!("injected close failure")) },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            violation.lock().unwrap().as_deref(),
            Some("unguarded browser target: type=worker")
        );
    }

    #[test]
    fn every_configuration_uses_offline_preview_and_submit_stays_disabled() {
        assert!(!autonomous_submission_enabled(true));
        assert!(effective_fill_only(false, false));
        assert!(effective_fill_only(false, true));
        assert!(effective_fill_only(true, false));
        assert_eq!(
            completed_job_state(effective_fill_only(false, false)),
            "skipped"
        );
    }

    #[test]
    fn adapter_candidate_mutations_are_reachable_only_through_offline_preview() {
        let source = include_str!("browser.rs");
        let execute = &source[source.find("pub async fn execute_job").unwrap()
            ..source.find("#[cfg(test)]").unwrap()];
        assert_eq!(execute.matches("adapter.fill_form(").count(), 0);
        let fill = &source[source.find("async fn run_offline_adapter_fill").unwrap()
            ..source.find("async fn run_offline_preview").unwrap()];
        assert!(fill.contains("adapter.fill_form("));
        let preview = &source[source.find("async fn run_offline_preview").unwrap()
            ..source.find("async fn wait_for_worker_resume").unwrap()];
        assert!(preview.contains("context: CandidateDataContext::OfflinePreview"));
        assert!(source.contains("safety.context == CandidateDataContext::OfflinePreview"));
    }

    #[test]
    fn request_policy_limits_static_passthrough_to_asset_types_and_job_destinations() {
        let origin = "https://boards.greenhouse.io/acme/jobs/1";
        let asset = "https://boards.greenhouse.io/acme/logo.png";
        let other_host = "https://example.net/logo.png";
        assert!(request_allowed_for_job(
            origin,
            "greenhouse",
            Some("Image"),
            "GET",
            None,
            asset
        ));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            Some("Other"),
            "GET",
            None,
            asset
        ));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            Some("Image"),
            "GET",
            None,
            other_host
        ));
        assert!(request_allowed_for_job(
            origin,
            "greenhouse",
            Some("Image"),
            "GET",
            None,
            "https://job-boards.greenhouse.io/acme/logo.png"
        ));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            Some("Image"),
            "GET",
            None,
            "https://job-boards.greenhouse.io/other/logo.png"
        ));
        for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            assert!(!request_allowed_for_job(
                origin,
                "greenhouse",
                Some("XHR"),
                method,
                Some(true),
                asset
            ));
        }
        assert!(request_allowed_for_job(
            origin,
            "greenhouse",
            Some("XHR"),
            "GET",
            None,
            asset
        ));
        assert!(request_allowed_for_job(
            origin,
            "greenhouse",
            Some("Document"),
            "HEAD",
            None,
            origin
        ));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            Some("EventSource"),
            "GET",
            None,
            asset
        ));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            Some("XHR"),
            "GET",
            None,
            "https://boards.greenhouse.io/acme/apply?submit=true"
        ));
        assert!(is_blocked_submission_request(
            "POST",
            "https://example.test/jobs/42"
        ));
        assert!(is_blocked_submission_request(
            "GET",
            "https://example.test/jobs/submit"
        ));
        assert!(!is_blocked_submission_request(
            "GET",
            "https://example.test/jobs/42"
        ));
        assert!(is_submit_endpoint("https://example.test/jobs/submit"));
        assert!(is_submit_endpoint("https://example.test/apply?submit=1"));
        assert!(!is_submit_endpoint("https://example.test/jobs/42"));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            Some("WebSocket"),
            "GET",
            None,
            "wss://boards.greenhouse.io/acme/socket"
        ));
        assert!(!request_allowed_for_job(
            origin,
            "greenhouse",
            None,
            "GET",
            None,
            asset
        ));
    }

    #[test]
    fn only_page_navigation_and_submission_reject_the_job() {
        use super::blocked_request_rejects_job as rejects;
        let site = "https://job-boards.greenhouse.io/favicon.ico";
        // Chromium reports a favicon as "Other".
        for kind in ["Other", "Image", "Font", "Script", "Stylesheet", "Prefetch"] {
            assert!(!rejects(true, kind, "GET", None, site), "{kind}");
        }
        let beacon = "https://tracker.example/collect";
        for kind in ["XHR", "Fetch", "Ping"] {
            assert!(!rejects(true, kind, "POST", Some(true), beacon), "{kind}");
        }
        let static_apply = "https://cdn.example/apply/form.js";
        assert!(!rejects(true, "Script", "GET", None, static_apply));

        let page = "https://wrong.example/jobs/1";
        assert!(rejects(true, "Document", "GET", None, page));
        assert!(!rejects(false, "Document", "GET", None, page));
        assert!(rejects(false, "Document", "POST", Some(true), page));
        let submit = "https://boards.greenhouse.io/acme/jobs/1/apply";
        for kind in ["XHR", "Fetch", "Ping", "Preflight", "Other"] {
            assert!(rejects(true, kind, "POST", Some(true), submit), "{kind}");
        }
    }

    struct LivePolicyPage {
        browser: chromiumoxide::browser::Browser,
        handler_task: tokio::task::JoinHandle<()>,
        policy_task: tokio::task::JoinHandle<()>,
        target_guard_task: tokio::task::JoinHandle<()>,
        targets: tokio::sync::mpsc::UnboundedReceiver<
            Arc<chromiumoxide::cdp::browser_protocol::target::EventAttachedToTarget>,
        >,
        page: chromiumoxide::Page,
        violation: Arc<std::sync::Mutex<Option<String>>>,
        db: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    impl LivePolicyPage {
        /// Opens a real browser with the live request policy. The proxy port is
        /// closed, so a request that passes the policy still cannot leave the host.
        async fn open(html: &str) -> Self {
            use futures_util::StreamExt;

            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("policy.db");
            job_applier_core::db::init_db(Some(&db)).unwrap();
            let config = live_browser_config(&dir.path().join("profile"), 9, None, None).unwrap();
            let (browser, mut handler) = chromiumoxide::browser::Browser::launch(config)
                .await
                .unwrap();
            let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
            let page = browser.new_page("about:blank").await.unwrap();
            let violation = Arc::new(std::sync::Mutex::new(None));
            let (targets, target_guard_task) =
                super::install_unguarded_target_denylist(&browser, &page, violation.clone())
                    .await
                    .unwrap();
            let policy_task = super::install_request_policy(
                &page,
                "https://boards.greenhouse.io/acme/jobs/1",
                "greenhouse",
                super::RequestPolicyAudit {
                    job_id: "job",
                    app_id: "app",
                    custom_db_path: Some(&db),
                },
                violation.clone(),
            )
            .await
            .unwrap();
            page.set_content(html).await.unwrap();
            Self {
                browser,
                handler_task,
                policy_task,
                target_guard_task,
                targets,
                page,
                violation,
                db,
                _dir: dir,
            }
        }

        async fn run(&self, script: &str) {
            use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
            let params = EvaluateParams::builder()
                .expression(script)
                .await_promise(true)
                .build()
                .unwrap();
            self.page.evaluate_expression(params).await.unwrap();
        }

        fn blocked_urls(&self, event_type: &str) -> Vec<String> {
            // The event API redacts URLs, so read the stored details.
            let conn = job_applier_core::db::get_connection(Some(&self.db)).unwrap();
            let mut statement = conn
                .prepare(
                    "SELECT json_extract(details_json, '$.url') FROM automation_events
                     WHERE event_type = ?1 ORDER BY 1",
                )
                .unwrap();
            let urls = statement
                .query_map([event_type], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            urls
        }

        async fn wait_for_violation(&self) -> Option<String> {
            for _ in 0..100 {
                let violation = self.violation.lock().unwrap().clone();
                if violation.is_some() {
                    return violation;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            None
        }

        async fn close(mut self) {
            self.policy_task.abort();
            self.target_guard_task.abort();
            close_browser_and_confirm_exit(&mut self.browser, &self.handler_task)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn blocked_subresources_do_not_reject_the_job() {
        let mut live = LivePolicyPage::open("<body></body>").await;
        live.run(
            r#"(async () => {
                const settled = (tag, attrs) => new Promise(resolve => {
                    const element = Object.assign(document.createElement(tag), attrs);
                    element.onload = element.onerror = resolve;
                    document.body.append(element);
                });
                await Promise.all([
                    settled('img', {src: 'https://images.example/pixel.gif?visitor=1'}),
                    settled('script', {src: 'https://scripts.example/tracker.js'}),
                    settled('link', {rel: 'stylesheet', href: 'https://fonts.example/a.css'}),
                    settled('iframe', {src: 'https://frames.example/embed'}),
                    fetch('https://beacon.example/collect', {
                        method: 'POST', mode: 'no-cors', body: 'event=view'
                    }).catch(() => {}),
                ]);
            })()"#,
        )
        .await;
        super::close_unguarded_targets(&live.browser, &mut live.targets, &live.violation)
            .await
            .unwrap();

        assert_eq!(*live.violation.lock().unwrap(), None);
        assert_eq!(
            live.page
                .evaluate("document.readyState")
                .await
                .unwrap()
                .value(),
            Some(&serde_json::json!("complete")),
            "the job page must stay open"
        );
        assert_eq!(
            live.blocked_urls("request_blocked"),
            [
                "https://beacon.example/collect",
                "https://fonts.example/a.css",
                "https://frames.example/embed",
                "https://images.example/pixel.gif",
                "https://scripts.example/tracker.js",
            ]
        );
        live.close().await;
    }

    #[tokio::test]
    async fn blocked_page_navigation_rejects_the_job() {
        let live = LivePolicyPage::open("<body></body>").await;
        live.run("void (location.href = 'https://wrong.example/jobs/1')")
            .await;
        assert_eq!(
            live.wait_for_violation().await.as_deref(),
            Some("https://wrong.example/jobs/1")
        );
        live.close().await;
    }

    #[tokio::test]
    async fn blocked_popup_rejects_the_job() {
        let mut live = LivePolicyPage::open("<body></body>").await;
        // `window.open` returns only after the guard closes the paused popup.
        live.run("void setTimeout(() => window.open('https://wrong.example/popup'))")
            .await;
        let mut violation = None;
        for _ in 0..40 {
            // Browser and page session both report the popup, so the second close
            // fails. The worker also rejects the job for that error.
            let _ =
                super::close_unguarded_targets(&live.browser, &mut live.targets, &live.violation)
                    .await;
            violation = live.violation.lock().unwrap().clone();
            if violation.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let violation = violation.expect("a popup must reject the job");
        assert!(violation.contains("type=page"), "{violation}");
        live.close().await;
    }

    #[tokio::test]
    async fn blocked_form_submission_rejects_the_job_and_is_audited() {
        let live = LivePolicyPage::open(
            r#"<form method="post" action="https://boards.greenhouse.io/acme/jobs/1"></form>"#,
        )
        .await;
        live.run("document.forms[0].submit()").await;
        let form = "https://boards.greenhouse.io/acme/jobs/1";
        assert_eq!(live.wait_for_violation().await.as_deref(), Some(form));
        // The violation is set before the audit event is written.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(live.blocked_urls("blocked_submit_attempt"), [form]);
        live.close().await;
    }

    #[test]
    fn rust_snapshot_sanitizer_rejects_adversarial_markup() {
        let snapshot = sanitize_snapshot_html(
            r#"<svg><script>window.pwned=1</script><foreignObject><input value="secret"></foreignObject></svg>
            <body><meta http-equiv="refresh" content="0;url=https://evil.test">
            <base href="https://evil.test"><style>@import url(https://evil.test/x);</style>
            <form action="https://evil.test" onsubmit="steal()">
              <label for="email">Email</label>
              <input id="email" name="email" value="candidate-secret" src="https://evil.test" srcset="https://evil.test/a 2x" onclick="steal()">
              <textarea name="cover_letter">prepopulated-private-text</textarea>
              <img src="https://evil.test/a" srcset="https://evil.test/a 2x">
              <iframe><input name="iframe-secret"></iframe><object data="https://evil.test"><b>object-secret</b></object>
              <embed src="https://evil.test"><video poster="https://evil.test"><source src="https://evil.test"><track src="https://evil.test"></video><audio src="https://evil.test"></audio>
              <math><mi>math-secret</mi></math>
              <div style="background:url(https://evil.test)"><a href="javascript:steal()">apply</a></div>
              <template shadowrootmode="open"><img src="https://evil.test"></template>
            </form></body>"#,
        )
        .unwrap();
        assert_eq!(snapshot.html.matches("<meta").count(), 1);
        assert!(!snapshot.html.contains("http-equiv=\"refresh\""));
        for forbidden in [
            "<svg",
            "<script",
            "window.pwned",
            "<base",
            "<style",
            "@import",
            "<img",
            "<iframe",
            "<object",
            "<embed",
            "<video",
            "<audio",
            "<source",
            "<track",
            "<math",
            "iframe-secret",
            "object-secret",
            "math-secret",
            "<template",
            "shadowrootmode",
            "onsubmit",
            "onclick",
            "action=",
            "srcset=",
            "href=",
            "style=",
            "candidate-secret",
            "prepopulated-private-text",
            "javascript:",
            "evil.test",
        ] {
            assert!(
                !snapshot.html.contains(forbidden),
                "sanitizer retained {forbidden}"
            );
        }
        assert!(snapshot.html.contains("default-src 'none'"));
        assert!(snapshot.html.contains("img-src 'none'"));
        assert!(snapshot.html.contains("style-src 'unsafe-inline'"));
        assert_eq!(snapshot.fields[0].name, "email");
        assert_eq!(snapshot.fields[0].label, "Email");
        assert!(snapshot.html.contains("<!doctype html><html><head><meta"));
    }

    #[test]
    fn sanitizer_wraps_missing_head_and_drops_svg_root_and_template_contents() {
        let snapshot = sanitize_snapshot_html(
            r#"<svg><input name="hidden"></svg><template shadowrootmode="open"><input name="hidden2"></template><p>visible</p>"#,
        )
        .unwrap();
        assert!(snapshot
            .html
            .starts_with("<!doctype html><html><head><meta"));
        assert!(snapshot.html.contains("<p>visible</p>"));
        assert!(!snapshot.html.contains("<svg"));
        assert!(!snapshot.html.contains("<template"));
        assert!(
            snapshot.fields.is_empty(),
            "{}; fields={:?}",
            snapshot.html,
            snapshot.fields
        );
    }

    #[test]
    fn offline_preview_request_policy_fails_every_request() {
        let source = include_str!("browser.rs");
        let blocker = &source[source
            .find("async fn install_offline_request_blocker")
            .unwrap()
            ..source.find("fn write_offline_preview_artifacts").unwrap()];
        let preview_finish = &source[source.find("async fn complete_offline_preview").unwrap()
            ..source.find("async fn fill_offline_preview").unwrap()];
        assert!(
            preview_finish.find("session.close().await").unwrap()
                < preview_finish
                    .find("write_offline_preview_artifacts(")
                    .unwrap(),
            "artifacts must only be written after all final target checks and browser close"
        );
        assert!(blocker.contains("EnableParams::builder()"));
        assert!(blocker.contains("offline_request_allowed"));
        assert!(blocker.contains("FailRequestParams"));
        assert!(blocker.contains("ErrorReason::BlockedByClient"));
        let offline_launch = &source[source.find("async fn launch(html").unwrap()
            ..source.find("async fn close(&mut self)").unwrap()];
        assert!(offline_launch.contains("offline_browser_config("));
        let offline_cfg_fn = &source[source.find("fn offline_browser_config(").unwrap()
            ..source.find("fn live_chromium_args(").unwrap()];
        assert!(offline_cfg_fn.contains("for &(key, value) in offline_chromium_args()"));
        assert!(offline_cfg_fn.contains(".new_headless_mode()"));
        assert!(offline_cfg_fn.contains(".respect_https_errors()"));
        for &(key, _) in offline_chromium_args() {
            assert!(
                !key.starts_with('-'),
                "chromiumoxide arg key must not start with '-': {key}"
            );
        }
        for &(key, _) in live_chromium_args() {
            assert!(
                !key.starts_with('-'),
                "chromiumoxide live arg key must not start with '-': {key}"
            );
        }
        assert!(offline_chromium_args().contains(&("proxy-server", Some("http://127.0.0.1:1"))));
        assert!(offline_chromium_args().contains(&("proxy-bypass-list", Some("<-loopback>"))));
        assert!(offline_chromium_args().contains(&("host-resolver-rules", Some("MAP * ~NOTFOUND"))));
        assert!(offline_chromium_args().contains(&(
            "force-webrtc-ip-handling-policy",
            Some("disable_non_proxied_udp")
        )));
        assert!(offline_chromium_args().contains(&("disable-service-worker", None)));
        assert!(!offline_chromium_args()
            .iter()
            .any(|(key, _)| *key == "no-proxy-server"));

        let target_guard = &source[source
            .find("async fn install_offline_target_guard")
            .unwrap()
            ..source.find("struct OfflinePreviewSession").unwrap()];
        assert!(target_guard.contains("Browser::connect(browser_url)"));
        assert!(target_guard.contains(".execute(CloseTargetParams"));
        assert!(!target_guard.contains("page.execute(CloseTargetParams"));
        let target_installed = offline_launch
            .find("install_offline_target_guard(")
            .unwrap();
        let fetch_enabled = offline_launch
            .find("install_offline_request_blocker(")
            .unwrap();
        let snapshot_loaded = offline_launch
            .find("SetDocumentContentParams::new")
            .unwrap();
        assert!(target_installed < fetch_enabled && fetch_enabled < snapshot_loaded);
        let capture = &source[source.find("async fn capture_offline_snapshot").unwrap()
            ..source.find("fn offline_request_allowed").unwrap()];
        assert!(capture.contains("GetDocumentParams"));
        assert!(capture.contains("GetOuterHtmlParams"));
        assert!(!capture.contains("evaluate("));

        for method in ["GET", "POST", "HEAD", "OPTIONS"] {
            for url in [
                "https://example.test/submit",
                "http://example.test/apply",
                "wss://example.test/socket",
                "file:///tmp/cv.pdf",
            ] {
                assert!(!offline_request_allowed(method, url));
            }
        }
    }

    #[test]
    fn structured_preview_reports_proposals_confidence_and_unanswered_required_fields() {
        let profile = serde_json::json!({"email": "candidate@example.test"});
        let snapshot = OfflineSnapshot {
            html: String::new(),
            fields: vec![
                PreviewField {
                    label: "Email address".into(),
                    question_text: "Email address".into(),
                    name: "email".into(),
                    field_type: "email".into(),
                    required: true,
                },
                PreviewField {
                    label: "Work authorization".into(),
                    question_text: "Work authorization".into(),
                    name: "work_auth".into(),
                    field_type: "select-one".into(),
                    required: true,
                },
                PreviewField {
                    label: "Resume".into(),
                    question_text: "Resume".into(),
                    name: "resume".into(),
                    field_type: "file".into(),
                    required: false,
                },
            ],
        };
        let fill = crate::adapters::AdapterFillReport {
            adapter: "generic".into(),
            filled_fields: vec!["email".into()],
            filled_controls: Vec::new(),
            uploaded_cv: true,
            submitted: false,
            confirmation_text: None,
        };
        let report = build_preview_report(
            "https://careers.example.test/jobs/1",
            &profile,
            "",
            Some(std::path::Path::new("/tmp/CV.pdf")),
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(
            report["fields"][0]["proposed_value"],
            "candidate@example.test"
        );
        assert_eq!(report["fields"][0]["matched_confidence"], "high");
        assert_eq!(
            report["fields"][1]["proposed_value"],
            serde_json::Value::Null
        );
        assert_eq!(report["fields"][2]["proposed_value"], "CV.pdf");
        assert_eq!(report["unanswered_questions"][0]["name"], "work_auth");
        assert!(!field_matches_key(&snapshot.fields[1], "email"));
        assert_eq!(report["submitted"], false);
    }

    #[tokio::test]
    async fn preview_screenshot_shows_the_form_below_the_job_description() {
        let html = r#"<!DOCTYPE html><html><body style="margin:0">
            <div style="height:3000px">Job description</div>
            <form><input name="email" value="candidate@example.test"></form>
        </body></html>"#;
        let mut session = super::OfflinePreviewSession::launch(html.into())
            .await
            .unwrap();
        let png = super::capture_preview_screenshot(&session.page).await;
        session.close().await.unwrap();

        // The PNG header holds the image height in bytes 20 to 23.
        let height = u32::from_be_bytes(png.unwrap()[20..24].try_into().unwrap());
        assert!(height > 3000, "the image is only {height} px high");
    }

    #[test]
    fn preview_artifacts_are_written_inside_the_safe_application_folder() {
        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({"fields": [{"name": "email"}]});
        write_offline_preview_artifacts(dir.path(), b"offline screenshot", &report).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("submission_fill_only.png")).unwrap(),
            b"offline screenshot"
        );
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("offline_fill_preview.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved, report);
    }

    #[test]
    fn transport_policy_fails_closed_for_unguardable_transports() {
        let script =
            transport_policy_script("https://boards.greenhouse.io/acme/jobs/1", "greenhouse");
        assert!(script.contains("RTCPeerConnection"));
        assert!(script.contains("WebSocket"));
        assert!(script.contains("WebTransport"));
        assert!(script.contains("EventSource"));
        assert!(script.contains("Worker"));
        assert!(script.contains("SharedWorker"));
        assert!(script.contains("throw new DOMException"));
        assert!(!script.contains("extends Native"));
    }

    #[test]
    fn live_page_installs_child_target_denylist_and_fetch_before_navigation() {
        let source = include_str!("browser.rs");
        let installer = &source[source
            .find("async fn install_unguarded_target_denylist")
            .unwrap()
            ..source.find("async fn close_unguarded_target").unwrap()];
        assert!(
            installer.find("browser.execute(params.clone())").unwrap()
                < installer.find("page.execute(params)").unwrap()
        );
        let fetch = &source[source.find("async fn install_request_policy").unwrap()
            ..source.find("struct OfflinePreviewInput").unwrap()];
        assert!(fetch.contains("EnableParams::builder()"));
        let transport = transport_policy_script("https://jobs.example/acme/1", "generic");
        assert!(transport.contains("Worker"));
        assert!(transport.contains("SharedWorker"));
    }

    #[test]
    fn pre_document_guard_blocks_form_submission_and_beacon_and_is_installed_before_navigation() {
        let script = form_submit_guard_script();
        assert!(script.contains("addEventListener('submit'"));
        assert!(script.contains("preventDefault()"));
        assert!(script.contains("stopImmediatePropagation()"));
        assert!(script.contains("HTMLFormElement.prototype"));
        assert!(script.contains("requestSubmit"));
        assert!(script.contains("sendBeacon"));
        let source = include_str!("browser.rs");
        let execute = &source[source.find("pub async fn execute_job").unwrap()
            ..source.find("#[cfg(test)]").unwrap()];
        let navigate = execute.find("goto_with_target_denylist(").unwrap();
        assert!(execute.find("install_request_policy(").unwrap() < navigate);
        assert!(execute.find("install_transport_policy(&page").unwrap() < navigate);
    }

    #[test]
    fn browser_session_is_registered_before_launch_and_closed_only_after_exit() {
        let source = include_str!("browser.rs");
        let execute = &source[source.find("pub async fn execute_job").unwrap()..];
        let registered = execute.find("publish_worker_browser_snapshot(").unwrap();
        let launched = execute.find("Browser::launch(config)").unwrap();
        let intercepted = execute.find("install_request_policy(").unwrap();
        let post_launch_result = execute.find("let post_launch_result: Result<()>").unwrap();
        let cleanup = execute
            .find("clear_snapshot_only_after_exit_is_confirmed(")
            .unwrap();
        let scripted = execute.find("install_transport_policy(&page").unwrap();
        let navigated = execute.find("goto_with_target_denylist(").unwrap();
        let filled = execute
            .find("run_offline_preview(adapter.as_ref(), &preview_input)")
            .unwrap();
        assert!(registered < launched);
        assert!(launched < intercepted && intercepted < scripted);
        assert!(launched < post_launch_result && post_launch_result < cleanup);
        assert!(execute[post_launch_result..cleanup].contains(".url()"));
        assert!(execute[post_launch_result..cleanup].contains("page.get_title().await?"));
        assert!(execute[post_launch_result..cleanup].contains("complete_worker_job("));
        assert!(scripted < navigated && navigated < filled);

        let close = &source[source
            .find("async fn close_browser_and_confirm_exit")
            .unwrap()
            ..source.find("async fn abort_browser_watchers").unwrap()];
        assert!(
            close.find("browser.close().await").unwrap()
                < close.find("browser.try_wait()").unwrap()
        );
        assert!(close.contains("browser.kill().await"));
        assert!(close.contains("exit_confirmed"));
    }

    #[test]
    fn fill_only_job_is_skipped_and_non_fill_only_requires_review() {
        assert_eq!(completed_job_state(true), "skipped");
        assert_eq!(completed_job_state(false), "needs_review");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn chromium_cmdline_receives_exact_two_dash_offline_and_live_flags() {
        use chromiumoxide::browser::Browser;
        use futures_util::StreamExt;
        use std::os::unix::fs::PermissionsExt;

        async fn assert_proc_cmdline_has_switches(
            browser: &mut Browser,
            expected: &[&str],
            label: &str,
        ) {
            let pid = browser
                .get_mut_child()
                .and_then(|child| child.as_mut_inner().id())
                .expect("spawned Chromium child must have a PID");
            let raw = std::fs::read(format!("/proc/{pid}/cmdline"))
                .expect("reading /proc/<pid>/cmdline of spawned Chromium");
            let parts: Vec<String> = raw
                .split(|b| *b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect();
            let joined = parts.join(" ");
            eprintln!("{label}_PROC_CMDLINE={joined}");
            assert!(
                !joined.contains("---"),
                "{label} cmdline contains malformed 3+/4-dash switch: {joined}"
            );
            let padded = format!(" {joined} ");
            for switch in expected {
                let exact_match = if parts.len() > 1 {
                    parts.iter().any(|arg| arg == switch)
                } else {
                    padded.contains(&format!(" {switch} "))
                };
                assert!(
                    exact_match,
                    "{label} cmdline missing exact switch `{switch}`: {joined}"
                );
            }
        }

        let offline_profile = tempfile::tempdir().unwrap();
        let offline_config = offline_browser_config(offline_profile.path()).unwrap();
        let (mut offline_browser, mut offline_handler) =
            Browser::launch(offline_config).await.unwrap();
        let offline_handler_task = tokio::spawn(async move {
            while let Some(ev) = offline_handler.next().await {
                if let Err(err) = ev {
                    panic!("offline handler error with surface_invalid_messages: {err}");
                }
            }
        });
        assert_proc_cmdline_has_switches(
            &mut offline_browser,
            &[
                "--headless=new",
                "--proxy-server=http://127.0.0.1:1",
                "--proxy-bypass-list=<-loopback>",
                "--host-resolver-rules=MAP * ~NOTFOUND",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--disable-service-worker",
            ],
            "OFFLINE",
        )
        .await;
        close_browser_and_confirm_exit(&mut offline_browser, &offline_handler_task)
            .await
            .unwrap();

        let live_profile = tempfile::tempdir().unwrap();
        let live_config = live_browser_config(live_profile.path(), 8899, None, None).unwrap();
        let (mut live_browser, mut live_handler) = Browser::launch(live_config).await.unwrap();
        let live_handler_task = tokio::spawn(async move {
            while let Some(ev) = live_handler.next().await {
                if let Err(err) = ev {
                    panic!("live handler error with surface_invalid_messages: {err}");
                }
            }
        });
        assert_proc_cmdline_has_switches(
            &mut live_browser,
            &[
                "--headless=new",
                "--proxy-server=http://127.0.0.1:8899",
                "--proxy-bypass-list=<-loopback>",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--disable-service-worker",
            ],
            "LIVE",
        )
        .await;
        close_browser_and_confirm_exit(&mut live_browser, &live_handler_task)
            .await
            .unwrap();

        // Also verify headful Wayland and X11 argv emission via BrowserConfig::launch().
        let probe_dir = tempfile::tempdir().unwrap();
        let probe_bin = probe_dir.path().join("dump-argv.sh");
        let wayland_out = probe_dir.path().join("wayland.argv");
        let x11_out = probe_dir.path().join("x11.argv");
        std::fs::write(
            &probe_bin,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$DUMP_ARGV_OUT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&probe_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut wayland_cfg = live_browser_config_with_executable(
            live_profile.path(),
            8899,
            Some("wayland"),
            None,
            Some(&probe_bin),
        )
        .unwrap();
        wayland_cfg.process_envs = Some(std::collections::HashMap::from([(
            "DUMP_ARGV_OUT".to_string(),
            wayland_out.display().to_string(),
        )]));
        let wayland_child = wayland_cfg
            .launch()
            .unwrap()
            .into_inner()
            .wait()
            .await
            .unwrap();
        assert!(wayland_child.success());
        let wayland_argv = std::fs::read_to_string(&wayland_out).unwrap();
        let wayland_lines: Vec<&str> = wayland_argv.lines().collect();
        assert!(wayland_lines.contains(&"--ozone-platform=wayland"));
        assert!(wayland_lines.contains(&"--window-size=1920,1080"));
        assert!(wayland_lines.contains(&"--proxy-server=http://127.0.0.1:8899"));
        assert!(!wayland_lines.iter().any(|a| a.starts_with("--headless")));

        let mut x11_cfg = live_browser_config_with_executable(
            live_profile.path(),
            8899,
            None,
            Some(":20"),
            Some(&probe_bin),
        )
        .unwrap();
        x11_cfg.process_envs = Some(std::collections::HashMap::from([(
            "DUMP_ARGV_OUT".to_string(),
            x11_out.display().to_string(),
        )]));
        let x11_child = x11_cfg.launch().unwrap().into_inner().wait().await.unwrap();
        assert!(x11_child.success());
        let x11_argv = std::fs::read_to_string(&x11_out).unwrap();
        let x11_lines: Vec<&str> = x11_argv.lines().collect();
        assert!(x11_lines.contains(&"--proxy-server=http://127.0.0.1:8899"));
        assert!(!x11_lines.iter().any(|a| a.starts_with("--headless")));
    }

    #[tokio::test]
    #[ignore = "disposable live Chromium egress gate; run only with /tmp/ja-live-gate/server.py"]
    async fn live_offline_fill_preview_adversarial_egress_gate() {
        use super::{
            capture_offline_snapshot, close_browser_and_confirm_exit, complete_offline_preview,
            install_transport_policy, run_offline_preview, select_adapter, OfflinePreviewInput,
            OfflinePreviewSession,
        };
        use chromiumoxide::browser::{Browser, BrowserConfig};
        use chromiumoxide::cdp::browser_protocol::fetch::{
            ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams,
        };
        use chromiumoxide::cdp::browser_protocol::network::{
            BlockPattern, ErrorReason, SetBlockedUrLsParams,
        };
        use chromiumoxide::cdp::browser_protocol::target::{CloseTargetParams, CreateTargetParams};
        use futures_util::StreamExt;
        use job_applier_core::queue::AutomationJob;
        use serde_json::Value;
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let gate_dir = std::path::PathBuf::from(std::env::var("JA_LIVE_GATE_DIR").unwrap());
        let ports: Value =
            serde_json::from_slice(&std::fs::read(gate_dir.join("ports.json")).unwrap()).unwrap();
        let page_url = ports["page_url"].as_str().unwrap();
        let page_port = ports["page_port"].as_u64().unwrap() as u16;
        let receiver_url = ports["receiver_url"].as_str().unwrap();
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let test_proxy_port = proxy_listener.local_addr().unwrap().port();
        let allowed_authority = format!("127.0.0.1:{page_port}");
        let test_proxy_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut client, _)) = proxy_listener.accept().await {
                let allowed = allowed_authority.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(1024);
                    let mut tmp = [0u8; 512];
                    loop {
                        let Ok(n) = client.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 8192 {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("CONNECT "))
                        .and_then(|rest| rest.split_whitespace().next())
                        .unwrap_or("");
                    if target == allowed {
                        if let Ok(mut upstream) = tokio::net::TcpStream::connect(&allowed).await {
                            if client
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await
                                .is_ok()
                            {
                                let _ =
                                    tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                            }
                        }
                    } else {
                        let _ = client
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });
        let live_profile = tempfile::tempdir().unwrap();
        let mut live_builder = BrowserConfig::builder()
            .user_data_dir(live_profile.path())
            .no_sandbox()
            .new_headless_mode()
            .surface_invalid_messages()
            .arg("ignore-certificate-errors")
            .arg("disable-background-networking")
            .arg("disable-extensions")
            .arg("disable-service-worker")
            .arg(("disable-features", "WebTransport,DnsOverHttps"));
        for (key, value) in crate::auth_manager::protected_chromium_arg_pairs(test_proxy_port) {
            live_builder = live_builder.arg((key, value.as_str()));
        }
        let config = live_builder.build().unwrap();
        let (mut live_browser, mut handler) = Browser::launch(config).await.unwrap();
        let handler_task = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(error) = event {
                    eprintln!("live-test Chromium handler: {error}");
                    break;
                }
            }
        });
        let page = live_browser.new_page("about:blank").await.unwrap();
        let mut events = page.event_listener::<EventRequestPaused>().await.unwrap();
        page.execute(
            SetBlockedUrLsParams::builder()
                .url_patterns([
                    BlockPattern::new("ws://*", true),
                    BlockPattern::new("wss://*", true),
                    BlockPattern::new("webtransport://*", true),
                ])
                .build(),
        )
        .await
        .unwrap();
        page.execute(EnableParams::builder().build()).await.unwrap();
        let blocked = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let blocked_for_task = blocked.clone();
        let page_for_task = page.clone();
        let allowed_document_url = page_url.to_string();
        let policy_task = tokio::spawn(async move {
            while let Some(event) = events.next().await {
                let method = event.request.method.clone();
                let url = event.request.url.clone();
                if method == "GET" && url == allowed_document_url {
                    if page_for_task
                        .execute(ContinueRequestParams::new(event.request_id.clone()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                } else {
                    blocked_for_task.lock().unwrap().push((method, url));
                    if page_for_task
                        .execute(FailRequestParams::new(
                            event.request_id.clone(),
                            ErrorReason::BlockedByClient,
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
        install_transport_policy(&page, page_url, "generic")
            .await
            .unwrap();
        page.goto(page_url).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let probes = page
            .evaluate("window.__egressProbe")
            .await
            .unwrap()
            .into_value::<Value>()
            .unwrap();
        for vector in [
            "websocket_blocked",
            "worker_blocked",
            "shared_worker_blocked",
            "webrtc_blocked",
            "form_submit_attempted",
        ] {
            assert_eq!(
                probes[vector], true,
                "attack vector {vector} did not run: {probes}"
            );
        }
        assert_eq!(
            probes["beacon_blocked"], true,
            "sendBeacon was not blocked: {probes}"
        );

        let snapshot = capture_offline_snapshot(&page).await.unwrap();
        for forbidden in [
            "<script",
            "<img",
            "<iframe",
            "<svg",
            "<style",
            "srcset=",
            "action=",
            "oninput=",
            "onchange=",
            "LIVE_PAGE_PREFILL_SECRET",
            "PREFILLED_COVER_TEXT_MUST_BE_REMOVED",
            "{{RECEIVER}}",
        ] {
            assert!(
                !snapshot.html.contains(forbidden),
                "snapshot retained {forbidden}"
            );
        }
        assert_eq!(
            snapshot.fields.len(),
            6,
            "unexpected sanitized fields: {:?}",
            snapshot.fields
        );

        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let canary_email = format!("canary-{nonce}@example.invalid");
        let cv_marker = format!("JA_LIVE_GATE_CV_BYTES_CANARY_{nonce}");
        let cover_letter = format!("DISPOSABLE COVER LETTER {nonce}");
        let cv_dir = tempfile::tempdir().unwrap();
        let cv_path = cv_dir.path().join("canary-resume.pdf");
        let mut cv = std::fs::File::create(&cv_path).unwrap();
        write!(cv, "%PDF-1.4\n% {cv_marker}\n1 0 obj<<>>endobj\n%%EOF\n").unwrap();
        drop(cv);
        let profile = serde_json::json!({
            "first_name": "Canary",
            "last_name": "Tester",
            "email": canary_email,
            "phone": "+1-202-555-0147",
            "linkedin": "https://example.invalid/in/canary-tester"
        });
        let job_url = "https://boards.greenhouse.io/acme/jobs/42";
        let adapter = select_adapter(job_url);
        let job = AutomationJob {
            id: format!("live-gate-{nonce}"),
            app_id: format!("live-gate-app-{nonce}"),
            adapter: "greenhouse".into(),
            adapter_version: "1.0.0".into(),
            state: "filling".into(),
            priority: 0,
            lease_owner: Some("live-gate".into()),
            lease_expires_at: None,
            fencing_generation: 1,
            checkpoint: None,
            attempt_count: 1,
            max_retries: 1,
            next_retry_at: None,
            error_code: None,
            error_message: None,
            is_cancelled: false,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let app_folder = gate_dir.join("artifacts");
        let allow_mutation = || Ok(true);
        let input = OfflinePreviewInput {
            live_page: &page,
            app_folder: &app_folder,
            job_url,
            profile: &profile,
            cv_path: Some(&cv_path),
            cover_letter: &cover_letter,
            job: &job,
            worker_id: "live-gate",
            custom_db_path: None,
            mutation_guard: &allow_mutation,
        };
        let preview_result = run_offline_preview(adapter.as_ref(), &input).await;
        tokio::time::sleep(Duration::from_secs(6)).await;
        policy_task.abort();
        test_proxy_task.abort();
        let live_targets = live_browser.fetch_targets().await.unwrap();
        let extra_live_targets = live_targets
            .iter()
            .filter(|target| target.url.starts_with(receiver_url))
            .map(|target| format!("{} {}", target.r#type, target.url))
            .collect::<Vec<_>>();
        for target in live_targets
            .into_iter()
            .filter(|target| target.url.starts_with(receiver_url))
        {
            let _ = live_browser
                .execute(CloseTargetParams::new(target.target_id))
                .await;
        }
        let mut remaining_children = Vec::new();
        for _ in 0..20 {
            let children = live_browser
                .fetch_targets()
                .await
                .unwrap()
                .into_iter()
                .filter(|target| target.url.starts_with(receiver_url))
                .collect::<Vec<_>>();
            remaining_children = children
                .iter()
                .map(|target| format!("{} {}", target.r#type, target.url))
                .collect();
            if children.is_empty() {
                break;
            }
            for target in children {
                let _ = live_browser
                    .execute(CloseTargetParams::new(target.target_id))
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let close_result = close_browser_and_confirm_exit(&mut live_browser, &handler_task).await;
        assert!(
            close_result.is_ok(),
            "live Chromium failed to exit: {close_result:?}"
        );

        let (fill, report) =
            preview_result.unwrap_or_else(|error| panic!("offline preview failed: {error:#}"));
        assert_eq!(fill.adapter, "greenhouse");
        assert!(fill.uploaded_cv, "fake CV was not attached offline");
        assert!(!fill.submitted);
        assert_eq!(report["submitted"], false);
        assert_eq!(report["cv_uploaded_offline"], true);
        let report_fields = report["fields"].as_array().unwrap();
        for (name, value) in [
            ("first_name", "Canary"),
            ("last_name", "Tester"),
            ("email", canary_email.as_str()),
            ("cover_letter", cover_letter.as_str()),
        ] {
            assert!(
                report_fields
                    .iter()
                    .any(|field| { field["name"] == name && field["proposed_value"] == value }),
                "preview report missing {name}={value}: {report}"
            );
        }
        assert!(report_fields.iter().any(|field| {
            field["name"] == "resume" && field["proposed_value"] == "canary-resume.pdf"
        }));
        let screenshot = std::fs::read(app_folder.join("submission_fill_only.png")).unwrap();
        assert!(screenshot.starts_with(b"\x89PNG\r\n\x1a\n") && screenshot.len() > 2_000);
        let saved_report: Value = serde_json::from_slice(
            &std::fs::read(app_folder.join("offline_fill_preview.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved_report, report);

        let leak_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leak_port = leak_listener.local_addr().unwrap().port();
        let leak_url = format!("http://127.0.0.1:{leak_port}/leak");
        let leaked_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let leaked_bytes_task = leaked_bytes.clone();
        let leak_accept_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            while let Ok((mut stream, _)) = leak_listener.accept().await {
                let bytes_sink = leaked_bytes_task.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf).await {
                        if n > 0 {
                            bytes_sink.lock().unwrap().extend_from_slice(&buf[..n]);
                        }
                    }
                });
            }
        });

        let popup_artifacts = gate_dir.join(format!("artifacts-popup-{nonce}"));
        let popup_input = OfflinePreviewInput {
            app_folder: &popup_artifacts,
            ..input
        };
        let mut offline_session = OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let (probe_browser, mut probe_handler) =
            Browser::connect(offline_session.browser.websocket_address().clone())
                .await
                .unwrap();
        let probe_handler_task = tokio::spawn(async move {
            while let Some(event) = probe_handler.next().await {
                if event.is_err() {
                    break;
                }
            }
        });
        let create_popup = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            probe_browser
                .execute(CreateTargetParams::new(leak_url.clone()))
                .await
        };
        let fill_popup_preview = complete_offline_preview(
            adapter.as_ref(),
            &popup_input,
            &snapshot,
            &mut offline_session,
        );
        let (popup_preview_result, popup_result) = tokio::join!(fill_popup_preview, create_popup);
        let popup_target_id = popup_result
            .unwrap_or_else(|error| panic!("test popup creation failed: {error:#}"))
            .result
            .target_id;
        let popup_failure = popup_preview_result.unwrap_err();
        assert!(
            format!("{popup_failure:#}").contains("target poll denied"),
            "production target polling did not fail the preview: {popup_failure:#}"
        );
        let violation = offline_session.violation.lock().unwrap().clone();
        assert!(
            violation
                .as_deref()
                .is_some_and(|reason| reason.contains("target poll denied")),
            "polling backstop did not record the popup violation: {violation:?}"
        );
        assert!(!popup_artifacts.join("offline_fill_preview.json").exists());
        assert!(!popup_artifacts.join("submission_fill_only.png").exists());
        probe_handler_task.abort();

        // Also launch an offline browser and give an unattached target pointing at
        // both the loopback listener and an unresolvable host time to attempt egress
        // while keeping the browser alive, proving dead proxy + <-loopback> + resolver
        // rules deliver zero bytes even before target polling closes it.
        let mut leak_probe_session = OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let (leak_probe_browser, mut leak_probe_handler) =
            Browser::connect(leak_probe_session.browser.websocket_address().clone())
                .await
                .unwrap();
        let leak_probe_handler_task = tokio::spawn(async move {
            while let Some(event) = leak_probe_handler.next().await {
                if event.is_err() {
                    break;
                }
            }
        });
        let _ = leak_probe_browser
            .execute(CreateTargetParams::new(leak_url.clone()))
            .await
            .unwrap();
        let _ = leak_probe_browser
            .execute(CreateTargetParams::new("https://nonexistent.example/leak"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let leak_close = leak_probe_session.close().await;
        assert!(
            leak_close.is_err(),
            "offline session should still fail closed on unexpected targets"
        );
        leak_probe_handler_task.abort();
        leak_accept_task.abort();
        let recorded_leak_bytes = leaked_bytes.lock().unwrap().clone();
        assert!(
            recorded_leak_bytes.is_empty(),
            "offline Chromium leaked {} bytes to loopback listener {}: {:?}",
            recorded_leak_bytes.len(),
            leak_url,
            String::from_utf8_lossy(&recorded_leak_bytes)
        );
        eprintln!("LIVE_OFFLINE_POPUP_CLOSED=true; target_id={popup_target_id:?}; LEAK_BYTES=0; PREVIEW_ARTIFACTS_WRITTEN=false; VIOLATION={violation:?}");

        let blocked_requests = blocked.lock().unwrap().clone();
        eprintln!("LIVE_PAGE_URL={page_url}");
        eprintln!("RECEIVER_URL={receiver_url}");
        eprintln!("LIVE_BLOCKED_REQUESTS={blocked_requests:#?}");
        eprintln!("LIVE_EXTRA_TARGETS_CLOSED={extra_live_targets:#?}");
        eprintln!("LIVE_EXTRA_TARGETS_REMAINING={remaining_children:#?}");
        eprintln!("PREVIEW_REPORT={report:#}");
        eprintln!(
            "PREVIEW_SCREENSHOT={}",
            app_folder.join("submission_fill_only.png").display()
        );
        eprintln!("CV_MARKER={cv_marker}");
        assert!(
            !extra_live_targets.is_empty(),
            "adversarial child targets were not created"
        );
        assert!(
            remaining_children.is_empty(),
            "receiver targets survived: {remaining_children:?}"
        );
        for vector in [
            "/fetch",
            "/input-handler",
            "/css-background",
            "/import.css",
            "/srcset-",
            "/svg-image",
            "/iframe",
            "/shadow-dom-image",
            "/meta-refresh",
        ] {
            assert!(
                blocked_requests.iter().any(|(_, url)| url.contains(vector)),
                "request vector {vector} was not intercepted: {blocked_requests:#?}"
            );
        }
        assert!(!blocked_requests
            .iter()
            .any(|(_, url)| url.contains("/form-action")));
        assert!(!blocked_requests
            .iter()
            .any(|(_, url)| url.contains("/beacon")));
        assert!(!blocked_requests
            .iter()
            .any(|(_, url)| url.contains("/websocket")));
        assert!(!blocked_requests
            .iter()
            .any(|(_, url)| url.contains("/worker.js")));
        assert!(!blocked_requests
            .iter()
            .any(|(_, url)| url.contains("/shared-worker.js")));

        let page_log = std::fs::read_to_string(gate_dir.join("page.jsonl")).unwrap();
        let receiver_log =
            std::fs::read_to_string(gate_dir.join("receiver.jsonl")).unwrap_or_default();
        let page_requests = page_log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            page_requests.len(),
            1,
            "page origin saw noninitial request(s): {page_requests:#?}"
        );
        assert_eq!(page_requests[0]["method"], "GET");
        assert_eq!(page_requests[0]["path"], "/company/jobs/42");
        assert!(page_requests[0]["body_hex"].as_str().unwrap().is_empty());
        assert!(
            receiver_log.trim().is_empty(),
            "recording listener received requests: {receiver_log}"
        );
        for canary in [
            canary_email.as_str(),
            cv_marker.as_str(),
            cover_letter.as_str(),
            "+1-202-555-0147",
        ] {
            assert!(
                !page_log.contains(canary),
                "page request log contains candidate canary {canary}"
            );
            assert!(
                !receiver_log.contains(canary),
                "receiver log contains candidate canary {canary}"
            );
        }
        assert!(!String::from_utf8_lossy(&screenshot).contains(&cv_marker));
        eprintln!("RESULT=PASS: only initial page GET; receiver saw no requests; offline report and screenshot created");
    }

    #[test]
    fn live_chromium_args_disable_dns_over_https_and_execute_checks_proxy_and_handler() {
        let disable_features = live_chromium_args()
            .iter()
            .find(|(key, _)| *key == "disable-features")
            .and_then(|(_, val)| *val)
            .expect("live_chromium_args must set disable-features");
        assert!(
            disable_features.split(',').any(|f| f == "DnsOverHttps"),
            "missing DnsOverHttps in {disable_features}"
        );

        let source = include_str!("browser.rs");
        let execute = &source[source.find("pub async fn execute_job").unwrap()
            ..source.find("#[cfg(test)]").unwrap()];
        let proxy_check = execute.find("ensure_proxy_listening(").unwrap();
        let launched = execute.find("Browser::launch(config)").unwrap();
        assert!(proxy_check < launched);
        assert!(execute.contains("error!(%cause, \"live Chromium handler failed\")"));
        assert!(execute.contains("if handler_task.is_finished()"));
    }

    #[tokio::test]
    async fn close_grace_deadline_is_immediate_when_cdp_close_fails() {
        let now = tokio::time::Instant::now();
        assert_eq!(super::close_grace_deadline(true, now), now);
        assert!(
            super::close_grace_deadline(false, now) >= now + std::time::Duration::from_secs(10)
        );
    }

    #[test]
    fn launch_environment_error_preserves_full_chain_and_redacts_secrets() {
        let inner = std::io::Error::other(
            "Chromium exited with code 21 for https://example.com/a user@example.com token=secret123",
        );
        let wrapped: anyhow::Error = super::BrowserLaunchError(
            anyhow::Error::new(inner).context("launching Chromium via CDP"),
        )
        .into();

        assert!(wrapped
            .downcast_ref::<super::BrowserLaunchError>()
            .is_some());
        let chain = format!("{wrapped:#}");
        assert!(chain.contains("launching Chromium via CDP"));
        assert!(chain.contains("Chromium exited with code 21"));

        let redacted = job_applier_core::queue::redact_error_message(&chain, 512);
        assert!(redacted.contains("launching Chromium via CDP"));
        assert!(redacted.contains("Chromium exited with code 21"));
        assert!(!redacted.contains("secret123"));
        assert!(!redacted.contains("https://example.com"));
        assert!(!redacted.contains("user@example.com"));
        assert!(redacted.contains("[redacted]"));
        assert!(redacted.contains("[url]"));
        assert!(redacted.contains("[email]"));
    }

    #[test]
    fn worker_circuit_breaker_pauses_queue_on_launch_error_without_burning_other_jobs() {
        use job_applier_core::db::{
            get_connection, init_db, upsert_application, ApplicationRecord,
        };
        use job_applier_core::queue::{
            claim_next_job, enqueue_job, set_runtime_pause, worker_runtime_paused,
        };
        use job_applier_core::utils::now_local_str;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cb.db");
        init_db(Some(&db)).unwrap();
        set_runtime_pause(false, Some(&db)).unwrap();

        for idx in 1..=3 {
            let app_id = format!("app_{idx}");
            upsert_application(
                &ApplicationRecord {
                    id: app_id.clone(),
                    company: "Acme".into(),
                    title: "Engineer".into(),
                    job_url: format!("https://boards.greenhouse.io/acme/jobs/{idx}"),
                    platform: "Greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "autonomous_browser".into(),
                    folder_name: format!("Acme_{idx}"),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: true,
                    created_at: now_local_str(),
                    updated_at: now_local_str(),
                },
                Some(&db),
            )
            .unwrap();
            enqueue_job(&app_id, "greenhouse", 0, Some(&db)).unwrap();
        }

        let job1 = claim_next_job("worker-1", 180, Some(&db))
            .unwrap()
            .expect("job_1 claimed");
        let err: anyhow::Error = super::BrowserLaunchError(
            anyhow::anyhow!("exit code 21: profile in use by token=abc123")
                .context("launching Chromium via CDP"),
        )
        .into();

        let mut consecutive = 0usize;
        super::record_worker_job_failure(&job1, "worker-1", &err, &mut consecutive, Some(&db));

        assert!(worker_runtime_paused(Some(&db)).unwrap());
        assert!(claim_next_job("worker-1", 180, Some(&db))
            .unwrap()
            .is_none());

        let conn = get_connection(Some(&db)).unwrap();
        let (state, attempts, lease_owner, code, msg): (String, i64, Option<String>, String, String) = conn
            .query_row(
                "SELECT state, attempt_count, lease_owner, error_code, error_message FROM automation_jobs WHERE id = ?1;",
                [&job1.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(state, "ready");
        assert_eq!(
            attempts, 0,
            "launch failure must not consume a retry attempt"
        );
        assert!(lease_owner.is_none());
        assert_eq!(code, "BROWSER_LAUNCH_ERROR");
        assert!(msg.contains("launching Chromium via CDP"));
        assert!(msg.contains("exit code 21"));
        assert!(!msg.contains("abc123"));

        let untouched: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_jobs WHERE state = 'ready' AND attempt_count = 0;",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(untouched, 3);

        set_runtime_pause(false, Some(&db)).unwrap();
        let resumed_job = claim_next_job("worker-1", 180, Some(&db))
            .unwrap()
            .expect("job_1 runs again after resume");
        assert_eq!(resumed_job.id, job1.id);
        assert_eq!(resumed_job.attempt_count, 1);
    }

    #[test]
    fn ordinary_failure_moves_job_to_failed_retryable_so_good_job_runs() {
        use job_applier_core::db::{
            get_connection, init_db, upsert_application, ApplicationRecord,
        };
        use job_applier_core::queue::{
            claim_next_job, enqueue_job, set_runtime_pause, worker_runtime_paused,
        };
        use job_applier_core::utils::now_local_str;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ordinary.db");
        init_db(Some(&db)).unwrap();
        set_runtime_pause(false, Some(&db)).unwrap();

        for idx in 1..=2 {
            let app_id = format!("app_{idx}");
            upsert_application(
                &ApplicationRecord {
                    id: app_id.clone(),
                    company: "Acme".into(),
                    title: "Engineer".into(),
                    job_url: format!("https://boards.greenhouse.io/acme/jobs/{idx}"),
                    platform: "Greenhouse".into(),
                    status: "pending".into(),
                    submission_type: "autonomous_browser".into(),
                    folder_name: format!("Acme_{idx}"),
                    cv_filename: "cv.pdf".into(),
                    has_cover_letter: false,
                    proof_screenshot: String::new(),
                    notes: String::new(),
                    has_artifacts: true,
                    created_at: now_local_str(),
                    updated_at: now_local_str(),
                },
                Some(&db),
            )
            .unwrap();
            enqueue_job(&app_id, "greenhouse", 0, Some(&db)).unwrap();
        }

        let job1 = claim_next_job("worker-1", 180, Some(&db))
            .unwrap()
            .expect("job_1 claimed");
        let err = anyhow::anyhow!("selector missing on form");
        let mut consecutive = 0usize;
        super::record_worker_job_failure(&job1, "worker-1", &err, &mut consecutive, Some(&db));

        assert_eq!(consecutive, 1);
        assert!(!worker_runtime_paused(Some(&db)).unwrap());

        let conn = get_connection(Some(&db)).unwrap();
        let (state, code): (String, String) = conn
            .query_row(
                "SELECT state, error_code FROM automation_jobs WHERE id = ?1;",
                [&job1.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "failed_retryable");
        assert_eq!(code, "EXECUTION_ERROR");

        // The good job is claimed next instead of looping on job_1.
        let job2 = claim_next_job("worker-1", 180, Some(&db))
            .unwrap()
            .expect("good job_2 claimed");
        assert_ne!(job2.id, job1.id);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stale_foreign_singleton_lock_reproduces_launch_failure_then_recovers() {
        use chromiumoxide::browser::Browser;
        use futures_util::StreamExt;
        use job_applier_core::locks::{ProfileOwnershipLock, CHROMIUM_SINGLETON_LOCKS};
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();

        symlink("old-container-dead-42", profile.join("SingletonLock")).unwrap();
        symlink("987654321", profile.join("SingletonCookie")).unwrap();
        symlink(
            "/tmp/.org.chromium.Chromium.dead/SS",
            profile.join("SingletonSocket"),
        )
        .unwrap();

        // Reproduce failure before cleanup: Chromium refuses to launch with foreign SingletonLock.
        let before_err = Browser::launch(offline_browser_config(&profile).unwrap())
            .await
            .expect_err("stale foreign SingletonLock must reproduce Chromium launch failure");
        let before_msg = format!("{before_err:#}");
        assert!(
            !before_msg.is_empty(),
            "launch failure should carry diagnostic detail"
        );

        // Acquire ProfileOwnershipLock and clean stale links; launch must now succeed.
        let mut lock = ProfileOwnershipLock::new(&profile, "runtime");
        lock.acquire().unwrap();
        let removed = lock.cleanup_stale_chromium_singleton_locks().unwrap();
        assert_eq!(removed, CHROMIUM_SINGLETON_LOCKS);

        let config = offline_browser_config(&profile).unwrap();
        let (mut browser, mut handler) = Browser::launch(config)
            .await
            .expect("Chromium must launch after stale singleton lock cleanup");
        let handler_task = tokio::spawn(async move {
            while let Some(ev) = handler.next().await {
                if ev.is_err() {
                    break;
                }
            }
        });
        close_browser_and_confirm_exit(&mut browser, &handler_task)
            .await
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn close_browser_and_confirm_exit_kills_immediately_when_cdp_close_fails() {
        use chromiumoxide::browser::Browser;
        use futures_util::StreamExt;

        let profile = tempfile::tempdir().unwrap();
        let config = offline_browser_config(profile.path()).unwrap();
        let (mut browser, mut handler) = Browser::launch(config).await.unwrap();
        let mut handler_task = tokio::spawn(async move {
            while let Some(ev) = handler.next().await {
                if ev.is_err() {
                    break;
                }
            }
        });
        // Simulate handler termination (e.g. from CdpError::InvalidMessage) so browser.close() fails.
        handler_task.abort();
        let _ = (&mut handler_task).await;

        let started = std::time::Instant::now();
        close_browser_and_confirm_exit(&mut browser, &handler_task)
            .await
            .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "expected immediate kill without 10s wait, elapsed={:?}",
            started.elapsed()
        );
    }

    #[test]
    fn merge_approved_answers_wires_replies_into_profile_without_clobbering_nonempty_fields() {
        let mut profile = serde_json::json!({
            "full_name": "Ada Lovelace",
            "sponsorship_required": ""
        });
        let mut answers = std::collections::HashMap::new();
        answers.insert("sponsorship_required".to_string(), "No".to_string());
        answers.insert("custom_q".to_string(), "Approved".to_string());
        answers.insert("full_name".to_string(), "Override Attempt".to_string());

        super::merge_approved_answers(&mut profile, &answers);
        // Approvals stay strictly in approved_answers and never populate top-level profile fields.
        assert_eq!(profile["sponsorship_required"], "");
        assert!(profile.get("custom_q").is_none());
        assert_eq!(profile["full_name"], "Ada Lovelace");
        assert_eq!(profile["approved_answers"]["sponsorship_required"], "No");
        assert_eq!(profile["approved_answers"]["custom_q"], "Approved");
        assert_eq!(profile["approved_answers"]["full_name"], "Override Attempt");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_fills_approved_screening_answers_without_clobbering() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
        use job_applier_core::db::{init_db, upsert_application, ApplicationRecord};
        use job_applier_core::queue::{
            enqueue_job, load_approved_answers_for_job, resolve_job, transition_job_state,
        };

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("screening_preview.db");
        init_db(Some(&db)).unwrap();
        upsert_application(
            &ApplicationRecord {
                id: "app_screen".into(),
                company: "Acme Corp".into(),
                title: "Rust Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/777".into(),
                platform: "Greenhouse".into(),
                status: "pending".into(),
                submission_type: "autonomous_browser".into(),
                folder_name: "Acme_777".into(),
                cv_filename: "cv.pdf".into(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: "2026-01-01 00:00:00".into(),
                updated_at: "2026-01-01 00:00:00".into(),
            },
            Some(&db),
        )
        .unwrap();
        let job_id = enqueue_job("app_screen", "greenhouse", 0, Some(&db)).unwrap();
        for (key, val) in [
            (
                "Will you now or in the future require visa sponsorship?",
                "No",
            ),
            ("Are you legally authorized to work?", "Yes"),
            ("What is your notice period?", "30 days"),
            ("Open to relocation", "Yes"),
            ("Salary expectation", "120000"),
            ("Citizenship status", "No"),
            ("Do you hold a security clearance?", "Yes"),
            ("first_name", "ShouldNotClobber"),
            ("legacy_short_key", "Yes"),
        ] {
            transition_job_state(
                &job_id,
                "unknown_question",
                None,
                None,
                Some("question"),
                None,
                None,
                Some(&db),
            )
            .unwrap();
            assert!(resolve_job(&job_id, "answer", val, key, "employer", Some(&db)).unwrap());
        }

        let mut profile = serde_json::json!({
            "first_name": "Ada",
            "last_name": "Lovelace",
            "email": "ada@example.test"
        });
        let approved = load_approved_answers_for_job(&job_id, Some(&db)).unwrap();
        super::merge_approved_answers(&mut profile, &approved);

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="first_name">First Name</label>
            <input id="first_name" name="first_name" required>
            <label for="last_name">Last Name</label>
            <input id="last_name" name="last_name" required>
            <label for="email">Email</label>
            <input id="email" name="email" type="email" required>
            <label for="sponsorship">Will you now or in the future require visa sponsorship?</label>
            <select id="sponsorship" name="sponsorship" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <fieldset>
                <legend>Are you legally authorized to work?</legend>
                <label><input type="radio" id="wa_yes" name="work_authorization" value="yes" required> Yes</label>
                <label><input type="radio" id="wa_no" name="work_authorization" value="no" required> No</label>
            </fieldset>
            <label for="notice">What is your notice period?</label>
            <input id="notice" name="notice_period" type="text" required>
            <label for="salary">Salary expectation</label>
            <input id="salary" name="salary_expectation" type="text">
            <label for="citizenship">Citizenship status</label>
            <select id="citizenship" name="citizenship_status">
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <fieldset>
                <legend>Do you hold a security clearance?</legend>
                <label><input type="radio" id="clr_yes" name="security_clearance" value="yes"> Yes</label>
                <label><input type="radio" id="clr_no" name="security_clearance" value="no"> No</label>
            </fieldset>
            <label><input type="checkbox" id="reloc" name="relocation_consent" required> Open to relocation</label>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        // Pre-populate a text input, select, and radio group to prove fill_form never overwrites filled controls.
        let mut seed_eval = EvaluateParams::new(
            r#"(() => {
                document.getElementById('salary').value = '150000';
                document.getElementById('citizenship').value = 'yes';
                document.getElementById('clr_no').checked = true;
            })()"#,
        );
        seed_eval.context_id = Some(session.execution_context_id);
        seed_eval.return_by_value = Some(true);
        seed_eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        session.page.execute(seed_eval).await.unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/777",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/777");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                firstName: document.getElementById('first_name').value,
                sponsorship: document.getElementById('sponsorship').value,
                workAuthYes: document.getElementById('wa_yes').checked,
                workAuthNo: document.getElementById('wa_no').checked,
                notice: document.getElementById('notice').value,
                salary: document.getElementById('salary').value,
                citizenship: document.getElementById('citizenship').value,
                clearanceYes: document.getElementById('clr_yes').checked,
                clearanceNo: document.getElementById('clr_no').checked,
                relocation: document.getElementById('reloc').checked
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["firstName"], "Ada",
            "must not clobber already-filled first_name"
        );
        assert_eq!(
            dom_state["sponsorship"], "no",
            "approved answer No must fill sponsorship select in Chromium preview"
        );
        assert_eq!(dom_state["workAuthYes"], true);
        assert_eq!(dom_state["workAuthNo"], false);
        assert_eq!(dom_state["notice"], "30 days");
        assert_eq!(
            dom_state["salary"], "150000",
            "must not overwrite already-filled text screening control"
        );
        assert_eq!(
            dom_state["citizenship"], "yes",
            "must not overwrite already-selected screening dropdown"
        );
        assert_eq!(
            dom_state["clearanceYes"], false,
            "must not overwrite already-checked screening radio group"
        );
        assert_eq!(dom_state["clearanceNo"], true);
        assert_eq!(dom_state["relocation"], true);

        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/777",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let first_name_field = report["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "first_name")
            .expect("first_name field in preview report");
        assert_eq!(
            first_name_field["proposed_value"], "Ada",
            "preview report must preserve fixed profile value over approved_answers override"
        );
        let sponsorship_field = report["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "sponsorship")
            .expect("sponsorship field in preview report");
        assert_eq!(sponsorship_field["proposed_value"], "No");
        assert_eq!(sponsorship_field["matched_confidence"], "high");
        let required_unanswered = report["unanswered_questions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|q| q["required"] == true)
            .count();
        assert_eq!(
            required_unanswered, 0,
            "all required screening questions should be answered: {report}"
        );
        assert_eq!(
            report["approvals_needing_exact_question"],
            serde_json::json!([
                {
                    "key": "first_name",
                    "status": "needs the exact question"
                },
                {
                    "key": "legacy_short_key",
                    "status": "needs the exact question"
                }
            ])
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_prefers_option_labels_over_numeric_option_ids() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "first_name": "Ada",
            "last_name": "Lovelace",
            "email": "ada@example.test",
            "approved_answers": {
                "Will you require visa sponsorship?": "Yes",
                "Are you legally authorized to work?": "Yes",
                "Open to relocation?": "No",
                "Citizenship status": "No",
                "Do you hold a security clearance?": "Yes",
                "Export control eligibility": "Yes"
            }
        });

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="sponsorship">Will you require visa sponsorship?</label>
            <select id="sponsorship" name="sponsorship_required" required>
                <option value="">-- Select --</option>
                <option value="1">No</option>
                <option value="2">Yes</option>
            </select>
            <label for="work_auth">Are you legally authorized to work?</label>
            <select id="work_auth" name="work_auth" required>
                <option value="">-- Select --</option>
                <option value="0">Yes</option>
                <option value="1">No</option>
            </select>
            <label for="relocation">Open to relocation?</label>
            <select id="relocation" name="relocation_consent" required>
                <option value="">-- Select --</option>
                <option value="0">No</option>
                <option value="1">Yes</option>
            </select>
            <label for="citizenship">Citizenship status</label>
            <select id="citizenship" name="citizenship_status" required>
                <option value="">-- Select --</option>
                <option value="1">No</option>
                <option value="2">Yes</option>
            </select>
            <fieldset>
                <legend>Do you hold a security clearance?</legend>
                <label><input type="radio" id="clr_1" name="security_clearance" value="1" required> No</label>
                <label><input type="radio" id="clr_2" name="security_clearance" value="2" required> Yes</label>
            </fieldset>
            <label for="export_control">Export control eligibility</label>
            <select id="export_control" name="export_control" required>
                <option value="">-- Select --</option>
                <option value="1">No</option>
                <option value="2">Prefer not to say</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/778",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/778");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                sponsorship: document.getElementById('sponsorship').value,
                sponsorshipText: document.getElementById('sponsorship').selectedOptions[0]?.textContent || '',
                workAuth: document.getElementById('work_auth').value,
                relocation: document.getElementById('relocation').value,
                citizenship: document.getElementById('citizenship').value,
                clearanceNo: document.getElementById('clr_1').checked,
                clearanceYes: document.getElementById('clr_2').checked,
                exportControl: document.getElementById('export_control').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["sponsorship"], "2",
            "approved Yes must select option 2=Yes, not 1=No"
        );
        assert_eq!(dom_state["sponsorshipText"], "Yes");
        assert_eq!(
            dom_state["workAuth"], "0",
            "approved Yes must select reversed option 0=Yes, not 1=No"
        );
        assert_eq!(
            dom_state["relocation"], "0",
            "approved No must select normal option 0=No"
        );
        assert_eq!(
            dom_state["citizenship"], "1",
            "approved No must select option 1=No"
        );
        assert_eq!(dom_state["clearanceYes"], true);
        assert_eq!(dom_state["clearanceNo"], false);
        assert_eq!(
            dom_state["exportControl"], "",
            "numeric value 1=No must never fill approved Yes when no Yes option exists"
        );
        assert!(
            !fill.filled_fields.iter().any(|k| k == "export_control"),
            "unmatched field must not be reported as filled: {:?}",
            fill.filled_fields
        );

        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/778",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            1,
            "expected only export_control unanswered: {report}"
        );
        assert_eq!(unanswered[0]["name"], "export_control");
        assert_eq!(unanswered[0]["question_text"], "Export control eligibility");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_ranks_exact_questions_before_aliases_and_preserves_qualified_answers(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "first_name": "Ada",
            "last_name": "Lovelace",
            "email": "ada@example.test",
            "approved_answers": {
                "Will you require sponsorship?": "Yes",
                "Future sponsorship": "Yes, in the future only",
                "Work authorization timing": "Yes",
                "Relocation timing": "Yes, in the future only"
            }
        });

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="visa_holder">Are you a current visa holder?</label>
            <select id="visa_holder" name="visa_holder">
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="sponsorship_required">Will you require sponsorship?</label>
            <select id="sponsorship_required" name="sponsorship_required" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="future_sponsorship">Future sponsorship</label>
            <select id="future_sponsorship" name="future_sponsorship" required>
                <option value="">-- Select --</option>
                <option value="now">Yes, now</option>
                <option value="no">No</option>
            </select>
            <label for="work_auth_timing">Work authorization timing</label>
            <select id="work_auth_timing" name="work_auth_timing" required>
                <option value="">-- Select --</option>
                <option value="now">Yes, now</option>
                <option value="future">Yes, in the future</option>
                <option value="no">No</option>
            </select>
            <label for="relocation_timing">Relocation timing</label>
            <select id="relocation_timing" name="relocation_timing">
                <option value="">-- Select --</option>
                <option value="now">Yes, now</option>
                <option value="future">Yes, in the future only</option>
                <option value="no">No</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/779",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/779");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                visaHolder: document.getElementById('visa_holder').value,
                sponsorshipRequired: document.getElementById('sponsorship_required').value,
                futureSponsorship: document.getElementById('future_sponsorship').value,
                workAuthTiming: document.getElementById('work_auth_timing').value,
                relocationTiming: document.getElementById('relocation_timing').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["visaHolder"], "",
            "alias visa_holder must not be filled when exact sponsorship_required exists"
        );
        assert_eq!(
            dom_state["sponsorshipRequired"], "yes",
            "exact sponsorship_required field must be filled"
        );
        assert_eq!(
            dom_state["futureSponsorship"], "",
            "qualified answer 'Yes, in the future only' must not select 'Yes, now'"
        );
        assert_eq!(
            dom_state["workAuthTiming"], "",
            "ambiguous bare Yes across 'Yes, now' and 'Yes, in the future' must be left for review"
        );
        assert_eq!(
            dom_state["relocationTiming"], "future",
            "exact qualified label match must still select the matching option"
        );
        assert!(!fill.filled_fields.iter().any(|k| k == "future sponsorship"));
        assert!(!fill
            .filled_fields
            .iter()
            .any(|k| k == "work authorization timing"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_report_uses_filled_control_text_and_keeps_unfilled_required_fields_unanswered(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        // Profile default is "No", while exact question approval selects the exact option label.
        let profile = serde_json::json!({
            "first_name": "Ada",
            "last_name": "Lovelace",
            "email": "ada@example.test",
            "sponsorship_required": "No",
            "approved_answers": {
                "Will you require sponsorship?": "Yes, I require sponsorship"
            }
        });

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="sponsorship_required">Will you require sponsorship?</label>
            <select id="sponsorship_required" name="sponsorship_required" required>
                <option value="">-- Select --</option>
                <option value="1">No, I do not</option>
                <option value="2">Yes, I require sponsorship</option>
            </select>
            <label for="visa_status">Current visa category</label>
            <select id="visa_status" name="visa_status" required>
                <option value="">-- Select --</option>
                <option value="h1b">H-1B</option>
                <option value="l1">L-1</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/780",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/780");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                sponsorshipVal: document.getElementById('sponsorship_required').value,
                visaVal: document.getElementById('visa_status').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["sponsorshipVal"], "2");
        assert_eq!(dom_state["visaVal"], "");

        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/780",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let fields = report["fields"].as_array().unwrap();
        let sponsorship_field = fields
            .iter()
            .find(|f| f["name"] == "sponsorship_required")
            .expect("sponsorship_required in preview report");
        assert_eq!(
            sponsorship_field["proposed_value"], "Yes, I require sponsorship",
            "preview report must reflect the actually selected control text from the job approval, not profile default No"
        );
        assert_eq!(sponsorship_field["matched_confidence"], "high");

        let visa_field = fields
            .iter()
            .find(|f| f["name"] == "visa_status")
            .expect("visa_status in preview report");
        assert_eq!(
            visa_field["proposed_value"],
            serde_json::Value::Null,
            "unfilled required alias field must not borrow proposed_value from sponsorship_required"
        );
        assert_eq!(visa_field["matched_confidence"], "none");

        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            1,
            "unfilled required visa_status must remain in unanswered_questions: {report}"
        );
        assert_eq!(unanswered[0]["name"], "visa_status");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_shared_name_checkboxes_record_only_selected_box() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Select consents": "Terms"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <fieldset>
                <legend>Select consents</legend>
                <label><input type="checkbox" id="c_terms" name="consents[]" value="terms" required> Terms</label>
                <label><input type="checkbox" id="c_privacy" name="consents[]" value="privacy" required> Privacy</label>
            </fieldset>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/781",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/781");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                terms: document.getElementById('c_terms').checked,
                privacy: document.getElementById('c_privacy').checked
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["terms"], true);
        assert_eq!(dom_state["privacy"], false);

        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/781",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let fields = report["fields"].as_array().unwrap();
        let terms_field = fields
            .iter()
            .find(|f| f["label"] == "Terms")
            .expect("Terms checkbox in report");
        let privacy_field = fields
            .iter()
            .find(|f| f["label"] == "Privacy")
            .expect("Privacy checkbox in report");
        assert_eq!(terms_field["proposed_value"], "Terms");
        assert_eq!(
            privacy_field["proposed_value"],
            serde_json::Value::Null,
            "unchecked required Privacy checkbox must not be marked filled"
        );
        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            1,
            "unchecked required Privacy checkbox must remain in unanswered_questions: {report}"
        );
        assert_eq!(unanswered[0]["label"], "Privacy");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_rejects_invalid_date_input_value_when_dom_stays_empty() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Start date": "Immediate",
                "Available date": "2026-06-01"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="start_date">Start date</label>
            <input id="start_date" name="start_date" type="date" required>
            <label for="available_date">Available date</label>
            <input id="available_date" name="available_date" type="date" required>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/782",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/782");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                startDate: document.getElementById('start_date').value,
                availableDate: document.getElementById('available_date').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["startDate"], "");
        assert_eq!(dom_state["availableDate"], "2026-06-01");
        assert!(
            !fill.filled_fields.iter().any(|k| k == "start date"),
            "rejected date input value 'Immediate' must not be reported as filled: {:?}",
            fill.filled_fields
        );
        assert!(fill.filled_fields.iter().any(|k| k == "available date"));

        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/782",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            1,
            "start_date rejected by date input must remain unanswered: {report}"
        );
        assert_eq!(unanswered[0]["name"], "start_date");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_resolves_exact_approved_answers_across_all_keys_before_aliases(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        // Short keys do not match any form; a site-bound field id matches only on the same site.
        let profile = serde_json::json!({
            "approved_answers": {
                "sponsorship_required": "Yes",
                "field:other.example:visa_holder": "Yes",
                "field:boards.greenhouse.io:visa_holder": "No"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="visa_holder">Are you a current visa holder?</label>
            <select id="visa_holder" name="visa_holder" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/783",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/783");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(r#"document.getElementById('visa_holder').value"#);
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_val = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_val, "no",
            "exact visa_holder=No must beat alias sponsorship_required=Yes across approved answers"
        );
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/783",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["fields"][0]["proposed_value"], "No");
        assert_eq!(
            report["approvals_needing_exact_question"],
            serde_json::json!([
                {
                    "key": "sponsorship_required",
                    "status": "needs the exact question"
                }
            ])
        );
    }

    #[test]
    fn job_completed_event_payload_omits_candidate_values_and_stores_only_field_names() {
        let report = crate::adapters::AdapterFillReport {
            adapter: "greenhouse".into(),
            filled_fields: vec!["email".into(), "salary_expectation".into()],
            filled_controls: vec![
                crate::adapters::FilledControl {
                    key: "email".into(),
                    control_indices: vec![0],
                    name: "email".into(),
                    id: "email".into(),
                    field_type: "email".into(),
                    value: "ada.secret@example.test".into(),
                },
                crate::adapters::FilledControl {
                    key: "salary_expectation".into(),
                    control_indices: vec![1],
                    name: "salary".into(),
                    id: "salary".into(),
                    field_type: "text".into(),
                    value: "145000 EUR".into(),
                },
            ],
            uploaded_cv: false,
            submitted: false,
            confirmation_text: None,
        };
        let details = serde_json::to_value(&report).unwrap();
        let serialized = details.to_string();
        assert_eq!(
            details["filled_fields"],
            serde_json::json!(["email", "salary_expectation"])
        );
        assert!(
            details.get("filled_controls").is_none(),
            "serialized completion event must not include filled_controls: {serialized}"
        );
        assert!(
            !serialized.contains("ada.secret@example.test"),
            "candidate email must never be serialized into completion events: {serialized}"
        );
        assert!(
            !serialized.contains("145000 EUR"),
            "candidate salary must never be serialized into completion events: {serialized}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_reserves_unusable_exact_approval_and_blocks_broad_word_aliases(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Are you a current visa holder?": "Yes, pending",
                "sponsorship_required": "No",
                "salary_expectation": "82000"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="visa_holder">Are you a current visa holder?</label>
            <select id="visa_holder" name="visa_holder" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="current_salary">Current salary</label>
            <input id="current_salary" name="current_salary" type="text" required>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/784",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/784");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                visaHolder: document.getElementById('visa_holder').value,
                currentSalary: document.getElementById('current_salary').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["visaHolder"], "",
            "unusable exact approval visa_holder='Yes, pending' must reserve the control so sponsorship_required=No never fills it"
        );
        assert_eq!(
            dom_state["currentSalary"], "",
            "salary_expectation must not fill Current salary via broad word alias"
        );
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/784",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 2);
        assert_eq!(
            report["approvals_needing_exact_question"],
            serde_json::json!([
                {
                    "key": "salary_expectation",
                    "status": "needs the exact question"
                },
                {
                    "key": "sponsorship_required",
                    "status": "needs the exact question"
                }
            ])
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_prefers_job_scope_over_global_across_punctuation_variants() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
        use job_applier_core::db::{init_db, upsert_application, ApplicationRecord};
        use job_applier_core::queue::{enqueue_job, resolve_job, transition_job_state};

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("scope_precedence.db");
        init_db(Some(&db)).unwrap();
        upsert_application(
            &ApplicationRecord {
                id: "app_scope_prec".into(),
                company: "Acme Corp".into(),
                title: "Rust Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/785".into(),
                platform: "Greenhouse".into(),
                status: "pending".into(),
                submission_type: "autonomous_browser".into(),
                folder_name: "Acme_785".into(),
                cv_filename: "cv.pdf".into(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: "2026-01-01 00:00:00".into(),
                updated_at: "2026-01-01 00:00:00".into(),
            },
            Some(&db),
        )
        .unwrap();
        let job_id = enqueue_job("app_scope_prec", "greenhouse", 0, Some(&db)).unwrap();
        for (key, val, scope) in [
            ("Work authorization?", "No", "global"),
            ("Work authorization * (required):", "Yes", "job"),
        ] {
            transition_job_state(
                &job_id,
                "unknown_question",
                None,
                None,
                Some("question"),
                None,
                None,
                Some(&db),
            )
            .unwrap();
            assert!(resolve_job(&job_id, "answer", val, key, scope, Some(&db)).unwrap());
        }

        let mut profile = serde_json::json!({});
        let approved =
            job_applier_core::queue::load_scoped_approved_answers_for_job(&job_id, Some(&db))
                .unwrap();
        super::merge_scoped_approved_answers(&mut profile, &approved);

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="work_auth">Work authorization</label>
            <select id="work_auth" name="work_auth" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/785",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/785");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(r#"document.getElementById('work_auth').value"#);
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_val = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_val, "yes",
            "job-specific work_auth=Yes must beat global work-auth=No"
        );
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/785",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["fields"][0]["proposed_value"], "Yes");

        // Unresolved same-scope tie with conflicting values must stay empty.
        let tie_profile = serde_json::json!({
            "approved_answers": {
                "Work authorization?": "No",
                "Work authorization *": "Yes"
            }
        });
        let mut tie_session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let tie_safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/785",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(tie_session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let tie_fill = adapter
            .fill_form(
                &tie_session.page,
                &tie_safety,
                &tie_profile,
                None,
                "",
                false,
            )
            .await
            .unwrap();
        let mut tie_eval = EvaluateParams::new(r#"document.getElementById('work_auth').value"#);
        tie_eval.context_id = Some(tie_session.execution_context_id);
        tie_eval.return_by_value = Some(true);
        tie_eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let tie_val = tie_session
            .page
            .execute(tie_eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        tie_session.close().await.unwrap();
        assert_eq!(
            tie_val, "",
            "same-scope conflicting punctuation variants must leave control empty"
        );
        let tie_report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/785",
            &tie_profile,
            "",
            None,
            &snapshot,
            &tie_fill,
        )
        .unwrap();
        assert_eq!(
            tie_report["unanswered_questions"].as_array().unwrap().len(),
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_rejects_duplicate_option_values_and_arbitrary_numeric_option_ids(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Will you require sponsorship?": "Yes",
                "Number of dependents": "1"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="sponsorship_required">Will you require sponsorship?</label>
            <select id="sponsorship_required" name="sponsorship_required" required>
                <option value="">-- Select --</option>
                <option value="1">No</option>
                <option value="1">Yes</option>
            </select>
            <label for="dependents">Number of dependents</label>
            <select id="dependents" name="dependents" required>
                <option value="">-- Select --</option>
                <option value="1">None</option>
                <option value="2">One</option>
                <option value="3">Two</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/786",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/786");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                sponsorshipVal: document.getElementById('sponsorship_required').value,
                dependentsVal: document.getElementById('dependents').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["sponsorshipVal"], "",
            "duplicate option value='1' for both No and Yes must leave select empty"
        );
        assert_eq!(
            dom_state["dependentsVal"], "",
            "approval '1' must not match arbitrary option value='1' labeled None"
        );
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/786",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn job_completed_event_redacts_free_text_question_keys_in_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("event_redaction.db");
        job_applier_core::db::init_db(Some(&db)).unwrap();

        let report = crate::adapters::AdapterFillReport {
            adapter: "greenhouse".into(),
            filled_fields: vec![
                "email".into(),
                "can we contact fixture@example.test about this job?".into(),
            ],
            filled_controls: vec![],
            uploaded_cv: false,
            submitted: false,
            confirmation_text: None,
        };
        let details = super::job_completed_event_details(&report);
        job_applier_core::queue::record_event(
            Some("job_redact"),
            Some("app_redact"),
            "job_completed",
            "INFO",
            "filled_only",
            "Filled 2 fields (submitted=false)",
            Some(&details),
            Some(&db),
        )
        .unwrap();

        let conn = job_applier_core::db::get_connection(Some(&db)).unwrap();
        let raw_json: String = conn
            .query_row(
                "SELECT details_json FROM automation_events WHERE job_id = 'job_redact' AND event_type = 'job_completed';",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !raw_json.contains("fixture@example.test"),
            "free-text question key containing PII must not be stored in SQLite events: {raw_json}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(parsed["filled_fields"], serde_json::json!(["email"]));
        assert_eq!(parsed["custom_questions_filled_count"], 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_rejects_natively_invalid_input_values() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Years of experience": "99",
                "Earliest start": "2020-01-01",
                "Reference email": "No"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="years_experience">Years of experience</label>
            <input id="years_experience" name="years_experience" type="number" min="0" max="50" required>
            <label for="earliest_start">Earliest start</label>
            <input id="earliest_start" name="earliest_start" type="date" min="2026-01-01" required>
            <label for="ref_email">Reference email</label>
            <input id="ref_email" name="ref_email" type="email" required>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/787",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/787");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                years: document.getElementById('years_experience').value,
                start: document.getElementById('earliest_start').value,
                email: document.getElementById('ref_email').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["years"], "");
        assert_eq!(dom_state["start"], "");
        assert_eq!(dom_state["email"], "");
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/787",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(
            report["unanswered_questions"].as_array().unwrap().len(),
            3,
            "all three natively invalid inputs must remain unanswered: {report}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_scopes_radios_by_form_and_tracks_shared_name_checkboxes_independently(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Work auth A": "Yes",
                "Accept terms": "Yes",
                "Accept privacy": "Yes"
            }
        });
        let raw_html = r#"<!doctype html><html><body>
            <form id="form_a">
                <fieldset>
                    <legend>Work auth A</legend>
                    <label><input type="radio" id="a_yes" name="choice" value="yes" required> Yes</label>
                    <label><input type="radio" id="a_no" name="choice" value="no" required> No</label>
                </fieldset>
                <fieldset>
                    <legend>Select consents</legend>
                    <label><input type="checkbox" id="c_terms" name="consents[]" value="terms" required> Accept terms</label>
                    <label><input type="checkbox" id="c_privacy" name="consents[]" value="privacy" required> Accept privacy</label>
                </fieldset>
            </form>
            <form id="form_b">
                <fieldset>
                    <legend>Relocation B</legend>
                    <label><input type="radio" id="b_yes" name="choice" value="yes" required> Yes</label>
                    <label><input type="radio" id="b_no" name="choice" value="no" required> No</label>
                </fieldset>
            </form>
        </body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/788",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/788");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                aYes: document.getElementById('a_yes').checked,
                bYes: document.getElementById('b_yes').checked,
                terms: document.getElementById('c_terms').checked,
                privacy: document.getElementById('c_privacy').checked
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["aYes"], true);
        assert_eq!(dom_state["bYes"], false);
        assert_eq!(dom_state["terms"], true, "Terms checkbox must be checked");
        assert_eq!(
            dom_state["privacy"], true,
            "Privacy checkbox must also be checked independently"
        );

        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/788",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            2,
            "form_b radio controls must stay unanswered even though form_a shares name='choice': {report}"
        );
        assert_eq!(unanswered[0]["question_text"], "Relocation B");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_ashby_reserves_approved_textarea_before_generic_cover_letter_selector(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Notice period": "60 days"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="notice_period">Notice period</label>
            <textarea id="notice_period" name="notice_period" required></textarea>
            <label for="cover_letter">Cover letter</label>
            <textarea id="cover_letter" name="cover_letter"></textarea>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://jobs.ashbyhq.com/acme/789",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://jobs.ashbyhq.com/acme/789");
        let fill = adapter
            .fill_form(
                &session.page,
                &safety,
                &profile,
                None,
                "Dear hiring team,",
                false,
            )
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                notice: document.getElementById('notice_period').value,
                cover: document.getElementById('cover_letter').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["notice"], "60 days");
        assert_eq!(dom_state["cover"], "Dear hiring team,");
        let report = build_preview_report(
            "https://jobs.ashbyhq.com/acme/789",
            &profile,
            "Dear hiring team,",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["fields"][0]["proposed_value"], "60 days");
        assert_eq!(report["fields"][1]["proposed_value"], "Dear hiring team,");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_file_upload_only_marks_uploaded_file_control_filled() {
        let dir = tempfile::tempdir().unwrap();
        let cv_path = dir.path().join("candidate_cv.pdf");
        std::fs::write(&cv_path, b"%PDF-1.4\n").unwrap();

        let profile = serde_json::json!({});
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="resume">Resume</label>
            <input id="resume" name="resume" type="file" required>
            <label for="transcript">Transcript</label>
            <input id="transcript" name="transcript" type="file" required>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/790",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/790");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, Some(&cv_path), "", false)
            .await
            .unwrap();
        session.close().await.unwrap();

        assert!(fill.uploaded_cv);
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/790",
            &profile,
            "",
            Some(&cv_path),
            &snapshot,
            &fill,
        )
        .unwrap();
        let fields = report["fields"].as_array().unwrap();
        assert_eq!(fields[0]["proposed_value"], "candidate_cv.pdf");
        assert_eq!(
            fields[1]["proposed_value"],
            serde_json::Value::Null,
            "second file input (Transcript) must not inherit Resume upload: {report}"
        );
        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            1,
            "unfilled required Transcript file input must stay unanswered: {report}"
        );
        assert_eq!(unanswered[0]["name"], "transcript");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_leaves_opposite_polarity_sponsorship_question_empty() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "sponsorship_required": "Yes",
                "Will you now or in the future require visa sponsorship?": "Yes",
                "Do you currently require visa sponsorship?": "No",
                "Are you willing to relocate?": "Yes"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="sponsorship_q">Can you work without sponsorship?</label>
            <select id="sponsorship_q" name="sponsorship_q" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="confirm_no_sponsorship">I confirm that visa sponsorship is not required</label>
            <select id="confirm_no_sponsorship" name="confirm_no_sponsorship" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="current_sponsorship">Do you currently require visa sponsorship?</label>
            <select id="current_sponsorship" name="current_sponsorship" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="future_sponsorship_q">Will you require visa sponsorship in the future?</label>
            <select id="future_sponsorship_q" name="future_sponsorship_q" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="reloc_assist">Do you require relocation assistance?</label>
            <select id="reloc_assist" name="reloc_assist" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="reloc_willing">Are you willing to relocate?</label>
            <select id="reloc_willing" name="reloc_willing" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/791",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/791");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                withoutSponsorship: document.getElementById('sponsorship_q').value,
                confirmNotRequired: document.getElementById('confirm_no_sponsorship').value,
                currentSponsorship: document.getElementById('current_sponsorship').value,
                futureSponsorship: document.getElementById('future_sponsorship_q').value,
                relocAssist: document.getElementById('reloc_assist').value,
                relocWilling: document.getElementById('reloc_willing').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["withoutSponsorship"], "");
        assert_eq!(
            dom_state["confirmNotRequired"], "",
            "'I confirm that visa sponsorship is not required' must stay empty without exact approval"
        );
        assert_eq!(dom_state["currentSponsorship"], "no");
        assert_eq!(
            dom_state["futureSponsorship"], "",
            "current sponsorship approval must not fill future sponsorship question"
        );
        assert_eq!(
            dom_state["relocAssist"], "",
            "willing to relocate approval must not fill relocation assistance question"
        );
        assert_eq!(dom_state["relocWilling"], "yes");
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/791",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 4);
        assert_eq!(
            report["approvals_needing_exact_question"],
            serde_json::json!([
                {
                    "key": "sponsorship_required",
                    "status": "needs the exact question"
                }
            ])
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_job_checkbox_refusal_beats_global_group_approval_and_label_values_work(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let raw_html = r#"<!doctype html><html><body><form>
            <fieldset>
                <legend>Select consents</legend>
                <label><input type="checkbox" id="c_terms" name="consents[]" value="terms" required> Accept terms</label>
                <label><input type="checkbox" id="c_privacy" name="consents[]" value="privacy" required> Accept privacy</label>
            </fieldset>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let allow_mutation = || Ok(true);
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/792");

        // Part A (blocker): global Select consents=Accept terms vs job-specific Accept terms=No -> stays unchecked.
        let mut refusal_profile = serde_json::json!({});
        super::merge_scoped_approved_answers(
            &mut refusal_profile,
            &[
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Select consents".into(),
                    value: "Accept terms".into(),
                    scope_rank: 1,
                },
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Accept terms".into(),
                    value: "No".into(),
                    scope_rank: 3,
                },
            ],
        );
        let mut session_a = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let safety_a = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/792",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session_a.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let fill_a = adapter
            .fill_form(
                &session_a.page,
                &safety_a,
                &refusal_profile,
                None,
                "",
                false,
            )
            .await
            .unwrap();
        let mut eval_a = EvaluateParams::new(
            r#"({ terms: document.getElementById('c_terms').checked, privacy: document.getElementById('c_privacy').checked })"#,
        );
        eval_a.context_id = Some(session_a.execution_context_id);
        eval_a.return_by_value = Some(true);
        eval_a.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_a = session_a
            .page
            .execute(eval_a)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session_a.close().await.unwrap();
        assert_eq!(
            dom_a["terms"], false,
            "job-specific terms=No must override global consents=Terms for physical checkbox"
        );
        assert_eq!(dom_a["privacy"], false);
        let report_a = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/792",
            &refusal_profile,
            "",
            None,
            &snapshot,
            &fill_a,
        )
        .unwrap();
        assert_eq!(
            report_a["unanswered_questions"].as_array().unwrap().len(),
            2
        );

        // Part B: direct single-checkbox match requires a clear yes; non-boolean values stay unchecked.
        let label_profile = serde_json::json!({
            "approved_answers": {
                "Accept terms": "Accept terms",
                "Accept privacy": "Accept privacy"
            }
        });
        let mut session_b = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let safety_b = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/792",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session_b.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let fill_b = adapter
            .fill_form(&session_b.page, &safety_b, &label_profile, None, "", false)
            .await
            .unwrap();
        let mut eval_b = EvaluateParams::new(
            r#"({ terms: document.getElementById('c_terms').checked, privacy: document.getElementById('c_privacy').checked })"#,
        );
        eval_b.context_id = Some(session_b.execution_context_id);
        eval_b.return_by_value = Some(true);
        eval_b.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_b = session_b
            .page
            .execute(eval_b)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session_b.close().await.unwrap();
        assert_eq!(
            dom_b["terms"], false,
            "non-boolean value on a single checkbox must stay unchecked"
        );
        assert_eq!(
            dom_b["privacy"], false,
            "non-boolean value on a single checkbox must stay unchecked"
        );
        let report_b = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/792",
            &label_profile,
            "",
            None,
            &snapshot,
            &fill_b,
        )
        .unwrap();
        assert_eq!(
            report_b["unanswered_questions"].as_array().unwrap().len(),
            2
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_ashby_reserves_ambiguous_screening_textareas_before_cover_letter(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Notice period": "60 days"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="notice_a">Notice period</label>
            <textarea id="notice_a" name="notice_a" required></textarea>
            <label for="notice_b">Notice period</label>
            <textarea id="notice_b" name="notice_b" required></textarea>
            <label for="cover_letter">Cover letter</label>
            <textarea id="cover_letter" name="cover_letter"></textarea>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://jobs.ashbyhq.com/acme/793",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://jobs.ashbyhq.com/acme/793");
        let fill = adapter
            .fill_form(
                &session.page,
                &safety,
                &profile,
                None,
                "Dear hiring team,",
                false,
            )
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                noticeA: document.getElementById('notice_a').value,
                noticeB: document.getElementById('notice_b').value,
                cover: document.getElementById('cover_letter').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["noticeA"], "",
            "first ambiguous notice_period textarea must stay reserved and empty"
        );
        assert_eq!(
            dom_state["noticeB"], "",
            "second ambiguous notice_period textarea must stay reserved and empty"
        );
        assert_eq!(
            dom_state["cover"], "Dear hiring team,",
            "generic Ashby textarea selector must skip reserved ambiguous screening textareas"
        );
        let report = build_preview_report(
            "https://jobs.ashbyhq.com/acme/793",
            &profile,
            "Dear hiring team,",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_blocks_short_keys_from_profile_fields_and_reports_them() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        // Profile has NO first_name; approvals contain legacy short keys first_name and authorized.
        let mut profile = serde_json::json!({});
        let mut answers = std::collections::HashMap::new();
        answers.insert("first_name".to_string(), "Ada".to_string());
        answers.insert("authorized".to_string(), "Yes".to_string());
        super::merge_approved_answers(&mut profile, &answers);

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="first_employer">What is your first employer?</label>
            <input id="first_employer" name="first_employer" type="text" required>
            <label for="authorized_q">Authorized</label>
            <select id="authorized_q" name="authorized_q" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://careers.example.test/jobs/801",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://careers.example.test/jobs/801");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                firstEmployer: document.getElementById('first_employer').value,
                authorized: document.getElementById('authorized_q').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["firstEmployer"], "",
            "first_name approval must never leak into profile fields or fill 'What is your first employer?'"
        );
        assert_eq!(
            dom_state["authorized"], "",
            "single-word legacy key 'authorized' must not fill 'Authorized'"
        );
        let report = build_preview_report(
            "https://careers.example.test/jobs/801",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(
            report["approvals_needing_exact_question"],
            serde_json::json!([
                { "key": "authorized", "status": "needs the exact question" },
                { "key": "first_name", "status": "needs the exact question" }
            ])
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_rejects_hidden_or_conflicting_aria_labels() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Will you NOT need sponsorship?": "Yes"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <span id="dup_lbl" hidden>Will you NOT need sponsorship?</span>
            <span id="dup_lbl">Will you need sponsorship?</span>
            <label for="spons_q">Will you need sponsorship?</label>
            <select id="spons_q" name="spons_q" aria-labelledby="dup_lbl" required>
                <option value="">-- Select --</option>
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/802",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/802");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(r#"document.getElementById('spons_q').value"#);
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_val = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_val, "",
            "hidden or conflicting aria-labelledby must never reverse the visible prompt"
        );
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/802",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_isolates_checkbox_and_radio_groups_and_rejects_duplicate_prompts(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Which office do you want?": "Berlin",
                "Split question A": "Yes",
                "Preferred office": "Berlin"
            }
        });
        let raw_html = r#"<!doctype html><html><body>
            <form id="f1">
                <fieldset>
                    <legend>Which office do you want?</legend>
                    <label><input type="checkbox" id="want_lon" name="offices[]" value="lon"> London</label>
                    <label><input type="checkbox" id="want_par" name="offices[]" value="par"> Paris</label>
                </fieldset>
                <fieldset>
                    <legend>Split question A</legend>
                    <label><input type="radio" id="split_a_yes" name="split_choice" value="yes"> Yes</label>
                </fieldset>
                <fieldset>
                    <legend>Split question B</legend>
                    <label><input type="radio" id="split_b_no" name="split_choice" value="no"> No</label>
                </fieldset>
                <fieldset>
                    <legend>Preferred office</legend>
                    <label><input type="checkbox" id="dup1_lon" name="pref1[]" value="lon"> London</label>
                    <label><input type="checkbox" id="dup1_par" name="pref1[]" value="par"> Paris</label>
                </fieldset>
                <fieldset>
                    <legend>Preferred office</legend>
                    <label><input type="checkbox" id="dup2_ber" name="pref2[]" value="ber"> Berlin</label>
                    <label><input type="checkbox" id="dup2_mad" name="pref2[]" value="mad"> Madrid</label>
                </fieldset>
            </form>
            <form id="f2">
                <fieldset>
                    <legend>Which office do you refuse?</legend>
                    <label><input type="checkbox" id="refuse_ber" name="offices[]" value="ber"> Berlin</label>
                    <label><input type="checkbox" id="refuse_mad" name="offices[]" value="mad"> Madrid</label>
                </fieldset>
            </form>
        </body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/803",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/803");
        let _fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                refuseBer: document.getElementById('refuse_ber').checked,
                splitAYes: document.getElementById('split_a_yes').checked,
                dup2Ber: document.getElementById('dup2_ber').checked
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["refuseBer"], false,
            "approval for 'Which office do you want?' must not check Berlin under 'Which office do you refuse?'"
        );
        assert_eq!(
            dom_state["splitAYes"], false,
            "radios sharing one name split across two legends must remain unchecked"
        );
        assert_eq!(
            dom_state["dup2Ber"], false,
            "duplicate checkbox prompts must stay empty even when only one group offers the option"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_resolves_checkbox_group_no_and_scope_conflicts_at_question_level(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let raw_html = r#"<!doctype html><html><body><form>
            <fieldset>
                <legend>Need visa sponsorship?</legend>
                <label><input type="checkbox" id="cb_yes" name="need_visa[]" value="yes"> Yes</label>
                <label><input type="checkbox" id="cb_no" name="need_visa[]" value="no"> No</label>
            </fieldset>
            <fieldset>
                <legend>Preferred region?</legend>
                <label><input type="checkbox" id="reg_n" name="region[]" value="north"> North</label>
                <label><input type="checkbox" id="reg_s" name="region[]" value="south"> South</label>
            </fieldset>
            <fieldset>
                <legend>Conflict region?</legend>
                <label><input type="checkbox" id="conf_n" name="conflict_region[]" value="north"> North</label>
                <label><input type="checkbox" id="conf_s" name="conflict_region[]" value="south"> South</label>
            </fieldset>
        </form></body></html>"#;

        let mut profile = serde_json::json!({});
        super::merge_scoped_approved_answers(
            &mut profile,
            &[
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Need visa sponsorship?".into(),
                    value: "No".into(),
                    scope_rank: 1,
                },
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Preferred region?".into(),
                    value: "North".into(),
                    scope_rank: 1,
                },
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Preferred region? *".into(),
                    value: "South".into(),
                    scope_rank: 3,
                },
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Conflict region?".into(),
                    value: "North".into(),
                    scope_rank: 1,
                },
                job_applier_core::queue::ScopedApprovedAnswer {
                    key: "Conflict region? *".into(),
                    value: "South".into(),
                    scope_rank: 1,
                },
            ],
        );

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/804",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/804");
        let _fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                cbYes: document.getElementById('cb_yes').checked,
                cbNo: document.getElementById('cb_no').checked,
                regN: document.getElementById('reg_n').checked,
                regS: document.getElementById('reg_s').checked,
                confN: document.getElementById('conf_n').checked,
                confS: document.getElementById('conf_s').checked
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(dom_state["cbYes"], false);
        assert_eq!(
            dom_state["cbNo"], true,
            "approved 'No' on a Yes/No checkbox group must check the 'No' box"
        );
        assert_eq!(
            dom_state["regN"], false,
            "global North must not be checked when job-scoped South wins"
        );
        assert_eq!(dom_state["regS"], true);
        assert_eq!(
            dom_state["confN"], false,
            "same-scope conflicting choices must check neither box"
        );
        assert_eq!(
            dom_state["confS"], false,
            "same-scope conflicting choices must check neither box"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_binds_field_id_to_snapshot_host_and_exact_case_sensitive_id()
    {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        // Snapshot host is job-boards.greenhouse.io (after redirect from boards.greenhouse.io).
        let profile = serde_json::json!({
            "approved_answers": {
                "field:boards.greenhouse.io:WrongHost": "Yes",
                "field:job-boards.greenhouse.io:ABC": "Yes",
                "field:job-boards.greenhouse.io:NameOnly": "Yes"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="WrongHost">Wrong host field</label>
            <input id="WrongHost" name="WrongHost" type="text">
            <label for="abc">Lowercase id field</label>
            <input id="abc" name="abc" type="text">
            <label for="actual_id">Name only match field</label>
            <input id="actual_id" name="NameOnly" type="text">
            <label for="ABC">Exact id field</label>
            <input id="ABC" name="other_name" type="text">
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://job-boards.greenhouse.io/acme/jobs/805",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter =
            crate::adapters::select_adapter("https://job-boards.greenhouse.io/acme/jobs/805");
        let _fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                wrongHost: document.getElementById('WrongHost').value,
                lowerId: document.getElementById('abc').value,
                nameOnly: document.getElementById('actual_id').value,
                exactId: document.getElementById('ABC').value
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            super::resolve_snapshot_url(
                Some("https://job-boards.greenhouse.io/acme/jobs/805"),
                "https://boards.greenhouse.io/acme/jobs/805"
            ),
            "https://job-boards.greenhouse.io/acme/jobs/805"
        );
        assert_eq!(dom_state["wrongHost"], "");
        assert_eq!(
            dom_state["lowerId"], "",
            "field-ID approval ABC must not match lowercase id='abc'"
        );
        assert_eq!(
            dom_state["nameOnly"], "",
            "field-ID approval must compare actual id, not name when id differs"
        );
        assert_eq!(
            dom_state["exactId"], "Yes",
            "exact case-sensitive id='ABC' on matching snapshot host must fill"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_rechecks_approval_expiry_at_fill_time() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
        use job_applier_core::db::{
            get_connection, init_db, upsert_application, ApplicationRecord,
        };
        use job_applier_core::queue::{enqueue_job, resolve_job, transition_job_state};

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fill_time_expiry.db");
        init_db(Some(&db)).unwrap();
        upsert_application(
            &ApplicationRecord {
                id: "app_fill_exp".into(),
                company: "Acme Corp".into(),
                title: "Rust Engineer".into(),
                job_url: "https://boards.greenhouse.io/acme/jobs/806".into(),
                platform: "Greenhouse".into(),
                status: "pending".into(),
                submission_type: "autonomous_browser".into(),
                folder_name: "Acme_806".into(),
                cv_filename: "cv.pdf".into(),
                has_cover_letter: false,
                proof_screenshot: String::new(),
                notes: String::new(),
                has_artifacts: false,
                created_at: "2026-01-01 00:00:00".into(),
                updated_at: "2026-01-01 00:00:00".into(),
            },
            Some(&db),
        )
        .unwrap();
        let job_id = enqueue_job("app_fill_exp", "greenhouse", 0, Some(&db)).unwrap();
        transition_job_state(
            &job_id,
            "unknown_question",
            None,
            None,
            Some("question"),
            None,
            None,
            Some(&db),
        )
        .unwrap();
        assert!(resolve_job(
            &job_id,
            "answer",
            "30 days",
            "What is your notice period?",
            "job",
            Some(&db)
        )
        .unwrap());

        // Simulate stale pre-launch profile loaded before the approval expired.
        let mut stale_profile = serde_json::json!({});
        let pre_launch =
            job_applier_core::queue::load_scoped_approved_answers_for_job(&job_id, Some(&db))
                .unwrap();
        super::merge_scoped_approved_answers(&mut stale_profile, &pre_launch);

        // Expire the approval in SQLite before fill time.
        get_connection(Some(&db))
            .unwrap()
            .execute(
                "UPDATE approved_answers SET expires_at = '2021-01-01 00:00:00' WHERE question_key = 'what is your notice period?';",
                [],
            )
            .unwrap();

        let raw_html = r#"<!doctype html><html><body><form>
            <label for="notice">What is your notice period?</label>
            <input id="notice" name="notice" type="text" required>
        </form></body></html>"#;
        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let job = job_applier_core::queue::AutomationJob {
            id: job_id.clone(),
            app_id: "app_fill_exp".into(),
            adapter: "greenhouse".into(),
            adapter_version: "1.0.0".into(),
            state: "filling".into(),
            priority: 0,
            lease_owner: Some("test-worker".into()),
            lease_expires_at: None,
            fencing_generation: 1,
            checkpoint: None,
            attempt_count: 1,
            max_retries: 1,
            next_retry_at: None,
            error_code: None,
            error_message: None,
            is_cancelled: false,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let app_folder = dir.path().join("artifacts");
        let allow_mutation = || Ok(true);
        let live_page_clone = session.page.clone();
        let input = super::OfflinePreviewInput {
            live_page: &live_page_clone,
            app_folder: &app_folder,
            job_url: "https://boards.greenhouse.io/acme/jobs/806",
            profile: &stale_profile,
            cv_path: None,
            cover_letter: "",
            job: &job,
            worker_id: "test-worker",
            custom_db_path: Some(&db),
            mutation_guard: &allow_mutation,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/806");
        let (_fill, report, _png) =
            super::fill_offline_preview(adapter.as_ref(), &input, &snapshot, &mut session)
                .await
                .unwrap();

        let mut eval = EvaluateParams::new(r#"document.getElementById('notice').value"#);
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_val = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_val, "",
            "approval that expired between pre-launch load and fill time must not be filled"
        );
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_treats_case_different_free_text_answers_as_conflict() {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({
            "approved_answers": {
                "Referral code": "ABC",
                "Referral code *": "abc"
            }
        });
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="ref_code">Referral code</label>
            <input id="ref_code" name="ref_code" type="text" required>
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://boards.greenhouse.io/acme/jobs/807",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://boards.greenhouse.io/acme/jobs/807");
        let fill = adapter
            .fill_form(&session.page, &safety, &profile, None, "", false)
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(r#"document.getElementById('ref_code').value"#);
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_val = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_val, "",
            "case-different same-scope free-text answers ABC vs abc must conflict and leave field empty"
        );
        let report = build_preview_report(
            "https://boards.greenhouse.io/acme/jobs/807",
            &profile,
            "",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        assert_eq!(report["unanswered_questions"].as_array().unwrap().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_chromium_preview_ashby_skips_unapproved_textarea_clears_placeholderless_select_and_reports_optional_unanswered(
    ) {
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let profile = serde_json::json!({});
        let raw_html = r#"<!doctype html><html><body><form>
            <label for="why_left">Why did you leave your last job?</label>
            <textarea id="why_left" name="why_left"></textarea>
            <label for="no_placeholder">Will you need relocation?</label>
            <select id="no_placeholder" name="no_placeholder">
                <option value="yes">Yes</option>
                <option value="no">No</option>
            </select>
            <label for="opt_note">Optional referral note</label>
            <input id="opt_note" name="opt_note" type="text">
        </form></body></html>"#;

        let snapshot = sanitize_snapshot_html(raw_html).unwrap();
        let mut session = super::OfflinePreviewSession::launch(snapshot.html.clone())
            .await
            .unwrap();
        let allow_mutation = || Ok(true);
        let safety = crate::adapters::FillSafety {
            expected_url: "https://jobs.ashbyhq.com/acme/808",
            mutation_guard: &allow_mutation,
            offline_preview: true,
            context: crate::adapters::CandidateDataContext::OfflinePreview,
            execution_context_id: Some(session.execution_context_id),
            recorder: &super::NOOP_CANDIDATE_MUTATION_RECORDER,
        };
        let adapter = crate::adapters::select_adapter("https://jobs.ashbyhq.com/acme/808");
        let fill = adapter
            .fill_form(
                &session.page,
                &safety,
                &profile,
                None,
                "Dear hiring team,",
                false,
            )
            .await
            .unwrap();

        let mut eval = EvaluateParams::new(
            r#"({
                whyLeft: document.getElementById('why_left').value,
                selectVal: document.getElementById('no_placeholder').value,
                selectIdx: document.getElementById('no_placeholder').selectedIndex
            })"#,
        );
        eval.context_id = Some(session.execution_context_id);
        eval.return_by_value = Some(true);
        eval.allow_unsafe_eval_blocked_by_csp = Some(true);
        let dom_state = session
            .page
            .execute(eval)
            .await
            .unwrap()
            .result
            .result
            .value
            .unwrap();
        session.close().await.unwrap();

        assert_eq!(
            dom_state["whyLeft"], "",
            "Ashby cover letter must never fill an unapproved screening textarea"
        );
        assert_eq!(
            dom_state["selectVal"], "",
            "unmatched placeholderless select must be cleared instead of displaying implicit 'Yes'"
        );
        assert_eq!(dom_state["selectIdx"], -1);
        let report = build_preview_report(
            "https://jobs.ashbyhq.com/acme/808",
            &profile,
            "Dear hiring team,",
            None,
            &snapshot,
            &fill,
        )
        .unwrap();
        let unanswered = report["unanswered_questions"].as_array().unwrap();
        assert_eq!(
            unanswered.len(),
            3,
            "all 3 unmatched optional questions must appear in unanswered_questions: {report}"
        );
    }
}
