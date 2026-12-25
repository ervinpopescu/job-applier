# Autonomous submission safety boundary

Rust fill-only execution is an **Offline Fill Preview**, not a live form fill.
The worker navigates to the job URL through the required proxy using the existing
GET-only egress policy, without typing candidate data or attaching a CV. It
captures a sanitized DOM snapshot and field inventory, leaves the live page
read-only, then loads the snapshot into a separate browser profile. The offline
browser has no usable network route: it uses a deliberately dead loopback proxy,
removes Chromium's loopback proxy bypass, maps all hostnames to not-found, and
disables WebRTC UDP, WebTransport, and DNS-over-HTTPS. Its sanitized document
has a Rust-built CSP that denies page-world scripts and all network destinations;
trusted adapter code runs only in a CDP-created isolated world. CDP Fetch is
target-scoped, so the worker enables fail-all request interception on the page
and retains a page-session `Target.setAutoAttach` guard. Because browser-level
auto-attach is unreliable on the supported Chromium version, the worker also
polls browser-level `Target.getTargets` after loading the snapshot, around the
fill/upload operation, before screenshot/report creation, and during teardown.
Before loading the snapshot it records the IDs of the offline page, browser,
and baseline Chrome-owned UI targets (`browser_ui` or `chrome://` /
`chrome-untrusted://` URLs). It closes a launcher-created `chrome://newtab/`
only when that target was present in the baseline. Later targets are denied by
ID even if they use a Chrome URL; browser UI targets are not broadly exempted.
Polling is a detection-and-close backstop, not a pre-execution pause, so it
cannot guarantee that an unexpected target did no work before the next poll. The dead proxy, resolver rules, and fail-all Fetch
interception remain essential; these controls are defense in depth. The
adapters fill and upload only in that offline page; its screenshot and a
structured field proposal report are
written to the application's artifact folder. The completed application is
recorded as `filled_only` with an `offline_preview_ready` event. Unlike Python's live fill-only path, this preview does not complete the
real application form; the operator must complete it manually or use the existing
assistant snippet/bookmarklet. Rust must never mark an application `applied` from
a submit click alone.


The live navigation still requires HTTPS and the proxy's egress controls.
Provider redirect grants come only from parsed supported ATS hosts and tenant
routes; unrelated originals keep exact-origin access. The CONNECT proxy enforces
a host/port allowlist while page-target CDP interception and tenant validation
enforce URL policy above the tunnel. Fetch does not intercept requests at the
browser process level: on live navigation, browser- and page-session auto-attach
guards pause child targets before they execute and close them; offline preview
uses the separately described page-session guard plus polling backstop. The
live page itself remains GET-only and never receives candidate data or the CV.

The policy blocks every request that it does not allow, but only some blocks
reject the job (`POLICY_REJECTED`): a page navigation away from the job
destination, a form submission in any frame, a data request to a submit
endpoint, and an unexpected popup or worker. A blocked subresource, such as a
favicon, font, script, tracker or embedded frame, does not stop the job. The
worker records one `request_blocked` event for each host and request type.
Chromium reports a blocked cross-site iframe as a new paused target. The worker
leaves it paused: it never runs, and closing it closes the complete job page.

A disposable live-Chromium
test with a form that tries to submit on field changes and a receiving server
is still required before rollout; unit tests do not replace that verification.

Autonomous submission remains on the Python implementation on `main` until
`crates/automation/src/safety_guard.rs` provides parity for all of the following:

- three approved canaries;
- global pacing and a rolling 24-hour submission limit;
- a 20-second lease-expiry margin;
- frozen profile and CV revisions;
- an attempt-bound fence covering the physical submit action;
- explicit confirmation or an ambiguous outcome when confirmation is absent.

Do not re-enable a Rust submit control until those safeguards and their tests are
in place.
