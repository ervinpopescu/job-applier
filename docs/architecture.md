# Architecture & Project Structure

This document outlines the directory layout, modules, and core architectural components of `job-applier`.

## Directory Structure

```text
job-applier/
├── data/                               # Private runtime data and public examples
│   ├── candidate_profile.example.json  # Privacy-safe profile template (tracked)
│   ├── master_resume.example.json      # Privacy-safe resume template (tracked)
│   ├── candidate_profile.json          # Private profile generated locally (ignored)
│   ├── master_resume.json              # Private source resume generated locally (ignored)
│   ├── job_applier.db                  # Relational SQLite database (ignored)
│   └── applications_tracker.csv        # Application history tracker (ignored)
├── docs/                               # Specialized documentation guides
├── frontend/                           # Angular 21 Single-Page Application
│   ├── src/                            # Components, services, signals, models
│   └── dist/                           # Compiled production bundle served by Axum
├── output/                             # Generated application artifacts
│   ├── applications/                   # Pending tailored application packages
│   └── applied/                        # Submitted applications & proof screenshots
└── crates/                             # Rust Cargo workspace
    ├── automation/                     # Browser automation, adapters, proxy, safety
    ├── cli/                            # `job-applier` CLI binary
    ├── core/                           # SQLite DB, queue, sync, tracker, locks, egress
    ├── ops/                            # Backups, retention, disk guard, emergency stop
    ├── resume/                         # AI resume tailoring & PDF generation
    ├── scrapers/                       # Multi-site scrapers & activity checks
    └── web/                            # Axum API server, edge auth, RFB relay
```

## Module Overview

### 1. Core (`crates/core/`)

- `db.rs`: High-concurrency SQLite storage with WAL mode, migrations, and parameterized queries.
- `queue.rs`: Durable execution queue managing atomic state transitions, worker claims, lease heartbeats, and runtime pause/resume controls.
- `sync.rs`: Portable export/import `.zip` packaging with strict size and symlink limits.
- `tracker.rs`: Application history CSV tracking and regeneration.
- `locks.rs`: Exclusive advisory file locks with stale lock cleanup.
- `egress.rs`: Outbound URL and IP/SSRF validation.
- `config.rs`: Config loader for `config/*.json` with embedded defaults.
- `utils.rs`: Path resolution (`get_project_root`), secret lookup, timestamps, and sanitizers.

### 2. Scrapers (`crates/scrapers/`)

- `pipeline.rs`: Orchestrates scraping, filtering, tailoring, PDF generation, and queue insertion.
- `activity.rs`: Job freshness checks detecting closed/expired postings.
- `ats.rs`: Direct API scrapers for Greenhouse and Lever.
- `region.rs`: Regional filtering helpers.

### 3. Resume & Tailoring (`crates/resume/`)

- `gemini.rs` / `tailor.rs`: Communicates with Google Gemini to tailor resume JSON and generate cover letters.
- `pdf.rs`: Compiles tailored JSON resumes into PDFs using `printpdf`.

### 4. Browser Automation & Safety (`crates/automation/`)

- `adapters.rs`: Typed ATS adapters implementing `AtsAdapter` for Greenhouse, Lever, Ashby, and Generic forms.
- `safety_guard.rs`: Pending parity gate for Rust autonomous `--submit` (see `docs/autonomous-submission.md`).
- `network_security.rs`: Enforceable outbound CONNECT proxy with SSRF egress denial and DNS rebinding protection.
- `safe_resume.rs`: Revalidation contract before resuming after operator takeover or pause.
- `ntfy.rs`: Durable push notification outbox processor with bounded retry and exponential backoff.
- `browser.rs`: Chromium automation (offline fill preview and fail-closed `--submit`) and worker loop.
- `runtime_daemon.rs`: Supervises Wayland, private RFB socket, outbound proxy, and worker loop.
- `auth_manager.rs`: Persistent Chromium profile session inspection, login launcher, and desktop Chrome cookie sync.
- `autofill_script.rs`: Generator for in-browser JavaScript autofill snippets/bookmarklets.
- `assistant.rs`: Interactive terminal application assistant.

### 5. Web Interface & Edge Security (`crates/web/`)

- `routes.rs`: Axum server exposing REST/SSE endpoints and serving the compiled Angular frontend.
- `edge_auth.rs`: Zero-trust Cloudflare Access middleware with RS256 JWT validation, identity allowlists, and CSRF origin checks.
- `rfb.rs`: Validated RFB/WebSocket viewer relay.

### 6. Operations & Reliability (`crates/ops/`)

- `backup.rs`: Online SQLite snapshot backups, quiesced queue pausing, and `age` encryption.
- `disk_guard.rs`: Fail-closed disk space guard verifying minimum volume headroom before writes.
- `emergency_stop.rs`: Circuit breaker halting execution, revoking active worker leases, and pausing the queue.

### 7. CLI Entrypoint (`crates/cli/`)

- `src/main.rs`: `job-applier` binary providing `web`, `worker`, `runtime-daemon`, `runtime-healthcheck`, `pipeline`, `resume`, `ops`, `auth`, `sync`, and `assistant`.
