use crate::adapters::{
    destination_allowed, fill_only_enabled, provider_url_has_tenant, select_adapter,
    CandidateDataContext, CandidateMutationKind, CandidateMutationRecorder, FillSafety,
    WorkerPaused,
};
use crate::auth_manager::get_default_profile_dir;
use crate::cdp_fault::{
    drive_handler, is_cancelled_request, is_temporary_browser_fault, BrowserConnectionLost,
};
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
use chromiumoxide::error::CdpError;
use chromiumoxide::page::ScreenshotParams;
use futures_util::StreamExt;
use job_applier_core::db::{get_application, load_candidate_profile, ApplicationRecord};
use job_applier_core::locks::ProfileOwnershipLock;
use job_applier_core::queue::{
    claim_next_job, clear_worker_browser_snapshot, complete_worker_job, heartbeat_job,
    publish_worker_browser_snapshot, record_event, redact_error_message,
    release_job_after_launch_failure, renew_quiesced_job, retry_job_after_temporary_fault,
    set_runtime_pause, transition_job_state, worker_runtime_paused, AutomationJob,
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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tracing::{error, info, warn};

const MAX_CONSECUTIVE_WORKER_FAILURES: usize = 3;
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(60);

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

/// The stored package cannot be used for this job. Other jobs are not affected.
#[derive(Debug, thiserror::Error)]
#[error("application package cannot be used; regenerate it from the dashboard")]
struct PackageError(#[source] anyhow::Error);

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

async fn install_unguarded_target_denylist(
    browser: &Browser,
    page: &chromiumoxide::Page,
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
                if event.waiting_for_debugger {
                    if let Err(error) = page.execute(RunIfWaitingForDebuggerParams::default()).await
                    {
                        // The page stays paused, so the navigation fails.
                        warn!(%error, "Main browser target could not be resumed");
                        break;
                    }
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
    // The timeout of the client does not always fire when no message arrives.
    let navigation = tokio::time::timeout(NAVIGATION_TIMEOUT, page.goto(url));
    tokio::pin!(navigation);
    loop {
        tokio::select! {
            result = &mut navigation => {
                result.map_err(|_| CdpError::Timeout)??;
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
    Ok(document
        .select(&selector)
        .map(|field| {
            let id = field.attr("id");
            let label = field
                .attr("aria-label")
                .map(str::to_owned)
                .or_else(|| {
                    document
                        .select(&labels)
                        .filter(|label| {
                            label.attr("for") == id
                                || label.descendent_elements().any(|descendant| {
                                    descendant.attr("id").is_some() && descendant.attr("id") == id
                                })
                        })
                        .map(|label| label.text().collect::<String>().trim().to_owned())
                        .find(|label| !label.is_empty())
                })
                .unwrap_or_default();
            let tag = field.value().name();
            let field_type = match tag {
                "input" => field.attr("type").unwrap_or("text").to_owned(),
                "select" if field.attr("multiple").is_some() => "select-multiple".into(),
                "select" => "select-one".into(),
                "textarea" => "textarea".into(),
                _ => "contenteditable".into(),
            };
            PreviewField {
                label,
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
        _ => profile.get(key).and_then(Value::as_str).map(str::to_owned),
    }
}

fn field_matches_key(field: &PreviewField, key: &str) -> bool {
    let haystack = format!("{} {}", field.name, field.label)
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
        _ => &[],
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
) -> Value {
    let fields = snapshot
        .fields
        .iter()
        .map(|field| {
            let matched_key = fill
                .filled_fields
                .iter()
                .find(|key| field_matches_key(field, key));
            let cv_proposal = field.field_type == "file" && fill.uploaded_cv;
            let proposal = if cv_proposal {
                proposal_value("cv", profile, cover_letter, cv_path)
            } else {
                matched_key.and_then(|key| proposal_value(key, profile, cover_letter, cv_path))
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
    let unanswered_questions = fields
        .iter()
        .filter(|field| field.required && field.proposed_value.is_none())
        .map(|field| {
            serde_json::json!({
                "name": field.name,
                "label": field.label,
                "type": field.field_type
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "generated_at": now_utc_str(),
        "job_url": job_url,
        "adapter": fill.adapter,
        "filled_fields": fill.filled_fields,
        "cv_uploaded_offline": fill.uploaded_cv,
        "submitted": false,
        "fields": fields,
        "unanswered_questions": unanswered_questions
    })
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
            if let Err(error) = result {
                if is_cancelled_request(&error) {
                    continue;
                }
                // Not a policy violation. Chromium keeps each unanswered request
                // paused, and the worker stops the job when this task ends.
                warn!(%error, %job_id, "Request interception command failed");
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
        let (browser, handler) = match Browser::connect(browser_url).await {
            Ok(browser) => browser,
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
        };
        // Stops with this task, before the browser closes the connection.
        let _handler_task = AbortOnDrop(tokio::spawn(drive_handler(
            handler,
            "offline target-control",
        )));
        let mut page_events = match page_for_task
            .event_listener::<EventAttachedToTarget>()
            .await
        {
            Ok(events) => events,
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
        };
        if ready_tx.send(Ok(())).is_err() {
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
        let (mut browser, handler) = Browser::launch(config)
            .await
            .context("launching isolated offline-preview Chromium")?;
        let handler_task = tokio::spawn(drive_handler(handler, "offline-preview"));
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

async fn run_offline_adapter_fill(
    adapter: &dyn crate::adapters::AtsAdapter,
    session: &mut OfflinePreviewSession,
    safety: &FillSafety<'_>,
    input: &OfflinePreviewInput<'_>,
) -> Result<crate::adapters::AdapterFillReport> {
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(30),
    );
    let mut policy_checks = tokio::time::interval(Duration::from_millis(100));
    loop {
        session.check_targets().await?;
        let result = {
            let fill_form = adapter.fill_form(
                &session.page,
                safety,
                input.profile,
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
                return Ok(report);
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
    let snapshot = capture_offline_snapshot(input.live_page).await?;
    let mut session = OfflinePreviewSession::launch(snapshot.html.clone()).await?;
    complete_offline_preview(adapter, input, &snapshot, &mut session).await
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
    let fill = run_offline_adapter_fill(adapter, session, &safety, input).await?;
    session.check_targets().await?;
    let screenshot = capture_preview_screenshot(&session.page).await?;
    session.check_targets().await?;
    let report = build_preview_report(
        input.job_url,
        input.profile,
        input.cover_letter,
        input.cv_path,
        snapshot,
        &fill,
    );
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

fn load_job_package(app: &ApplicationRecord) -> Result<(PathBuf, Option<PathBuf>)> {
    let app_folder = safe_artifact_folder(
        &get_project_root().join("output").join("applications"),
        &app.folder_name,
    )?;
    require_matching_artifact_url(&app_folder, &app.job_url)?;
    let cv_path = persisted_cv_path(&app_folder, &app.cv_filename)?;
    Ok((app_folder, cv_path))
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
    let (app_folder, cv_path) = load_job_package(&app).map_err(PackageError)?;
    let folder_info = parse_app_folder_info(&app_folder);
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
    let (mut browser, handler) = match Browser::launch(config).await {
        Ok(result) => result,
        Err(error) => {
            clear_worker_browser_snapshot(&job.id, job.fencing_generation, custom_db_path)?;
            return Err(BrowserLaunchError(
                anyhow::Error::new(error).context("launching Chromium via CDP"),
            )
            .into());
        }
    };
    let handler_task = tokio::spawn(drive_handler(handler, "live"));

    let post_launch_result: Result<()> = async {
    let page = match browser.new_page("about:blank").await {
        Ok(page) => page,
        Err(error) => return Err(error.into()),
    };
    let policy_violation = Arc::new(Mutex::new(None));
    let (mut unguarded_targets, target_guard_task) =
        install_unguarded_target_denylist(&browser, &page).await?;
    let target_guard_task = AbortOnDrop(target_guard_task);
    let policy_task = AbortOnDrop(install_request_policy(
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
    .await?);
    install_transport_policy(&page, &app.job_url, adapter.name()).await?;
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
        target_guard_task.abort();
        if let Some(target) = violation {
            return reject_browser_policy(job, worker_id, &target, false, custom_db_path);
        }
        return Err(error);
    }
    if let Err(error) =
        close_unguarded_targets(&browser, &mut unguarded_targets, &policy_violation).await
    {
        policy_task.abort();
        target_guard_task.abort();
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    let final_url = page
        .url()
        .await?
        .context("browser returned no final URL after navigation")?;
    if let Err(error) = validate_browser_url(&final_url).await {
        policy_task.abort();
        target_guard_task.abort();
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    if !destination_allowed(&app.job_url, adapter.name(), &final_url) {
        policy_task.abort();
        target_guard_task.abort();
        return reject_browser_policy(job, worker_id, &final_url, false, custom_db_path);
    }
    let request_violation = { policy_violation.lock().unwrap().clone() };
    if let Some(target) = request_violation {
        policy_task.abort();
        target_guard_task.abort();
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
                target_guard_task.abort();
                return Err(error);
            }
        } else {
            policy_task.abort();
            target_guard_task.abort();
            anyhow::bail!("automation job lease lost after navigation");
        }
    }
    if let Err(error) =
        close_unguarded_targets(&browser, &mut unguarded_targets, &policy_violation).await
    {
        policy_task.abort();
        target_guard_task.abort();
        return reject_browser_policy(job, worker_id, &error.to_string(), false, custom_db_path);
    }
    let target_violation = { policy_violation.lock().unwrap().clone() };
    if let Some(target) = target_violation {
        policy_task.abort();
        target_guard_task.abort();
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
        target_guard_task.abort();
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
        target_guard_task.abort();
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
                target_guard_task.abort();
                return Err(error);
            }
        }
    };

    if fill_only {
        if let Err(error) =
            close_unguarded_targets(&browser, &mut unguarded_targets, &policy_violation).await
        {
            policy_task.abort();
            target_guard_task.abort();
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
            target_guard_task.abort();
            return reject_browser_policy(job, worker_id, &target, false, custom_db_path);
        }
    }

    if handler_task.is_finished() || policy_task.is_finished() || target_guard_task.is_finished() {
        return Err(BrowserConnectionLost("a browser guard stopped before completion").into());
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
        target_guard_task.abort();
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
        serde_json::to_value(&report).ok().as_ref(),
        custom_db_path,
    )?;

    policy_task.abort();
    target_guard_task.abort();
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
    let is_temporary = is_temporary_browser_fault(err);
    let is_launch_error = !is_temporary && err.downcast_ref::<BrowserLaunchError>().is_some();
    let is_package_error = err.downcast_ref::<PackageError>().is_some();
    let error_code = if is_temporary {
        "BROWSER_FAULT"
    } else if is_launch_error {
        "BROWSER_LAUNCH_ERROR"
    } else if is_package_error {
        "PACKAGE_INVALID"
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

    let will_retry = is_temporary
        && retry_job_after_temporary_fault(
            job,
            worker_id,
            error_code,
            &error_chain,
            custom_db_path,
        )
        .unwrap_or(false);
    if !will_retry {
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
    }

    // The circuit breaker finds a fault of the worker. A bad package is a fault of
    // one job, and a retry repeats a fault that is already counted.
    let is_repeat = is_temporary && job.attempt_count > 1;
    if !is_package_error && !is_repeat {
        *consecutive_failures += 1;
    }
    let details = serde_json::json!({"error_code": error_code, "will_retry": will_retry});
    let _ = record_event(
        Some(&job.id),
        Some(&job.app_id),
        if will_retry {
            "retry_scheduled"
        } else {
            "job_failed"
        },
        if will_retry { "WARN" } else { "ERROR" },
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
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("policy.db");
            job_applier_core::db::init_db(Some(&db)).unwrap();
            let config = live_browser_config(&dir.path().join("profile"), 9, None, None).unwrap();
            let (browser, handler) = chromiumoxide::browser::Browser::launch(config)
                .await
                .unwrap();
            let handler_task = tokio::spawn(super::drive_handler(handler, "test"));
            let page = browser.new_page("about:blank").await.unwrap();
            let violation = Arc::new(std::sync::Mutex::new(None));
            let (targets, target_guard_task) =
                super::install_unguarded_target_denylist(&browser, &page)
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
    async fn requests_that_the_page_cancels_do_not_stop_interception() {
        let live = LivePolicyPage::open("<body></body>").await;
        let script = live.run(
            r#"(async () => {
                for (let i = 0; i < 300; i++) {
                    const controller = new AbortController();
                    fetch('https://cancelled.example/' + i, {mode: 'no-cors', signal: controller.signal})
                        .catch(() => {});
                    setTimeout(() => controller.abort(), i % 5);
                }
                await new Promise(resolve => setTimeout(resolve, 500));
                await fetch('https://later.example/a', {mode: 'no-cors'}).catch(() => {});
            })()"#,
        );
        // Without interception the last request waits without end.
        tokio::time::timeout(std::time::Duration::from_secs(20), script)
            .await
            .expect("the policy must still answer requests");
        assert!(!live.policy_task.is_finished());
        assert_eq!(*live.violation.lock().unwrap(), None);
        assert!(live
            .blocked_urls("request_blocked")
            .contains(&"https://later.example/a".to_owned()));
        live.close().await;
    }

    /// Serves `html` with a cookie for each plain HTTP request that Chromium
    /// sends through its proxy. No request leaves the host.
    async fn serve_as_proxy(html: &'static str) -> (u16, super::AbortOnDrop) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0u8; 8192];
                    let _ = stream.read(&mut request).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: visit=1; Path=/\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        (port, super::AbortOnDrop(task))
    }

    #[tokio::test]
    async fn live_handler_survives_a_page_that_uses_cookies() {
        // Chromium removed `sameParty` from the cookie data, and the client still
        // requires it, so each request with a stored cookie sends an unknown message.
        let (port, _server) = serve_as_proxy("<title>Job</title>").await;
        let dir = tempfile::tempdir().unwrap();
        let config = live_browser_config(&dir.path().join("profile"), port, None, None).unwrap();
        let (mut browser, handler) = chromiumoxide::browser::Browser::launch(config)
            .await
            .unwrap();
        let handler_task = tokio::spawn(super::drive_handler(handler, "test"));
        let page = browser.new_page("about:blank").await.unwrap();
        for visit in 1..=3 {
            page.goto("http://jobs.example/")
                .await
                .unwrap_or_else(|error| panic!("visit {visit}: {error}"));
        }
        assert_eq!(page.get_title().await.unwrap().as_deref(), Some("Job"));
        assert!(!handler_task.is_finished());
        close_browser_and_confirm_exit(&mut browser, &handler_task)
            .await
            .unwrap();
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
                    name: "email".into(),
                    field_type: "email".into(),
                    required: true,
                },
                PreviewField {
                    label: "Work authorization".into(),
                    name: "work_auth".into(),
                    field_type: "select-one".into(),
                    required: true,
                },
                PreviewField {
                    label: "Resume".into(),
                    name: "resume".into(),
                    field_type: "file".into(),
                    required: false,
                },
            ],
        };
        let fill = crate::adapters::AdapterFillReport {
            adapter: "generic".into(),
            filled_fields: vec!["email".into()],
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
        );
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
            ..source
                .find("async fn install_unguarded_target_denylist")
                .unwrap()];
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

        fn assert_proc_cmdline_has_switches(browser: &mut Browser, expected: &[&str], label: &str) {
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
        );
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
        );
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
        assert!(execute.contains("drive_handler(handler, \"live\")"));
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

    /// Queues `count` jobs in a new database.
    fn queue_with_jobs(dir: &std::path::Path, count: usize) -> std::path::PathBuf {
        use job_applier_core::db::{init_db, upsert_application, ApplicationRecord};
        use job_applier_core::queue::{enqueue_job, set_runtime_pause};

        let db = dir.join("queue.db");
        init_db(Some(&db)).unwrap();
        set_runtime_pause(false, Some(&db)).unwrap();
        for idx in 1..=count {
            let app_id = format!("app_{idx}");
            let app = ApplicationRecord {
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
                created_at: job_applier_core::utils::now_local_str(),
                updated_at: job_applier_core::utils::now_local_str(),
            };
            upsert_application(&app, Some(&db)).unwrap();
            enqueue_job(&app_id, "greenhouse", 0, Some(&db)).unwrap();
        }
        db
    }

    fn lost_connection() -> anyhow::Error {
        anyhow::Error::from(chromiumoxide::error::CdpError::NoResponse).context("navigating")
    }

    #[test]
    fn temporary_browser_fault_returns_to_the_queue_until_the_limit() {
        use job_applier_core::db::get_connection;
        use job_applier_core::queue::{claim_next_job, worker_runtime_paused};

        let dir = tempfile::tempdir().unwrap();
        let db = queue_with_jobs(dir.path(), 2);
        let mut consecutive = 0;
        let mut first_job = None;
        let state = |id: &str| -> String {
            get_connection(Some(&db))
                .unwrap()
                .query_row(
                    "SELECT state FROM automation_jobs WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        for attempt in 1..=3 {
            let job = claim_next_job("w", 180, Some(&db)).unwrap().unwrap();
            let first = first_job.get_or_insert_with(|| job.id.clone());
            assert_eq!((&job.id, job.attempt_count), (&*first, attempt));
            super::record_worker_job_failure(
                &job,
                "w",
                &lost_connection(),
                &mut consecutive,
                Some(&db),
            );
            let expected = if attempt < 3 {
                "retry_wait"
            } else {
                "failed_retryable"
            };
            assert_eq!(state(&job.id), expected);
            assert!(!worker_runtime_paused(Some(&db)).unwrap());
            // The wait has passed.
            get_connection(Some(&db))
                .unwrap()
                .execute(
                    "UPDATE automation_jobs SET next_retry_at = '2000-01-01 00:00:00'
                     WHERE state = 'retry_wait'",
                    [],
                )
                .unwrap();
        }
        let next = claim_next_job("w", 180, Some(&db)).unwrap().unwrap();
        assert_ne!(Some(next.id), first_job);
    }

    #[test]
    fn launch_timeout_is_temporary_but_other_launch_errors_pause_the_worker() {
        use chromiumoxide::error::{BrowserStderr, CdpError};

        let launch_error = |cause: anyhow::Error| {
            super::BrowserLaunchError(cause.context("launching Chromium via CDP")).into()
        };
        let timeout = CdpError::LaunchTimeout(BrowserStderr::new(Vec::new()));
        assert!(super::is_temporary_browser_fault(&launch_error(
            timeout.into()
        )));
        assert!(!super::is_temporary_browser_fault(&launch_error(
            anyhow::anyhow!("profile in use")
        )));
    }

    #[test]
    fn waiting_retry_lets_the_next_job_run() {
        use job_applier_core::queue::claim_next_job;

        let dir = tempfile::tempdir().unwrap();
        let db = queue_with_jobs(dir.path(), 2);
        let job = claim_next_job("w", 180, Some(&db)).unwrap().unwrap();
        super::record_worker_job_failure(&job, "w", &lost_connection(), &mut 0, Some(&db));
        let next = claim_next_job("w", 180, Some(&db)).unwrap().unwrap();
        assert_ne!(next.id, job.id);
        assert!(claim_next_job("w", 180, Some(&db)).unwrap().is_none());
    }

    #[test]
    fn bad_packages_do_not_pause_the_worker_but_browser_faults_do() {
        use job_applier_core::queue::{claim_next_job, worker_runtime_paused};

        let dir = tempfile::tempdir().unwrap();
        let db = queue_with_jobs(dir.path(), 8);
        let mut consecutive = 0;
        let mut fail = |error: anyhow::Error| {
            let job = claim_next_job("w", 180, Some(&db)).unwrap().unwrap();
            super::record_worker_job_failure(&job, "w", &error, &mut consecutive, Some(&db));
            worker_runtime_paused(Some(&db)).unwrap()
        };
        for _ in 0..4 {
            assert!(!fail(
                super::PackageError(anyhow::anyhow!("URL mismatch")).into()
            ));
        }
        assert!(!fail(lost_connection()));
        assert!(!fail(lost_connection()));
        assert!(fail(lost_connection()));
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
}
