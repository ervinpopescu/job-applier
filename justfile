# JobApplier Command Runner (justfile)
# See available commands by running `just`

default:
    @just --list

compose := if `docker info >/dev/null 2>&1 && echo 1 || echo 0` == "1" { "docker compose" } else { "sudo docker compose" }

# --- Environment & Setup ---

setup:
    cargo fetch
    cd frontend && npm install
    just init-data

init-data:
    @test -e data/candidate_profile.json || cp data/candidate_profile.example.json data/candidate_profile.json
    @test -e data/master_resume.json || cp data/master_resume.example.json data/master_resume.json

build:
    cargo build --release --bin job-applier

# --- Running Web App & Frontend ---

web:
    DISPLAY="${DISPLAY:-:20}" cargo run --bin job-applier -- web --host 127.0.0.1 --port 8000

ui:
    cd frontend && npm start

build-ui:
    cd frontend && npx --yes --package=node@22.12.0 node node_modules/@angular/cli/bin/ng.js build

# --- Docker Services & Orchestration ---

services-up *args:
    {{compose}} up -d {{args}}

services-down *args:
    {{compose}} down {{args}}

services-restart *services:
    {{compose}} restart {{services}}

services-reload *services:
    {{compose}} up -d --no-deps {{services}}

services-logs *services:
    {{compose}} logs --tail=100 -f {{services}}

services-status *services:
    {{compose}} ps {{services}}

alias services-ps := services-status
alias up := services-up
alias down := services-down
alias reload := services-reload
alias logs := services-logs

services-build *services:
    {{compose}} build {{services}}

services-dev-up *args:
    {{compose}} -f compose.yaml -f compose.dev.yaml -p job-applier-dev up -d {{args}}

services-dev-down *args:
    {{compose}} -f compose.yaml -f compose.dev.yaml -p job-applier-dev down {{args}}

services-dev-config:
    {{compose}} -f compose.yaml -f compose.dev.yaml -p job-applier-dev config

# --- Pipeline & Automation ---

worker *args:
    cargo run --bin job-applier -- worker {{args}}

pipeline *args:
    cargo run --bin job-applier -- pipeline {{args}}

pipeline-remote *args:
    cargo run --bin job-applier -- pipeline --remote {{args}}

assistant:
    cargo run --bin job-applier -- assistant

resume *args:
    cargo run --bin job-applier -- resume {{args}}

alias resume-pdf := resume

# --- Authentication & Sessions ---

auth-status:
    cargo run --bin job-applier -- auth status

login platform="linkedin":
    DISPLAY="${DISPLAY:-:20}" cargo run --bin job-applier -- auth login {{platform}}

sync-chrome:
    cargo run --bin job-applier -- auth sync-chrome

# --- Database & Backups ---

export output="job_applier_backup.zip":
    cargo run --bin job-applier -- sync export --output {{output}}

import input="job_applier_backup.zip":
    cargo run --bin job-applier -- sync import --input {{input}}

ops-backup *args:
    cargo run --bin job-applier -- ops backup {{args}}

ops-restore archive *args:
    cargo run --bin job-applier -- ops restore {{archive}} {{args}}

ops-retention *args:
    cargo run --bin job-applier -- ops retention {{args}}

ops-disk-guard *args:
    cargo run --bin job-applier -- ops disk-guard {{args}}

ops-emergency-stop *args:
    cargo run --bin job-applier -- ops emergency-stop {{args}}

ops-unstop *args:
    cargo run --bin job-applier -- ops unstop {{args}}

# --- Queue & Data Hygiene ---

prune-dupes:
    curl -s -X POST http://127.0.0.1:8000/api/applications/prune-duplicates

prune-expired:
    curl -s -X POST http://127.0.0.1:8000/api/applications/prune-inactive

prune-non-emea:
    curl -s -X POST http://127.0.0.1:8000/api/applications/prune-by-region -H "Content-Type: application/json" -d '{"region": "EMEA", "strict": true}'

# --- Testing & Quality ---

test *args:
    cargo test --workspace {{args}}

contract-check:
    cargo test -p job-applier-web --test contract_parity

test-ui:
    cd frontend && npx --yes --package=node@22.12.0 node node_modules/@angular/cli/bin/ng.js test --watch=false

lint:
    cargo clippy --workspace --all-targets -- -D warnings

format:
    cargo fmt --all
    cd frontend && npm run format

format-check:
    cargo fmt --all -- --check
    cd frontend && npm run format:check

check:
    just format-check
    just lint
    just test
    just test-ui
    just build-ui
