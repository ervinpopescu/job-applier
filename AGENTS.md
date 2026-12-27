# Agent Guidelines: Job Applier

This repository is a Rust Cargo workspace with an Angular frontend.

## Architecture

- `crates/core`: SQLite database, durable queue, synchronization, tracker, and utilities.
- `crates/ops`: backups, disk guard, and emergency-stop operations.
- `crates/resume`: resume tailoring and PDF generation.
- `crates/scrapers`: job-board and ATS scraping pipeline.
- `crates/automation`: ATS adapters, browser automation, safety controls, and notifications.
- `crates/web`: Axum API, authentication, and dashboard integration.
- `crates/cli`: the `job-applier` command-line binary.
- `frontend/`: Angular single-page application.

## Development and verification

Run commands from the repository root:

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`
  - Ensure `frontend/dist` is absent before running `cargo test --workspace`;
    `python_goldens_match_rust_responses` fails when a built `frontend/dist`
    directory exists.
- `cargo run --bin job-applier -- --help`
- `just test-ui && just build-ui` for Angular changes (requires Node.js/npm).

Use `just` recipes for common application workflows. Keep Rust changes within the existing workspace crates and preserve frontend behavior.

## Autonomous submission safety boundary

The Rust browser worker requires HTTPS, intercepts every request before it is sent,
and restricts form/document/data requests to the original job origin or explicit
tenant-bound ATS redirect hosts; static requests use enumerated ATS hosts. HTTP
browser destinations are intentionally rejected as policy violations.

Rust fill-only mode is an Offline Fill Preview: the live job page is GET-only,
remains read-only to the worker, and receives no candidate data or CV. The worker
sanitizes a DOM snapshot, then
fills it in a separate no-proxy browser context with JavaScript denied by CSP
and all requests blocked. It writes the screenshot and structured proposed-field
report to the application artifact folder and records `filled_only` plus
`offline_preview_ready`; this differs from Python's live fill-only behavior.
The Rust worker's `--submit` option is fail-closed and completes jobs fill-only;
autonomous submission remains on the Python implementation on `main` until
`crates/automation/src/safety_guard.rs` has parity for three canaries, global
pacing, a rolling 24-hour limit, a 20-second lease margin, frozen profile/CV
revisions, an attempt-bound fence, and explicit confirmation or an ambiguous
outcome. Do not mark an application applied from a submit click alone. See
[`docs/autonomous-submission.md`](docs/autonomous-submission.md).

## Host configuration ownership

This repository owns the application, Compose topology, Caddy gateway, tunnel,
notification service, APIs, and authentication requirements. It does **not** own
installed host Nginx configuration. Never edit `/etc/nginx` or reload host Nginx
from this repository. `archnet-cfg` owns the installed `/job-applier/`, `/jobs`,
`/job-applier`, and `/health/job-applier` routes; the dashboard upstream is the
Compose web publication on `127.0.0.1:8001`.

Keep the default Compose host publications loopback-only. A non-loopback bind is
an explicit deployment opt-in through the bind-address environment variables and
must not be treated as the normal deployment contract. Do not copy application
secrets into host configuration or repository documentation. See
[`docs/host-config-ownership.md`](docs/host-config-ownership.md) for the route
contract, handoff order, rollback order, and secret boundary.

## Deploy and test data

- A merge to `main` builds and publishes an image (`publish`) but does not
  deploy: `deploy` in `.github/workflows/ci.yml` requires
  `DEPLOY_ENABLED=true` and `DEPLOY_TARGET=systemd` (`DEPLOY_TARGET` is unset).
  Production is deployed through `archnet-cfg`.
- Tests and local runs must set all data paths to a temporary folder:
  `JOB_APPLIER_ROOT` (base for `output/applications`), `JOB_APPLIER_DB_PATH`,
  `JOB_APPLIER_TRACKER_PATH`, and `JOB_APPLIER_PROFILE_DIR`. Default paths can
  modify real data.
