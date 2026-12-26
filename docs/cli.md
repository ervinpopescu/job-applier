# Command-Line Interface (CLI) Reference

The `job-applier` binary provides subcommands for running the web server, pipeline, background worker, operations, authentication, and sync workflows. Run `cargo run --bin job-applier -- --help` or `job-applier --help` for the live flag list.

## 1. Web Server (`web`)

Runs the Axum web dashboard and API server.

```bash
just web
# Or directly:
cargo run --bin job-applier -- web --host 127.0.0.1 --port 8000
```

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--host` | Bind address | `127.0.0.1` |
| `--port` | TCP port | `8000` |

---

## 2. Pipeline (`pipeline`)

Runs scraping, tailoring, and PDF generation.

```bash
just pipeline [OPTIONS]
just pipeline-remote [OPTIONS]

# Or directly:
cargo run --bin job-applier -- pipeline [OPTIONS]
```

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--search-term` | Search keyword | `"Cloud Architect"` |
| `--remote` | Filter for remote positions | `false` |
| `--results-wanted` | Maximum results to fetch | `15` |

```bash
cargo run --bin job-applier -- pipeline --remote --search-term "Cloud Architect" --results-wanted 20
```

---

## 3. Resume PDF (`resume`)

Compiles a resume JSON file into a PDF.

```bash
just resume [OPTIONS]
# Or directly:
cargo run --bin job-applier -- resume --input data/master_resume.json --output output/resume.pdf
```

---

## 4. Apply Assistant (`assistant`)

Launches the interactive terminal application assistant.

```bash
just assistant
# Or directly:
cargo run --bin job-applier -- assistant
```

---

## 5. Platform Authentication (`auth`)

Manages login sessions and persistent cookies stored in `.browser_profile/`.

```bash
# Check current connection status:
just auth-status
# or: cargo run --bin job-applier -- auth status

# Launch login browser (default platform: linkedin):
just login linkedin
# or: cargo run --bin job-applier -- auth login bestjobs

# Copy session cookies from desktop Chrome:
just sync-chrome
# or: cargo run --bin job-applier -- auth sync-chrome
```

---

## 6. Backup & Machine Sync (`sync`)

Exports and imports applications, database records, and profiles as `.zip` bundles.

```bash
# Export to a portable .zip bundle:
just export my_backup.zip
# or: cargo run --bin job-applier -- sync export --output my_backup.zip

# Import and merge into the local SQLite database:
just import my_backup.zip
# or: cargo run --bin job-applier -- sync import --input my_backup.zip
```

---

## 7. Queue Worker (`worker`)

Runs the background queue worker. See [`docs/autonomous-submission.md`](autonomous-submission.md) for the offline fill preview behavior and why `--submit` currently fails closed to fill-only.

```bash
just worker
# Or directly:
cargo run --bin job-applier -- worker [OPTIONS]
```

| Flag | Description | Default |
| ------ | ------------- | --------- |
| `--poll-interval` | Idle polling delay in seconds | `3` |
| `--submit` | Fail-closed (completes fill-only in Rust worker) | `false` |
| `--once` | Process a single poll cycle and exit | `false` |

---

## 8. Operations & Disaster Recovery (`ops`)

```bash
just ops-backup
just ops-restore <ARCHIVE>
just ops-retention
just ops-disk-guard
just ops-emergency-stop
just ops-unstop

# Or directly:
cargo run --bin job-applier -- ops <SUBCOMMAND> [OPTIONS]
```

### Subcommands

- `backup`: Creates an online SQLite snapshot backup with optional `age` encryption.
  - `--output-dir`: Destination directory (default: `backups/`).
  - `--include-profile`: Include browser profile and private files.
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

Supervises Wayland, the private RFB socket, outbound security proxy, and the worker loop.

```bash
cargo run --bin job-applier -- runtime-daemon
cargo run --bin job-applier -- runtime-healthcheck --port 6080
```

`runtime-healthcheck --port` reads `WEBSOCKIFY_PORT` and defaults to `6080`.
