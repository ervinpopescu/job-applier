# Database & Portable Sync

`job-applier` uses an embedded relational SQLite database with WAL concurrency mode (`data/job_applier.db`). Private profile and resume JSON files are ignored by Git but included with application artifacts and mappings in portable `.zip` backups.

---

## 1. Portable Bundle Structure

When exported, the bundle contains:

```text
job_applier_backup_YYYYMMDD_HHMMSS.zip
├── manifest.json                # Export metadata, machine details, and record counts
├── data/
│   ├── job_applier.db           # SQLite database with all application history & mappings
│   ├── candidate_profile.json   # Candidate profile and custom screening answers
│   └── master_resume.json       # Master source-of-truth resume JSON
└── output/
    ├── applications/            # All tailored CV PDFs, cover letters, and bookmarklets
    └── applied/                 # Completed applications & verification proof screenshots
```

---

## 2. Web Dashboard Export & Import

In the top navbar of the web dashboard (`http://127.0.0.1:8000`):

- Click **`Export`** to download a portable `.zip` archive through your browser.
- On your other machine, click **`Import`** and select the `.zip` file. The server extracts the artifacts and merges the SQLite records atomically.

Import accepts a multipart request body and compressed ZIP up to 100 MiB, at most 10,000 archive members, and at most 500 MiB expanded total with a 100 MiB per-member limit. These limits are enforced while reading member data, not only from ZIP metadata.

---

## 3. CLI Export & Import

```bash
# Export all data to a backup archive:
python src/job_applier/cli/sync_cli.py export --output my_backup.zip

# Import and merge on another machine:
python src/job_applier/cli/sync_cli.py import --input my_backup.zip
```

### Automatic Legacy Migration

When running `db.py`, the system automatically detects legacy `data/applications_tracker.csv` files and pending disk folders in `output/applications`, importing them directly into SQLite.

---

## 4. Operational Snapshots & Age Encryption (`ops_cli.py`)

For server-side disaster recovery and backup automation, the operational reliability suite provides enhanced snapshot capabilities:

- **Online SQLite Snapshot**: Captures live WAL pages via `Connection.backup` without locking concurrent readers or writers.
- **Quiesced Queue Snapshotting**: Temporarily pauses worker execution while packaging artifacts to guarantee cross-file consistency.
- **Profile Lock Probing**: Tests exclusive lock acquisition on `.browser_profile` before archiving, failing closed if another process is mutating browser state.
- **Lock & Ephemeral Sanitization**: Strips runtime lockfiles (`SingletonLock`, `.profile_ownership.lock`) and ephemeral IPC sockets from archives.
- **Age Encryption**: Encrypts backups using `pyrage` with an off-server recipient key.
- **Schema Downgrade Refusal**: Refuses restoration if the archive schema version exceeds the local codebase version.

```bash
# Quiesced, age-encrypted online backup:
just ops-backup --recipient "age1..."

# Restore from backup with downgrade verification:
just ops-restore backup.zip --identity-file /path/to/key.txt
```

Service-mode backups require `BACKUP_AGE_RECIPIENT` (or `AGE_RECIPIENT`). To deliberately allow a plaintext backup, explicitly set `JOB_APPLIER_ALLOW_UNENCRYPTED_BACKUP=true` for that process; do not use this override for routine service backups.

No-profile backups (`--no-profile`) omit `.browser_profile`, `candidate_profile.json`, `master_resume.json`, and all application artifacts except `APPLY_HERE.txt`, regenerate `data/applications_tracker.csv` from the redacted snapshot, and redact candidate/operator free-text, notification/browser URLs, and worker/session identity columns before `VACUUM`. Job URLs (`applications.job_url`, `processed_jobs.job_url`, `data/processed_jobs.txt`, `data/applications_tracker.csv`, and `APPLY_HERE.txt`) retain their query strings because `sync import` and `ops restore` enforce URL ownership equality via `canonicalize_url` (which preserves non-tracking query parameters such as job IDs).
