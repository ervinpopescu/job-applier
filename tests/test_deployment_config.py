import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from job_applier.web.edge_auth import EdgeAuthConfig, EdgeAuthMiddleware


PROJECT_ROOT = Path(__file__).resolve().parents[1]
_MINIMAL_COMPOSE_ENV_KEYS = (
    "PATH",
    "HOME",
    "DOCKER_CONFIG",
    "XDG_CONFIG_HOME",
    "TMPDIR",
)
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "::1"})

PortPublication = tuple[str, str, int, str]

_EXPECTED_DEFAULT_PUBLICATIONS: dict[str, list[PortPublication]] = {
    "gateway": [("127.0.0.1", "8089", 80, "tcp")],
    "web": [("127.0.0.1", "8001", 8000, "tcp")],
    "runtime": [],
    "cloudflared": [],
    "ntfy": [],
}


def _sanitized_compose_env(overrides: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        key: os.environ[key] for key in _MINIMAL_COMPOSE_ENV_KEYS if key in os.environ
    }
    env.setdefault("PATH", os.defpath)
    if overrides:
        env.update(overrides)
    return env


def _is_ci_required() -> bool:
    return any(
        os.environ.get(key, "").strip().lower() in {"1", "true", "yes"}
        for key in ("CI", "GITHUB_ACTIONS", "REQUIRE_DOCKER_COMPOSE")
    )


def _require_compose_cli(env: dict[str, str]) -> str:
    docker_bin = shutil.which("docker", path=env["PATH"])
    if docker_bin is None:
        reason = "docker CLI not found on PATH"
    else:
        probe = subprocess.run(
            [docker_bin, "compose", "version"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0:
            return docker_bin
        detail = (probe.stderr or probe.stdout).strip()
        reason = f"`docker compose version` exited {probe.returncode}" + (
            f": {detail}" if detail else ""
        )

    if _is_ci_required():
        pytest.fail(f"Docker Compose parser is required in CI: {reason}")
    pytest.skip(f"Docker Compose parser unavailable locally: {reason}")
    raise AssertionError(reason)


def _render_compose_services(
    *,
    compose_path: Path | tuple[Path, ...] | None = None,
    compose_yaml: str | None = None,
    env_overrides: dict[str, str] | None = None,
) -> dict[str, dict[str, Any]]:
    env = _sanitized_compose_env(env_overrides)
    docker_bin = _require_compose_cli(env)
    compose_files = compose_path if isinstance(compose_path, tuple) else (compose_path,)
    command = [docker_bin, "compose"]
    for path in compose_files:
        if path is not None:
            command.extend(("-f", str(path)))
    if compose_path is None:
        command.extend(("-f", "-"))
    command.extend(("--env-file", os.devnull, "config", "--format", "json"))
    result = subprocess.run(
        command,
        env=env,
        input=compose_yaml,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or f"exit status {result.returncode}"
        pytest.fail(f"docker compose config failed: {detail}")

    try:
        rendered = json.loads(result.stdout)
    except json.JSONDecodeError as exc:
        pytest.fail(f"docker compose config emitted invalid JSON ({exc.msg})")
        raise

    services = rendered.get("services") if isinstance(rendered, dict) else None
    if not isinstance(services, dict):
        pytest.fail("docker compose config output missing services mapping")
        raise AssertionError("docker compose config output missing services mapping")
    return services


def _service_publications(
    services: dict[str, dict[str, Any]],
) -> dict[str, list[PortPublication]]:
    publications: dict[str, list[PortPublication]] = {}
    for service_name, service in services.items():
        raw_ports = service.get("ports")
        if raw_ports is None:
            publications[service_name] = []
            continue
        assert isinstance(raw_ports, list), (
            f"Expected ports list for {service_name}, got {type(raw_ports).__name__}"
        )
        normalized: list[PortPublication] = []
        for entry in raw_ports:
            assert isinstance(entry, dict), (
                f"Expected port object for {service_name}, got {type(entry).__name__}"
            )
            host_ip = str(entry.get("host_ip") or "")
            published = str(entry.get("published") or "")
            target = int(entry["target"])
            protocol = str(entry.get("protocol") or "tcp")
            normalized.append((host_ip, published, target, protocol))
        publications[service_name] = normalized
    return publications


def _assert_loopback_publication_contract(
    publications: dict[str, list[PortPublication]],
    expected_ports: dict[str, tuple[str, int]],
) -> None:
    assert set(publications) >= set(expected_ports)
    for service_name, ports in publications.items():
        if service_name not in expected_ports:
            assert ports == [], (
                f"Unexpected port publication on {service_name}: {ports}"
            )
            continue
        published_port, target_port = expected_ports[service_name]
        assert len(ports) == 1, f"Expected one port on {service_name}, got {ports}"
        host_ip, published, target, protocol = ports[0]
        assert host_ip in _LOOPBACK_HOSTS, (
            f"Non-loopback host_ip {host_ip!r} on {service_name}"
        )
        assert (published, target, protocol) == (published_port, target_port, "tcp")


def test_default_compose_publications_are_loopback_and_overrides_are_explicit() -> None:
    """Check Compose-rendered ports across all services without a Docker daemon."""
    compose_path = PROJECT_ROOT / "compose.yaml"
    default_publications = _service_publications(
        _render_compose_services(compose_path=compose_path)
    )
    assert default_publications == _EXPECTED_DEFAULT_PUBLICATIONS
    _assert_loopback_publication_contract(
        default_publications,
        {"web": ("8001", 8000), "gateway": ("8089", 80)},
    )

    override_publications = _service_publications(
        _render_compose_services(
            compose_path=compose_path,
            env_overrides={
                "JOB_APPLIER_BIND_ADDRESS": "192.0.2.10",
                "GATEWAY_BIND_ADDRESS": "192.0.2.11",
            },
        )
    )
    assert override_publications == {
        "gateway": [("192.0.2.11", "8089", 80, "tcp")],
        "web": [("192.0.2.10", "8001", 8000, "tcp")],
        "runtime": [],
        "cloudflared": [],
        "ntfy": [],
    }


@pytest.mark.parametrize(
    ("compose_yaml", "should_pass"),
    [
        (
            """
services:
  web:
    image: alpine
    ports:
      - target: 8000
        published: "8001"
        host_ip: "${JOB_APPLIER_BIND_ADDRESS-127.0.0.1}"
        protocol: tcp
  gateway:
    image: alpine
    ports:
      - "[::1]:8089:80/tcp"
  runtime:
    image: alpine
""",
            True,
        ),
        (
            """
services:
  web:
    image: alpine
    ports:
      - "8001:8000"
  gateway:
    image: alpine
    ports:
      - "127.0.0.1:8089:80"
""",
            False,
        ),
        (
            """
services:
  web:
    image: alpine
    ports:
      - "0.0.0.0:8001:8000"
  gateway:
    image: alpine
    ports:
      - "127.0.0.1:8089:80"
""",
            False,
        ),
        (
            """
services:
  web:
    image: alpine
    ports:
      - "127.0.0.1:8001:8000"
  gateway:
    image: alpine
    ports:
      - "127.0.0.1:8089:80"
  ntfy:
    image: alpine
    ports:
      - "127.0.0.1:8080:80"
""",
            False,
        ),
    ],
    ids=[
        "longform-ipv6-suffix",
        "bare-wildcard",
        "explicit-wildcard",
        "extra-service-port",
    ],
)
def test_compose_publication_contract_handles_normalized_formats_and_mutations(
    compose_yaml: str, should_pass: bool
) -> None:
    """Verify real Compose normalization and fail on wildcard or extra publications."""
    publications = _service_publications(
        _render_compose_services(compose_yaml=compose_yaml)
    )
    expected = {"web": ("8001", 8000), "gateway": ("8089", 80)}
    if should_pass:
        _assert_loopback_publication_contract(publications, expected)
    else:
        with pytest.raises(AssertionError):
            _assert_loopback_publication_contract(publications, expected)


def test_development_compose_isolated_from_production() -> None:
    """Render the dev overlay without a daemon and enforce its isolation contract."""
    services = _render_compose_services(
        compose_path=(
            PROJECT_ROOT / "compose.yaml",
            PROJECT_ROOT / "compose.dev.yaml",
        )
    )

    publications = _service_publications(services)
    assert publications == {
        "gateway": [("127.0.0.1", "8090", 80, "tcp")],
        "web": [("127.0.0.1", "8002", 8000, "tcp")],
        "runtime": [],
        "ntfy": [],
    }
    assert "cloudflared" not in services
    assert "dev-aslan.archnet.lol" in services["web"]["environment"]["ALLOWED_HOSTS"]
    assert (
        services["web"]["environment"]["PUBLIC_ORIGIN"]
        == "https://dev-aslan.archnet.lol"
    )
    assert services["ntfy"]["environment"]["NTFY_BASE_URL"] == "http://ntfy:80"
    for service_name in ("web", "runtime"):
        mounts = services[service_name]["volumes"]
        targets = {mount["target"]: mount["source"] for mount in mounts}
        assert targets["/app/data"].endswith("/dev-data")
        assert targets["/app/output"].endswith("/dev-output")
        assert not targets["/app/data"].endswith("/data")
        assert not targets["/app/output"].endswith("/output")


def test_ntfy_defaults_to_deny_all_and_worker_uses_token_auth() -> None:
    compose = (PROJECT_ROOT / "compose.yaml").read_text(encoding="utf-8")

    assert "NTFY_AUTH_DEFAULT_ACCESS: ${NTFY_AUTH_DEFAULT_ACCESS:-deny-all}" in compose
    assert compose.count("NTFY_TOKEN: ${NTFY_TOKEN:-}") >= 2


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
