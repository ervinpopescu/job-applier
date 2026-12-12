# Compose Stack Nix Artifact and Environment Contract

This repository exposes a Nix flake (`flake.nix`) producing a self-contained
compose stack directory (`packages.x86_64-linux.compose-stack`, also `default`)
for deployment orchestrators such as `archnet-cfg`.

## Flake Outputs

- `packages.x86_64-linux.compose-stack` (and `default`): Contains `compose.yaml`,
  `compose.dev.yaml`, `deploy/Caddyfile`, and `images.json` mapping `app`,
  `gateway`, `ntfy`, and `cloudflared` to pinned `repo@sha256:digest` image
  references read from `deploy/images.lock.json`. Fails the build if any image
  digest in `deploy/images.lock.json` is missing, `UNPUBLISHED`, or not exactly
  `sha256:` followed by 64 lowercase hexadecimal characters.
- `packages.x86_64-linux.compose-stack-fixture`: Overrides `allowUnpublished` to
  `true` and substitutes `sha256:000...` for any unpublished digest, for
  deployer tests prior to publishing a branch/release `app` image.
- `checks.x86_64-linux.compose-stack`: Validates YAML syntax of `compose.yaml`
  and `compose.dev.yaml`, enforces loopback-only (`127.0.0.1`) host port binds,
  and validates `images.json` keys and digest format.

## Environment Variable Contract (Names Only)

Do not commit secret values into repository files or Nix store outputs; inject
all values at runtime via systemd/compose environment or secret files.

### Dev Stack (`compose.yaml` + `compose.dev.yaml`)

- **Pinned images** (supplied from `images.json`):
  - `JOB_APPLIER_IMAGE` (`app`, shared by `web` and `runtime`)
  - `GATEWAY_IMAGE` (`gateway`)
  - `NTFY_IMAGE` (`ntfy`)
  - `CLOUDFLARED_IMAGE` (`cloudflared`, disabled in dev via `prod-only` profile)
- **Host paths & loopback binds**:
  - `DEV_DATA_DIR`, `DEV_OUTPUT_DIR`
  - `JOB_APPLIER_DEV_BIND_ADDRESS`, `JOB_APPLIER_DEV_PORT`
  - `GATEWAY_DEV_BIND_ADDRESS`, `GATEWAY_DEV_PORT`
- **Origin, host, and Cloudflare Access policy**:
  - `DEV_PUBLIC_ORIGIN`, `DEV_ALLOWED_HOSTS`, `DEV_ALLOWED_ORIGINS`
  - `DEV_CF_ACCESS_AUD`, `CF_ACCESS_TEAM_DOMAIN`, `CF_ACCESS_ALLOWED_IDENTITIES`
  - `CF_ACCESS_ENABLED`: Must stay unset (defaults to `true`) or explicitly `true`.
- **Notifications (`NTFY_*`)**:
  - `NTFY_URL`, `NTFY_TOPIC`, `NTFY_BASE_URL`, `NTFY_DEV_BASE_URL`,
    `NTFY_AUTH_DEFAULT_ACCESS`
- **Secrets**:
  - `GOOGLE_API_KEY`
  - `JOOBLE_API_KEY`
  - `LOCAL_GATEWAY_VIEWER_TOKEN` (used by `gateway`, `web`, and `deploy/Caddyfile`)
  - `NTFY_TOKEN`
  - `CLOUDFLARE_TUNNEL_TOKEN` (used when `prod-only` profile / `cloudflared` runs)
- **Optional runtime tuning**:
  - `GEMINI_MODEL`
  - `JOB_APPLIER_DISPLAY_BACKEND`

### Base / Production Variables (`compose.yaml` without `compose.dev.yaml`)

When running `compose.yaml` alone without the dev overlay, the base service
definitions reference:

- `DATA_DIR`, `OUTPUT_DIR`
- `JOB_APPLIER_BIND_ADDRESS`, `JOB_APPLIER_PORT`
- `GATEWAY_BIND_ADDRESS`, `GATEWAY_PORT`
- `PUBLIC_ORIGIN`, `ALLOWED_HOSTS`, `CF_ACCESS_AUD`
