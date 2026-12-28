# Job Applier: AI-Powered Application Suite

Job Applier automates the job search lifecycle: scraping technical positions, tailoring resumes and cover letters with Google Gemini (`gemini-3.8-flash`), generating styled PDFs, and automating in-browser application submissions.

---

## Key Capabilities

- **Unified Web Dashboard:** Full-stack Axum (Rust) + Angular 21 interface with side-by-side PDF preview, cover letter editor, real-time notification tray, and sortable tracker.
- **Multi-Site Scraping:** Aggregates listings from LinkedIn, Indeed, Glassdoor, Google Jobs, Romanian portals (eJobs, BestJobs, Hipo, Undelucram, Jooble), direct ATSs (Greenhouse, Lever), and remote tech boards.
- **AI Resume & Cover Letter Tailoring:** Analyzes job descriptions and dynamically tailors your master JSON resume and generates targeted cover letters using Google Gemini 3.8-Flash.
- **Autonomous Execution & Safety Guard:** Durable SQLite execution queue with worker leasing, typed ATS adapters (Greenhouse, Lever, Ashby), canary verification gates, central submission safety guard, and rate-limited pacing (5/day, 300s spacing).
- **Browser Automation:** Assisted and autonomous Playwright engine with form autofill, CV upload, and AI screening question answering.
- **Mobile Browser Takeover:** Authenticated in-dashboard noVNC client with Readable Pan, Fit Overview, remote scrolling, text input, and lease-bound controls.
- **Session Vault & Desktop Sync:** Persistent browser profile with 1-click session synchronization from your desktop Chrome browser.
- **SQLite Database & Portable Sync:** Relational SQLite database with WAL concurrency, plus 1-click export/import of portable `.zip` backup bundles between machines.
- **Portable Deployment:** `amd64` Docker image, multi-service Compose architecture (gateway, web, runtime, cloudflared, ntfy), health checks, and zero-trust edge authentication.

---

## Quickstart

### 1. Clone & Setup

```bash
git clone https://github.com/ervinpopescu/job-applier.git
cd job-applier
just setup  # Fetches Rust crates (cargo) and installs Angular (npm) dependencies
```

### 2. Configure Environment

Create a `.env` file in the project root:

```env
GOOGLE_API_KEY=your_gemini_api_key_here
DISPLAY=:20  # (Optional: set your active X11 display for headed browser visibility)
```

`just setup` creates ignored private files from the public examples. Edit `data/master_resume.json` with your experience and update `data/candidate_profile.json` directly or through the dashboard.

### 3. Launch the Web Dashboard

```bash
just web
```

Open **`http://127.0.0.1:8000`** in your browser to start scraping, reviewing, and applying.

### Generate a public CV

```bash
cargo run --bin job-applier -- public-cv --input /path/to/master_resume.json --output-dir ./public-cv
```

Use a new or existing output directory. The command creates a static
`index.html` with print styles and a matching A4 `cv.pdf`. It replaces each
file atomically on later runs and leaves other files alone.

The public CV uses the name, summary, experience, projects, and education. It
reads skills from the list of plain strings in `skills`. Contact details come from
`contact.github`, `contact.linkedin`, `contact.website`, and the city and
country in `contact.location`. Use a `{ "city": "…", "country": "…" }` object
or a legacy `"City, Country"` string. Links must be absolute HTTP or HTTPS
URLs. The command rejects localhost and non-public IP addresses and drops
query strings and fragments. Review the text and link paths in the generated
files before publishing. The PDF uses the same Helvetica character support as
the existing resume PDF.

### Deploy with Docker

```bash
cp .env.example .env  # Add GOOGLE_API_KEY
docker compose up -d --build
```

Published releases can be installed on another server using only `compose.yaml` and `.env`; no repository checkout is required. See the **[deployment guide](docs/deployment.md)** for upgrades, persistent data, private access, and optional host deployment through GitHub Environment secrets.

---

## Common Tasks (`just`)

Run `just` to see all available automated recipes:

| Task | Command | Description |
| ------- | ------------- | ------------- |
| **Start Web Dashboard** | `just web` | Runs the Rust (Axum) server hosting the Angular application on port 8000 |
| **Angular Dev Server** | `just ui` | Runs `ng serve` on port 4200 with proxy to port 8000 |
| **Build Frontend** | `just build-ui` | Compiles production Angular bundle into `frontend/dist/` |
| **Autonomous Worker** | `just worker` | Runs background application queue worker with lease management |
| **Run Pipeline** | `just pipeline` | Runs scraping, tailoring, and PDF generation |
| **Run Remote Pipeline** | `just pipeline-remote` | Runs pipeline targeting remote/telework positions |
| **Terminal Assistant** | `just assistant` | Launches interactive terminal review & auto-apply CLI |
| **Log In to Platform** | `just login linkedin` | Launches native Chrome on DISPLAY to sign in & save session |
| **Desktop Chrome Sync** | `just sync-chrome` | 1-click copies sessions from desktop Chrome into profile |
| **Auth Status** | `just auth-status` | Inspects real cookie database for active login tokens |
| **Export Backup** | `just export backup.zip` | Creates portable `.zip` backup of all applications & SQLite DB |
| **Import Backup** | `just import backup.zip` | Unpacks and merges backup into local environment |
| **Ops Backup** | `just ops-backup` | Online SQLite snapshot backup with optional age encryption |
| **Ops Restore** | `just ops-restore file.zip` | Restores from backup with schema downgrade refusal |
| **Ops Retention** | `just ops-retention` | Enforces 7 daily / 4 weekly backup retention policy |
| **Ops Disk Guard** | `just ops-disk-guard` | Validates minimum storage volume headroom |
| **Emergency Stop** | `just ops-emergency-stop` | Halts execution, pauses queue, and revokes worker leases |
| **Clear Emergency Stop** | `just ops-unstop` | Clears stop flag (automation remains paused for safe resume) |
| **Prune Duplicates** | `just prune-dupes` | Removes redundant packages with matching canonical URLs/roles |
| **Prune Expired** | `just prune-expired` | Purges closed/expired job postings from queue |
| **Run Rust Tests** | `just test` | Runs `cargo test --workspace` |
| **Run Frontend Tests** | `just test-ui` | Runs Angular unit tests (Vitest) |
| **Run All Checks** | `just check` | Runs format check, clippy, Rust tests, frontend tests, and UI build |

---

## Documentation

Detailed guides and references are split into specialized documentation:

| Guide | Description |
| ------- | ------------- |
| 🏗️ **[Architecture & Project Structure](docs/architecture.md)** | Directory tree, component design, and module roles. |
| 🤖 **[Autonomous Pipeline](docs/autonomous-pipeline.md)** | Queue state machine, typed ATS adapters, central safety guard, and canary gates. |
| 🛡️ **[Edge Authentication & Zero-Trust](docs/edge_auth_deployment.md)** | Cloudflare Access RS256 JWT validation, identity allowlists, and gateway viewer gate. |
| 🖥️ **[Web Dashboard Guide](docs/web_dashboard.md)** | Queue workflows, live HUD monitor, diagnostics, and tracker views. |
| ⌨️ **[CLI Reference](docs/cli.md)** | Subcommands and flags for `job-applier` (`pipeline`, `worker`, `ops`, `auth`, `sync`, `assistant`, `runtime-daemon`). |
| 🔐 **[Authentication & Sessions](docs/authentication.md)** | Persistent browser profiles, desktop Chrome cookie sync, and 2FA handling. |
| 📦 **[Database & Portable Sync](docs/sync.md)** | SQLite database model, backup bundle structure, and machine migration. |
| 🚀 **[Deployment](docs/deployment.md)** | Docker Compose, GHCR releases, upgrades, private access, and secret-based CI/CD. |

---

## Testing

Run the workspace tests with Cargo (or `just check` for formatting, clippy, Rust tests, UI tests, and build):

```bash
cargo test --workspace
```

---

## License

[MIT License](LICENSE)
