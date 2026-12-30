# Deployment

Job Applier is distributed as an `amd64` container image. CI builds and publishes the image; each server owns its runtime configuration and persistent data. No server hostname, address, username, path, or SSH key needs to be committed to the repository.

## Requirements

- Docker Engine 24 or newer
- Docker Compose v2
- An `amd64` Linux server
- A reverse proxy, VPN, or SSH tunnel for remote access

The dashboard contains personal information and persistent browser sessions. It binds to `127.0.0.1` by default and should not be exposed directly to the public internet.

## Deploy a published image

Create a deployment directory and download the generic configuration:

```bash
mkdir -p job-applier && cd job-applier
curl -fsSLO https://raw.githubusercontent.com/ervinpopescu/job-applier/main/compose.yaml
curl -fsSL https://raw.githubusercontent.com/ervinpopescu/job-applier/main/.env.example -o .env
```

Edit `.env` and set at least `GOOGLE_API_KEY` and `VNC_PASSWORD`.
Cloudflare Access is enabled by default in service mode; do not set
`CF_ACCESS_ENABLED=false` for a deployment. Disabling it in service mode is
refused unless the explicit break-glass
`JOB_APPLIER_ALLOW_INSECURE_NO_ACCESS=true` is set, which emits a loud error log.
`VNC_PASSWORD` must be 1–8 ASCII bytes for classic VNC; use a
deployment secret/file rather than committing it. Set `NTFY_TOKEN` to the
topic-restricted publisher token used by the worker; do not commit its value.
Forks should also change `JOB_APPLIER_IMAGE` to their own GHCR package:

```dotenv
JOB_APPLIER_IMAGE=ghcr.io/owner/job-applier:latest
GOOGLE_API_KEY=replace-me
JOB_APPLIER_BIND_ADDRESS=127.0.0.1
JOB_APPLIER_PORT=8001
GATEWAY_PORT=8089
PUBLIC_ORIGIN=https://jobs.archnet.lol
CLOUDFLARE_TUNNEL_TOKEN=eyJh...
CF_ACCESS_AUD=0cf8...
CF_ACCESS_TEAM_DOMAIN=aged-sunset-0292.cloudflareaccess.com
CF_ACCESS_ALLOWED_IDENTITIES=ervin.popescu10@gmail.com
# Required, never commit a real value; Docker secrets are also supported.
VNC_PASSWORD=replace-with-1-to-8-ascii-bytes
```

Start the application:

```bash
docker compose pull
docker compose up -d
docker compose ps
```

Open it through an SSH tunnel (for local inspection):

```bash
ssh -L 8089:127.0.0.1:8089 -L 8001:127.0.0.1:8001 user@server
```

Then visit <http://127.0.0.1:8089> (through gateway) or <http://127.0.0.1:8001> (direct web) locally.

The runtime requires the same `VNC_PASSWORD` as the web service. It validates the classic VNC limit (1–8 ASCII bytes), generates an ephemeral mode-0600 x11vnc password file, and removes it on shutdown. The dashboard obtains credentials only from its Access-protected same-origin endpoint; they are never placed in URLs or logs. For Docker secrets, mount a secret named `VNC_PASSWORD` at `/run/secrets/VNC_PASSWORD` in both services instead of using an environment value.

For an Access-disabled SSH-tunnel viewer through the loopback gateway, set a separate high-entropy `LOCAL_GATEWAY_VIEWER_TOKEN` in the environment shared by Caddy and web. Caddy injects it only for requests whose Host is `localhost` or `127.0.0.1`; web additionally requires the trusted proxy source and local Host before returning the no-store VNC credential response. Direct web access on loopback remains supported without this gateway token.

The first startup creates privacy-safe candidate and resume templates in the persistent data volume. Complete the candidate profile in the dashboard. To replace the master resume JSON while preserving container ownership:

```bash
docker compose exec -T web sh -c 'cat > /app/data/master_resume.json' < master_resume.json
```

## Isolated development Compose stack

The `job-applier-dev` overlay serves <https://dev-aslan.archnet.lol/job-applier/>
through the loopback web publication at `127.0.0.1:8002`. It uses separate
`dev-data` and `dev-output` directories and its own Cloudflare Access audience
(`DEV_CF_ACCESS_AUD`, not the production `CF_ACCESS_AUD`). It does not run
`cloudflared`; the existing tunnel is not duplicated. Use `just services-dev-config`
to render the overlay, and `just services-dev-up` / `just services-dev-down` to
manage it. Never run the submission `worker` against live targets in dev.

## Build locally instead of using GHCR

Clone the repository and build the exact source checkout:

```bash
git clone https://github.com/ervinpopescu/job-applier.git
cd job-applier
cp .env.example .env
# Edit .env
docker compose up -d --build
```

The Docker build excludes repository `data/`, `output/`, `.env`, and `.browser_profile` content. Personal local data is therefore never copied into the image.

## Persistent data and backups

Compose bind-mounts the canonical host data directories and keeps four named service volumes:

- `${DATA_DIR}` (default `/home/ervin/prjs/job-applier/data`) — profile, master resume, SQLite database, and tracker data
- `${OUTPUT_DIR}` (default `/home/ervin/prjs/job-applier/output`) — generated application packages and PDFs
- `job-applier-browser-profile` — persistent Playwright sessions
- `job-applier-ntfy-data` — persistent notification cache and user db
- `caddy-data` — internal reverse proxy state
- `caddy-config` — internal reverse proxy runtime configuration

The data and output bind mounts are shared by the web and runtime containers, so recreating containers does not require copying the database or generated packages. Ensure the rootless container UID has read/write access to both host directories.

Upgrades preserve the bind-mounted data/output directories and all named service volumes:

```bash
docker compose pull
docker compose up -d --remove-orphans
```

Create an application-level portable backup from the dashboard or with:

```bash
curl -f http://127.0.0.1:8089/api/export -o job-applier-backup.zip
# or directly from the web container port:
# curl -f http://127.0.0.1:8001/api/export -o job-applier-backup.zip
```

Removing the Compose stack with `docker compose down` preserves the bind-mounted data and output directories. Adding `--volumes` only removes the remaining named service volumes, but deleting or replacing the host bind-mounted directories still destroys application data and must only be done after a verified backup.

## Browser automation in containers

The image includes Playwright Chromium and its Linux dependencies. Automated runs fall back to headless mode when no display is available. Interactive platform login windows and desktop Chrome session synchronization require a graphical session and are not available in a normal headless server container. Import an existing application backup/session or place the service behind a private remote desktop environment when interactive login is required.

Chromium receives a 1 GiB shared-memory allocation through Compose. Increase `shm_size` for highly concurrent automation.

## Reverse proxy and authentication

For production zero-trust deployments, see the full guide in [Edge Authentication & Zero-Trust Deployment](edge_auth_deployment.md).

Key architectural points:

- **Canonical Origin**: `https://jobs.archnet.lol/` (with `jobs.aslan.net` and `aslan.archnet.lol/job-applier/` supported as migration/secondary aliases; root path directly targets dashboard and APIs; legacy `/job-applier` route requires full authentication and issues a permanent redirect).
- **Topology**: `cloudflared` -> internal `gateway` (Caddy :80) -> `web:8000` / `runtime:6080` / `ntfy:80`.
- **No Public Origin Ports**: No container ports (`8000`, `6080`, `5900`, `80`) are exposed to the public internet (`0.0.0.0`). Only loopback `127.0.0.1` binds are permitted for local inspection.
- **Edge Access Policy**: Cloudflare Access with exact identity allowlists (`CF_ACCESS_ALLOWED_IDENTITIES`). Cryptographic RS256 JWT validation, bounded JWKS caching, and fail-closed startup verification.
- **Gateway Viewer Authorization**: Caddy enforces `/api/auth/viewer-gate` subrequest authorization on all noVNC HTTP and WebSocket upgrade traffic.
- **Viewer Lifetime**: Server-side WebSocket proxy terminates connection at `min(300, token_exp - now)` seconds (strict 5-minute maximum lifetime).
- **Preserved Volumes**: `job-applier-data`, `job-applier-output`, `job-applier-browser-profile`, `job-applier-ntfy-data`, `caddy-data`, `caddy-config`.

Keep `JOB_APPLIER_BIND_ADDRESS=127.0.0.1` when using Caddy, Nginx, Traefik, Cloudflare Tunnel, or Tailscale. Terminate HTTPS and require authentication at that layer.

For the Hetzner Nginx alias `aslan.archnet.lol/job-applier/`, proxy to the Docker Compose web port `127.0.0.1:8001` (not the separate development port `8000`). Preserve the `/job-applier/` prefix rewrite and forwarded-prefix header so the alias uses the same authenticated web container and database as the canonical origin. The installed host routes are owned by `archnet-cfg`; this repository must not edit `/etc/nginx` or reload host Nginx. See the [host configuration ownership contract](host-config-ownership.md) for `/jobs`, `/health/job-applier`, handoff/rollback ordering, and the secret boundary.

Do not proxy the dashboard publicly without access control. It can expose resumes, contact details, generated documents, and authenticated browser state.

## Safe Compose cutover (manual production procedure)

Use this procedure when cutting over or reconciling a Docker Compose host, especially if containers were started from different worktrees or a legacy native `job-applier.service` still exists. Automated CI does not perform Compose cutovers.

1. **Inspect current containers, working directories, and native units (read-only)**:

   ```bash
   docker ps -a --format 'table {{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Label "com.docker.compose.project.working_dir"}}'
   systemctl --user status job-applier.service || true
   ```

2. **Create a pre-cutover backup**:

   ```bash
   curl -f http://127.0.0.1:8001/api/export -o job-applier-pre-cutover.zip
   ```

3. **Quiesce legacy native service and split-worktree containers**:

   - If `job-applier.service` is active or enabled, stop and disable it so it cannot compete with Compose on data files or ports:

     ```bash
     systemctl --user disable --now job-applier.service
     ```

   - If any container (such as `gateway`) has a `com.docker.compose.project.working_dir` label from another worktree, bring it down from that worktree (or stop and remove only the stray container). **Never** pass `--volumes` during cutover:

     ```bash
     docker compose -f /path/to/other-worktree/compose.yaml down
     ```

4. **Cut over from the canonical deployment directory**:

   Ensure `.env` sets `JOB_APPLIER_PORT=8001` (matching `compose.yaml` and the host Nginx upstream contract), validate the rendered config, pull the exact published `sha-<full commit>` image, and reconcile the stack:

   ```bash
   cd /path/to/canonical/deploy
   export JOB_APPLIER_IMAGE=ghcr.io/ervinpopescu/job-applier:sha-<full commit>
   docker compose config -q
   docker compose pull web runtime
   docker compose up -d --remove-orphans
   ```

5. **Verify health on loopback**:

   ```bash
   docker compose ps
   curl -fsS http://127.0.0.1:8001/api/health/internal
   ```

   Confirm `web` reports healthy on `127.0.0.1:8001`, `runtime` is running and healthy, and `gateway` is listening on `127.0.0.1:8089`. Do not edit `/etc/nginx` or reload host Nginx from this repository; see [host-config-ownership.md](host-config-ownership.md).

## Staged rollback

**Schema 11 warning:** the first start of this release migrates the database
to schema 11. Images built for schema 10 or earlier refuse to open it. Take a
pre-upgrade backup before you deploy. To roll back to a schema 10 or earlier
release, restore that pre-upgrade backup as the rollback source before starting
the older image; changes made after the backup are lost.

When upgrading from schema 9 or earlier, the migration stops, and the
application does not start, if an application row has a NULL id. The error
message gives the SQL statement that repairs the rows.

1. **Quiesce automation and preserve data**: Pause or trigger emergency stop (`cargo run --bin job-applier -- ops emergency-stop` or via the dashboard) before rolling back. Never pass `docker compose down --volumes` and never delete `${DATA_DIR}` or `${OUTPUT_DIR}`.
2. **Coordinate host routes first if the route contract changed**: Follow [host-config-ownership.md](host-config-ownership.md) so the host owner restores the previous `archnet-cfg` Nginx configuration before rolling back the application container.
3. **Roll back the Docker Compose stack**:

   ```bash
   cd /path/to/canonical/deploy
   export JOB_APPLIER_IMAGE=ghcr.io/ervinpopescu/job-applier:sha-<previous commit>
   docker compose pull web runtime
   docker compose up -d --remove-orphans
   curl -fsS http://127.0.0.1:8001/api/health/internal
   ```

   If `compose.yaml` or `deploy/Caddyfile` also changed, restore their previous release revisions before running `docker compose up -d --remove-orphans`.
4. **Roll back an opt-in native `systemd` host**: Check out a clean previous known-good commit or tag (do not use `git reset --hard` over local changes), rebuild with `cargo build --release --bin job-applier` and `(cd frontend && npm ci && npm run build)`, run `systemctl --user restart job-applier.service`, and verify `curl -fsS http://127.0.0.1:8000/api/health/internal`.
5. **Re-verify before resuming automation**: Confirm `/api/health/internal`, `runtime` container health, and Access-gated endpoints succeed before clearing any emergency stop or pause.

## Automatic private-host deployment

The CI/CD workflow supports **opt-in** updates to a native `systemd` user-service host over SSH via an internal runner (such as Actions Runner Controller). Host details are read exclusively from GitHub Secrets and Variables, keeping the repository anonymous.

### 1. Host Target Models

- **Docker Compose (production default, manual cutover)**: Runs `web` (`127.0.0.1:8001`), `gateway` (`127.0.0.1:8089`), `runtime`, `cloudflared`, and `ntfy` from published GHCR images. CI builds and publishes the immutable `sha-<full commit>` image but does **not** automatically deploy Compose.
- **Native Systemd User Service (opt-in CI target)**: Requires both `DEPLOY_ENABLED=true` and `DEPLOY_TARGET=systemd`. Runs `deploy/remote-deploy.sh` over SSH: verifies preflight checks (clean `main` checkout, loaded `job-applier.service`) before mutating the checkout, fast-forwards strictly to `${{ github.sha }}` without `git reset`, rebuilds the Rust binary and Angular frontend, restarts `job-applier.service`, and probes internal loopback health at `http://127.0.0.1:8000/api/health/internal`.

### 2. Prepare the server

Deploy once using the steps above. The deployment user must:

- own the deployment directory;
- have access to Docker Compose (preferably through rootless Docker) for manual Compose deployments, or have `job-applier.service` loaded for opt-in native `systemd` deploys;
- be able to pull the GHCR image when using Compose.

For a private GHCR package, authenticate once on the server using a read-only package token:

```bash
echo "$GHCR_TOKEN" | docker login ghcr.io -u USERNAME --password-stdin
```

### 3. Create a dedicated SSH key

Generate a deployment-only key locally and add its public half to the deployment user's `~/.ssh/authorized_keys`:

```bash
ssh-keygen -t ed25519 -f ./job-applier-deploy -C job-applier-deploy
```

Capture and verify the server host key locally. For a nonstandard SSH port, keep the bracketed host and port produced by `ssh-keyscan`:

```bash
ssh-keyscan -p PORT HOST > known_hosts
ssh-keygen -H -f known_hosts
```

Verify the fingerprint out of band before trusting it. Store the hashed contents of `known_hosts`, not the generated `.old` file.

### 4. Configure GitHub

Create a GitHub Environment named `production`. Add these **Environment secrets**:

| Secret | Value |
| --- | --- |
| `DEPLOY_HOST` | DNS name or address |
| `DEPLOY_USER` | Dedicated deployment user |
| `DEPLOY_PORT` | SSH port |
| `DEPLOY_PATH` | Git checkout directory for opt-in native `systemd` deploys |
| `DEPLOY_SSH_KEY` | Entire private deployment key |
| `DEPLOY_KNOWN_HOSTS` | Verified, preferably hashed, known-hosts entry |

Add these repository **Actions variables** (job-level conditions are evaluated before Environment variables become available):

```text
DEPLOY_ENABLED=true
DEPLOY_TARGET=systemd
```

Both variables are required for the `deploy` job to run. Leaving `DEPLOY_TARGET` unset (or set to any value other than `systemd`) skips the automated host deploy so production Compose hosts are never overwritten by CI.

The workflow contains only secret names. It never contains the host, username, port, or deployment path. Do not enable verbose SSH logging because a resolved IP address may not be covered by GitHub's exact-value masking.

The `deploy` job runs only for pushes to `main` when both `DEPLOY_ENABLED=true` and `DEPLOY_TARGET=systemd` are set. Protect the `production` Environment with required reviewers if deployments need approval. The Compose web healthcheck and the native `systemd` deploy verification both probe `/api/health/internal` on loopback, while the public `/api/health` route remains Access-protected.

## Publishing from a fork

The workflow publishes these GHCR tags:

- `latest` for the default branch;
- `sha-<full commit SHA>` for immutable deployments;
- the Git tag for releases such as `v1.2.0`.

GitHub packages may initially be private. Make the package public for anonymous `docker compose pull`, or document the read-only GHCR login required by your users.
