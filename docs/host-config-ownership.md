# Host configuration ownership

This repository owns the Job Applier application and its container topology. It does
not own the installed host reverse-proxy configuration on the ArchNet host.

## Ownership boundary

- **This repository owns:** `compose.yaml`, the Caddy configuration in `deploy/`,
  the `cloudflared` and `ntfy` Compose services, application APIs, and the
  application authentication requirements (including Cloudflare Access and
  viewer-gate behavior).
- **`archnet-cfg` owns:** the installed host Nginx routes for `/job-applier/`,
  `/jobs`, `/job-applier`, and `/health/job-applier`. The host route for the
  dashboard proxies to the Compose web publication at `127.0.0.1:8001`; the
  vanity paths are host-owned redirects, and the health path is a host-owned
  authenticated probe.
- The application must **never edit `/etc/nginx` or reload host Nginx**. A host
  owner may consume the documented route contract and apply host configuration
  through that owner's reviewed process.

The Compose gateway is a separate application boundary. Its default host
publication is `127.0.0.1:8089` for local inspection; Caddy routes to `web:8000`,
`runtime:6080`, and `ntfy:80` on the Compose network, and `cloudflared` reaches
the gateway internally. Those service-network bindings and container-internal
wildcard listeners are not host exposure. The `cloudflared` connector is
outbound-only and `ntfy` remains an application service behind Caddy.

The `job-applier-dev` Compose project uses a separate `compose.dev.yaml` overlay:
`https://dev-aslan.archnet.lol/job-applier/` routes to loopback `127.0.0.1:8002`,
with isolated `dev-data` and `dev-output` mounts and the dev `CF_ACCESS_AUD`.
The overlay disables its `cloudflared` service so it cannot start a second
tunnel. Never run the submission `worker` against live targets in dev.

## Handoff and rollback order

For a change that affects both application behavior and host routing:

1. The application change updates Compose/Caddy/API/auth behavior first and
   preserves the documented loopback publication defaults.
2. The application owner verifies the container-network route and authentication
   contract without changing host Nginx.
3. The host owner reviews the `/job-applier/` upstream, vanity redirects, and
   health-probe contract against the application release, then separately applies
   the host Nginx change using the host repository's validation and approval
   process.
4. Edge DNS, tunnel, and Access policy changes remain separately owned and are
   not implied by an application or host-route change.

If a release must be rolled back, the host owner first restores the last compatible
host-route contract (or removes the affected host exposure), then the application
owner restores the previous Compose/Caddy/API/auth release. Validate each boundary
again before restoring normal traffic. Do not remove persistent application data
or volumes as part of a route rollback.

## Secrets and exposure

Do not commit, print, or transfer application secrets through host-route changes.
This includes API keys, tunnel tokens, Access audience/team values, identity
allowlists, viewer tokens, VNC passwords, notification tokens, browser sessions,
candidate data, generated applications, and database contents. Host Nginx needs
only its route/proxy contract; it does not need application secret values.
Deployment environments or secret mounts remain responsible for supplying those
values.

A non-loopback bind is an explicit deployment opt-in through the documented
Compose environment variables, not the default contract. The regression test for
this boundary evaluates normalized published host ports only; it intentionally
does not reject internal service bindings or container-network wildcards.
