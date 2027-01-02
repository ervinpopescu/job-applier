//! Keeps a CDP connection alive, and tells a temporary browser fault from a
//! fault of the job.

use chromiumoxide::error::CdpError;
use chromiumoxide::handler::Handler;
use futures_util::StreamExt;
use std::collections::HashSet;
use tracing::{error, warn};

/// The safety guards act on these events. A loss of one of them must end the
/// session, because the guard did not see the request or the target.
const GUARD_EVENTS: &[&str] = &["Fetch.requestPaused", "Target.attachedToTarget"];

/// The CDP connection ended while the job still needed the browser.
#[derive(Debug, thiserror::Error)]
#[error("browser connection fault: {0}")]
pub(crate) struct BrowserConnectionLost(pub &'static str);

/// Runs the CDP message loop until the connection ends.
///
/// Chromium changes its protocol more often than `chromiumoxide`, so some
/// events do not parse. The client does not need them: skip them, or each page
/// that sends one loses its browser session.
pub(crate) async fn drive_handler(mut handler: Handler, session: &'static str) {
    let mut reported = HashSet::new();
    while let Some(event) = handler.next().await {
        match event {
            Ok(()) => {}
            Err(CdpError::InvalidMessage(raw, cause)) => {
                // Log only the method: the message can contain cookies.
                let method = message_method(&raw);
                if method
                    .as_deref()
                    .is_some_and(|method| GUARD_EVENTS.contains(&method))
                {
                    error!(session, method, %cause, "Chromium guard event did not parse; ending the session");
                    break;
                }
                if reported.insert(method.clone()) {
                    warn!(session, method, %cause, "Skipped a Chromium message that did not parse");
                }
            }
            Err(cause) => {
                error!(session, %cause, "Chromium handler failed");
                break;
            }
        }
    }
}

fn message_method(raw: &str) -> Option<String> {
    let message: serde_json::Value = serde_json::from_str(raw).ok()?;
    Some(message.get("method")?.as_str()?.to_owned())
}

/// True when the browser or its connection failed, so a new browser can succeed.
pub(crate) fn is_temporary_browser_fault(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<BrowserConnectionLost>()
            || matches!(
                cause.downcast_ref::<CdpError>(),
                Some(
                    CdpError::Ws(_)
                        | CdpError::NoResponse
                        | CdpError::UnexpectedWsMessage(_)
                        | CdpError::ChannelSendError(_)
                        | CdpError::LaunchTimeout(_)
                        | CdpError::Timeout
                )
            )
    })
}

/// The page cancelled the paused request before the policy answered it, so the
/// request no longer exists and cannot be sent.
pub(crate) fn is_cancelled_request(error: &CdpError) -> bool {
    matches!(error, CdpError::Chrome(error) if error.message.contains("Invalid InterceptionId"))
}
