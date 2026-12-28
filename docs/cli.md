# Command-Line Interface (CLI) Reference

Invoke subcommands with `job-applier <subcommand>` (or `cargo run --bin job-applier -- <subcommand>` from a source checkout). Common workflows also have `just` recipes (`just --list`). Run `job-applier --help` for the live flag list.

## 1. Web Server (`web`)

Runs the Axum web dashboard and API server (`just web`).

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--host` | Bind address | `127.0.0.1` |
| `--port` | TCP port | `8000` |

---

## 2. Pipeline (`pipeline`)

Runs scraping, tailoring, and PDF generation (`just pipeline [OPTIONS]`, `just pipeline-remote [OPTIONS]`). Saves `pending` applications without creating `automation_jobs` queue entries.

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--search-term` | Search keyword | `"Cloud Architect"` |
| `--remote` | Filter for remote positions | `false` |
| `--results-wanted` | Maximum results to fetch | `15` |

---

## 3. Resume PDF (`resume`)

Compiles a resume JSON file into a PDF (`just resume [OPTIONS]`).

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--input` | Source resume JSON path | `data/master_resume.json` |
| `--output` | Output PDF path | `output/resume.pdf` |

---

## 4. Apply Assistant (`assistant`)

Launches the interactive terminal application assistant (`just assistant`).

---

## 5. Platform Authentication (`auth`)

Manages login sessions and persistent cookies stored in `.browser_profile/`.

- `auth status` (`just auth-status`): Check current connection status.
- `auth login [PLATFORM]` (`just login linkedin`): Launch login browser (default: `linkedin`).
- `auth sync-chrome` (`just sync-chrome`): Copy session cookies from desktop Chrome.

---

## 6. Backup & Machine Sync (`sync`)

Exports and imports applications, database records, and profiles as `.zip` bundles.

- `sync export [--output PATH]` (`just export my_backup.zip`): Export a portable `.zip` bundle (default: `job_applier_backup.zip`).
- `sync import [--input PATH]` (`just import my_backup.zip`): Import and merge into the local SQLite database.

---

## 7. Queue Worker (`worker`)

Runs the background queue worker (`just worker`). See [`docs/autonomous-submission.md`](autonomous-submission.md) for offline fill preview behavior and why `--submit` fails closed to fill-only.

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--poll-interval` | Idle polling delay in seconds | `3` |
| `--submit` | Fail-closed (completes fill-only in Rust worker) | `false` |
| `--once` | Process a single poll cycle and exit | `false` |

---

## 8. Operations & Disaster Recovery (`ops`)

All `ops` subcommands have matching `just ops-*` recipes.

- `backup`: Creates an online SQLite snapshot backup without pausing the queue (stop the worker before copying artifacts if disk files must match the snapshot).
  - `--output-dir`: Destination directory (default: `backups/`).
  - `--include-profile`: Include browser profile and private files (requires runtime stopped).
  - `--recipient`: Age public key for encryption.
- `restore <ARCHIVE>`: Restores database and artifacts from a backup archive with schema downgrade refusal.
  - `--identity-file`: Path to age secret key file (preferred; keeps secret out of argv).
  - `--identity`: Secret key string directly (conflicts with `--identity-file`).
- `retention`: Applies the daily/weekly rotation policy.
  - `--backup-dir`: Directory containing backups (default: `backups/`).
  - `--daily`: Daily backups to keep (default: `7`).
  - `--weekly`: Weekly backups to keep (default: `4`).
- `disk-guard`: Checks available filesystem headroom.
  - `--enforce`: Enforces disk pressure guard and exits non-zero when critical.
- `emergency-stop`: Halts execution, pauses the queue, and revokes active worker leases.
  - `--reason`: Reason message (default: `"Operator emergency stop engaged"`).
- `unstop`: Clears the emergency stop flag.
  - `--reason`: Reason message (default: `"Operator cleared emergency stop"`).

---

## 9. Runtime Daemon (`runtime-daemon` & `runtime-healthcheck`)

- `runtime-daemon`: Supervises Wayland, the private RFB socket, outbound security proxy, and the worker loop.
- `runtime-healthcheck`: Verifies the private Wayland RFB socket handshake (`RUNTIME_RFB_SOCKET`, default `/run/job-applier-viewer/rfb.sock`).
