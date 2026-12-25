# Compose Stack Nix Artifact and Environment Contract

This repository exposes a Nix flake (`flake.nix`) producing a self-contained
compose stack directory (`packages.x86_64-linux.compose-stack`, also `default`)
and pinned image references (`lib.x86_64-linux.compose-stack-images`) for
orchestrators such as `archnet-cfg`.

## Flake Outputs

- `packages.<system>.compose-stack` (and `default`): Contains `compose.yaml`,
  `compose.dev.yaml`, `deploy/Caddyfile`, and `images.json` mapping `app`,
  `gateway`, `ntfy`, and `cloudflared` to pinned `repo@sha256:digest` image
  references read from `deploy/images.lock.json`. Fails the build if any image
  digest in `deploy/images.lock.json` is missing or `UNPUBLISHED`.
- `lib.<system>.compose-stack-images`: Pure attribute set mapping
  `JOB_APPLIER_IMAGE`, `GATEWAY_IMAGE`, `NTFY_IMAGE`, and `CLOUDFLARED_IMAGE` to
  pinned `repo@sha256:digest` strings.
- `packages.<system>.compose-stack-fixture` and
  `lib.<system>.compose-stack-images-fixture`: Override `allowUnpublished` to
  `true` and substitute `sha256:000...` for any unpublished digest during
  pre-publish testing.
- `checks.<system>.compose-stack`: Builds the published stack, validates YAML
  syntax of `compose.yaml` and `compose.dev.yaml`, enforces loopback-only
  (`127.0.0.1`) host port binds, verifies read-only Nix store compatibility
  (no writable relative bind mounts; `/app/data` via `DATA_DIR`, `/app/output`
  via `OUTPUT_DIR`), and checks `deploy/Caddyfile` and `images.json`.

## Read-Only Store Contract

`compose.yaml` binds `./deploy/Caddyfile:/etc/caddy/Caddyfile:ro` read-only from
the flake output and mounts all writable state and candidate files
(`job_applier.db`, `applications_tracker.csv`, `candidate_profile.json`,
`master_resume.json`) from host paths supplied via `DATA_DIR` and `OUTPUT_DIR`.
Never copy `.env`, secrets, or candidate files into the Nix store.

## Production Environment Variables (Names Only)

Do not commit secret values into repository files or Nix store outputs; inject
all values at runtime via systemd or compose environment files.

- **Pinned images** (supplied from `lib.<system>.compose-stack-images` /
  `images.json`):
  - `JOB_APPLIER_IMAGE` (`web` and `runtime`)
  - `GATEWAY_IMAGE` (`gateway`)
  - `NTFY_IMAGE` (`ntfy`)
  - `CLOUDFLARED_IMAGE` (`cloudflared`)
- **Host paths and loopback ports**:
  - `DATA_DIR` (host directory for DB, tracker CSV, `candidate_profile.json`,
    and `master_resume.json`)
  - `OUTPUT_DIR` (host directory for generated resumes and applications)
  - `JOB_APPLIER_BIND_ADDRESS`, `JOB_APPLIER_PORT`
  - `GATEWAY_BIND_ADDRESS`, `GATEWAY_PORT`
- **Origin, host allowlist, and Cloudflare Access policy**:
  - `PUBLIC_ORIGIN`, `ALLOWED_HOSTS`, `ALLOWED_ORIGINS`
  - `CF_ACCESS_ENABLED` (must stay unset or `true`; `JOB_APPLIER_ALLOW_INSECURE_NO_ACCESS`
    is break-glass only)
  - `CF_ACCESS_AUD`, `CF_ACCESS_TEAM_DOMAIN`, `CF_ACCESS_ALLOWED_IDENTITIES`
- **Secrets**:
  - `GOOGLE_API_KEY`
  - `JOOBLE_API_KEY`
  - `LOCAL_GATEWAY_VIEWER_TOKEN`
  - `NTFY_TOKEN`
  - `CLOUDFLARE_TUNNEL_TOKEN`
  - `VNC_PASSWORD` (legacy takeover credential endpoint only; Wayland viewer uses
    the private Unix socket)
  - `BACKUP_AGE_RECIPIENT`, `AGE_RECIPIENT` (optional, for encrypted CLI
    backups)
- **Notifications (`ntfy`)**:
  - `NTFY_URL`, `NTFY_TOPIC`
  - `NTFY_BASE_URL`, `NTFY_AUTH_DEFAULT_ACCESS`
- **Runtime and daemon settings**:
  - `GEMINI_MODEL`
  - `JOB_APPLIER_DISPLAY_BACKEND`
  - `JOB_APPLIER_RUNTIME_MODE`
  - `JOB_APPLIER_DB_PATH`, `JOB_APPLIER_TRACKER_PATH`, `JOB_APPLIER_PROFILE_DIR`
  - `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `RUNTIME_RFB_SOCKET`, `PROXY_PORT`,
    `NOVNC_DIR`
  - `MIN_DISK_FREE_BYTES`, `MIN_DISK_FREE_PERCENT`

## Dev Overlay Variables (`compose.yaml` + `compose.dev.yaml`)

When deploying the dev overlay from a read-only store path, override these
additional variables so dev stays isolated from production:

- `DEV_DATA_DIR`, `DEV_OUTPUT_DIR`
- `JOB_APPLIER_DEV_BIND_ADDRESS`, `JOB_APPLIER_DEV_PORT`
- `GATEWAY_DEV_BIND_ADDRESS`, `GATEWAY_DEV_PORT`
- `DEV_CF_ACCESS_AUD`, `DEV_PUBLIC_ORIGIN`, `DEV_ALLOWED_ORIGINS`,
  `DEV_ALLOWED_HOSTS`
- `NTFY_DEV_BASE_URL`, `JOB_APPLIER_FILL_ONLY`
