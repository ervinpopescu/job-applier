# Architecture & Project Structure

This document outlines the directory layout and core crates of `job-applier`.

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
