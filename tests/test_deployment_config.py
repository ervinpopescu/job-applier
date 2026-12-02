import re
import shutil
import subprocess
from pathlib import Path

import yaml  # type: ignore[import-untyped]
from fastapi import FastAPI
from fastapi.testclient import TestClient

from job_applier.web.edge_auth import EdgeAuthConfig, EdgeAuthMiddleware


PROJECT_ROOT = Path(__file__).resolve().parents[1]
_COMPOSE_DEFAULT = re.compile(
    r"\$\{(?P<name>[A-Za-z_][A-Za-z0-9_]*):-(?P<default>[^}]*)\}"
)


def _resolve_compose_defaults(
    value: str, environment: dict[str, str] | None = None
) -> str:
    configured = environment or {}

    def replace(match: re.Match[str]) -> str:
        return configured.get(match.group("name")) or match.group("default")

    return _COMPOSE_DEFAULT.sub(replace, value)


def _published_port(
    service: dict[str, object], environment: dict[str, str] | None = None
) -> tuple[str, int, int]:
    ports = service.get("ports")
    assert isinstance(ports, list) and len(ports) == 1
    port = _resolve_compose_defaults(str(ports[0]), environment)
    host, host_port, container_port = port.split(":")
    return host, int(host_port), int(container_port)


def test_default_compose_publications_are_loopback_and_overrides_are_explicit() -> None:
    """Check normalized Compose ports without rejecting internal service binds."""
    with (PROJECT_ROOT / "compose.yaml").open(encoding="utf-8") as compose_file:
        services = yaml.safe_load(compose_file)["services"]

    assert _published_port(services["web"]) == ("127.0.0.1", 8001, 8000)
    assert _published_port(services["gateway"]) == ("127.0.0.1", 8089, 80)

    override = {
        "JOB_APPLIER_BIND_ADDRESS": "192.0.2.10",
        "GATEWAY_BIND_ADDRESS": "192.0.2.11",
    }
    assert _published_port(services["web"], override) == ("192.0.2.10", 8001, 8000)
    assert _published_port(services["gateway"], override) == ("192.0.2.11", 8089, 80)


def test_compose_web_port_matches_secondary_nginx_alias_documentation() -> None:
    """Keep the host-port contract used by the Hetzner Nginx alias explicit."""
    compose = (PROJECT_ROOT / "compose.yaml").read_text(encoding="utf-8")
    deployment = (PROJECT_ROOT / "docs" / "deployment.md").read_text(encoding="utf-8")

    assert "JOB_APPLIER_PORT:-8001}:8000" in compose
    assert "GATEWAY_PORT:-8089}:80" in compose
    assert "${DATA_DIR:-/home/ervin/prjs/job-applier/data}:/app/data" in compose
    assert "${OUTPUT_DIR:-/home/ervin/prjs/job-applier/output}:/app/output" in compose
    assert "job-applier-data:/app/data" not in compose
    assert "job-applier-output:/app/output" not in compose
    assert "aslan.archnet.lol/job-applier/" in deployment
    assert "127.0.0.1:8001" in deployment
    assert "127.0.0.1:8089" in deployment
    assert "GATEWAY_PORT=8089" in deployment
    assert "separate development port `8000`" in deployment


def test_justfile_service_management_recipes() -> None:
    """Verify that service management recipes exist in justfile and parse cleanly."""
    justfile_text = (PROJECT_ROOT / "justfile").read_text(encoding="utf-8")

    expected_recipes = [
        "services-up",
        "services-down",
        "services-restart",
        "services-reload",
        "services-logs",
        "services-status",
        "services-ps",
        "services-pull",
        "services-build",
        "services-exec",
        "completions",
        "systemd-status",
        "systemd-restart",
        "systemd-logs",
        "systemd-start",
        "systemd-stop",
    ]
    for recipe in expected_recipes:
        assert recipe in justfile_text, f"Recipe '{recipe}' missing from justfile"

    if shutil.which("just"):
        res = subprocess.run(
            ["just", "--list"],
            cwd=PROJECT_ROOT,
            capture_output=True,
            text=True,
            check=True,
        )
        for recipe in expected_recipes:
            assert recipe in res.stdout, f"Recipe '{recipe}' not listed by just --list"

        dry_run = subprocess.run(
            ["just", "-n", "services-reload", "web"],
            cwd=PROJECT_ROOT,
            capture_output=True,
            text=True,
            check=True,
        )
        assert "up -d --no-deps web" in (dry_run.stderr + dry_run.stdout)

        # Verify arg patterns reject unknown services
        invalid_run = subprocess.run(
            ["just", "-n", "services-restart", "invalid_service"],
            cwd=PROJECT_ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
        assert invalid_run.returncode != 0
        assert "does not match pattern" in (invalid_run.stderr + invalid_run.stdout)

        # Verify recipe metadata displays allowed service patterns (--usage on 1.46+, --show on 1.45)
        usage_run = subprocess.run(
            ["just", "--usage", "services-restart"],
            cwd=PROJECT_ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
        if usage_run.returncode != 0:
            usage_run = subprocess.run(
                ["just", "--show", "services-restart"],
                cwd=PROJECT_ROOT,
                capture_output=True,
                text=True,
                check=True,
            )
        assert "web|gateway|runtime|cloudflared|ntfy" in usage_run.stdout


def test_caddyfile_browser_viewer_path_stripping() -> None:
    """Verify that Caddy strips /browser prefix with handle_path before proxying to noVNC."""
    caddyfile = (PROJECT_ROOT / "deploy" / "Caddyfile").read_text(encoding="utf-8")
    assert "handle_path /browser* {" in caddyfile
    assert "reverse_proxy @static_viewer runtime:6080" in caddyfile
    assert "uri /api/auth/viewer-gate" in caddyfile


def test_health_routes_keep_public_access_protected() -> None:
    """The internal health interface is loopback-only while public health requires Access."""
    config = EdgeAuthConfig(
        cf_access_enabled=True,
        cf_access_aud="test-audience",
        cf_access_team_domain="aslan",
        cf_access_allowed_identities={"operator@aslan.net"},
        allowed_hosts={"testserver"},
    )
    test_app = FastAPI()
    test_app.add_middleware(EdgeAuthMiddleware, config=config)

    @test_app.get("/api/health/internal")
    @test_app.get("/api/health")
    def health() -> dict[str, str]:
        return {"status": "ok"}

    loopback_client = TestClient(test_app, client=("127.0.0.1", 50000))
    assert loopback_client.get("/api/health/internal").status_code == 200

    remote_client = TestClient(test_app, client=("192.168.1.100", 50000))
    assert remote_client.get("/api/health/internal").status_code == 401
    assert remote_client.get("/api/health").status_code == 401
