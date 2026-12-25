#!/usr/bin/env bash
set -euo pipefail

# Opt-in native systemd deployment runner executed by CI over SSH.
# Automated Compose deployment is intentionally disabled until manual cutover.

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "Required command not found: $1"
}

case "${DEPLOY_TARGET:-}" in
systemd) ;;
compose)
  die "Automated Compose deployment is disabled; follow manual Compose cutover guidance in docs/deployment.md."
  ;;
"")
  die "DEPLOY_TARGET must be explicitly set to 'systemd'."
  ;;
*)
  die "Invalid DEPLOY_TARGET '${DEPLOY_TARGET}'. Expected 'systemd'."
  ;;
esac

[ -n "${DEPLOY_PATH:-}" ] || die "DEPLOY_PATH must be set."
[ -d "$DEPLOY_PATH" ] || die "DEPLOY_PATH does not exist: $DEPLOY_PATH"
[ -n "${DEPLOY_SHA:-}" ] || die "DEPLOY_SHA must be set to the exact CI commit SHA."

require_cmd git
require_cmd cargo
require_cmd npm
require_cmd systemctl
require_cmd curl

cd -- "$DEPLOY_PATH"
canonical_dir="$(pwd -P)"

# Preflight before any checkout mutations.
[ -e .git ] || die "Systemd deployment requires a git checkout in $canonical_dir."
git rev-parse --is-inside-work-tree >/dev/null 2>&1 ||
  die "Expected a git work tree in $canonical_dir."

if [ -n "$(git status --porcelain)" ]; then
  die "Git working tree in $canonical_dir has uncommitted changes; refusing destructive reset."
fi

branch="$(git symbolic-ref --short HEAD 2>/dev/null || true)"
if [ "$branch" != "main" ]; then
  die "Git checkout in $canonical_dir is on '${branch:-detached HEAD}', expected 'main'."
fi

load_state="$(systemctl --user show -p LoadState --value job-applier.service)"
if [ "$load_state" != "loaded" ]; then
  die "Native unit job-applier.service is not loaded (LoadState='${load_state:-missing}'); refusing native deploy."
fi

# Safe fast-forward to the exact CI SHA (no git reset).
git fetch --prune origin main
git merge-base --is-ancestor "$DEPLOY_SHA" origin/main ||
  die "Commit $DEPLOY_SHA is not reachable on origin/main."
git merge --ff-only "$DEPLOY_SHA" ||
  die "Cannot fast-forward '$branch' to '$DEPLOY_SHA'; resolve divergence manually."

cargo build --release --bin job-applier
(
  cd frontend
  npm ci
  npm run build
)
systemctl --user restart job-applier.service

health_url="${DEPLOY_HEALTH_URL:-http://127.0.0.1:8000/api/health/internal}"
attempts="${DEPLOY_HEALTH_ATTEMPTS:-15}"
sleep_secs="${DEPLOY_HEALTH_SLEEP:-2}"
attempt=0
while true; do
  if systemctl --user is-active --quiet job-applier.service &&
    curl -fsS --max-time 5 "$health_url" >/dev/null; then
    break
  fi
  attempt=$((attempt + 1))
  if [ "$attempt" -ge "$attempts" ]; then
    systemctl --user status --no-pager job-applier.service >&2 || true
    die "Systemd deployment health verification failed after $attempts attempts."
  fi
  sleep "$sleep_secs"
done
