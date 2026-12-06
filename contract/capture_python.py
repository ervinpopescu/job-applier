#!/usr/bin/env python3
"""Capture API route metadata and seeded responses from an isolated Python checkout."""
from __future__ import annotations

import argparse
import base64
import io
import json
import os
import re
import sys
import tempfile
import zipfile
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("main_checkout", type=Path, help="isolated checkout of the Python main branch")
    parser.add_argument("--output", type=Path, default=Path(__file__).parent)
    args = parser.parse_args()
    checkout = args.main_checkout.resolve()
    sys.path.insert(0, str(checkout / "src"))

    with tempfile.TemporaryDirectory(prefix="ja-python-contract-") as temporary:
        root = Path(temporary)
        os.environ["JOB_APPLIER_DB_PATH"] = str(root / "contract.db")
        os.environ["JOB_APPLIER_TRACKER_PATH"] = os.environ["JOB_APPLIER_DB_PATH"]
        os.environ["CF_ACCESS_ENABLED"] = "false"
        from fastapi.testclient import TestClient
        from job_applier import db
        import importlib
        app_module = importlib.import_module("job_applier.web.app")
        sync_module = importlib.import_module("job_applier.sync")
        queue_module = importlib.import_module("job_applier.automation.queue")
        app_module.project_root = root
        sync_module.get_project_root = lambda: root
        queue_module.get_project_root = lambda: root

        db.init_db(Path(os.environ["JOB_APPLIER_DB_PATH"]))
        for app_id, status in (("app_one", "filled_only"), ("app_two", "dismissed")):
            db.upsert_application(app_id, f"Company {app_id}", "Rust Engineer",
                f"https://example.test/jobs/{app_id}", status=status,
                submission_type="manual", folder_name=app_id, cv_filename="resume.pdf",
                has_cover_letter=False, custom_path=Path(os.environ["JOB_APPLIER_DB_PATH"]))
        conn = db.get_connection(Path(os.environ["JOB_APPLIER_DB_PATH"]))
        conn.executemany(
            "INSERT INTO notifications (notification_id, category, severity, title, message, details_json, acknowledged, acknowledged_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            [
                ("contract-read", "system", "info", "Read notification", "Already acknowledged", "{}", 1, "2026-12-05 13:25:49", "2026-12-05 13:25:49"),
                ("contract-unread", "system", "warning", "Unread notification", "Needs attention", "{}", 0, None, "2026-12-05 13:25:50"),
            ],
        )
        conn.commit()
        conn.close()
        apps = root / "output" / "applications"
        applied = root / "output" / "applied"
        apps.mkdir(parents=True)
        applied.mkdir(parents=True)
        app_module.output_apps_dir = apps
        app_module.output_applied_dir = applied
        folder = apps / "app_one"
        folder.mkdir()
        (folder / "resume.pdf").write_bytes(b"%PDF-1.4 contract fixture")
        (folder / "APPLY_HERE.txt").write_text("https://example.test/jobs/app_one")
        (applied / "contract tracker.csv").write_text("Company,Title,Status\nExample,Engineer,Applied\n")

        openapi = app_module.app.openapi()
        routes: dict[tuple[str, str], dict] = {}
        for path, methods in openapi.get("paths", {}).items():
            for method, operation in methods.items():
                if method.upper() not in {"GET", "POST", "PUT", "PATCH", "DELETE"}:
                    continue
                routes[(method.upper(), path)] = {"method": method.upper(), "path": path,
                    "operationId": operation.get("operationId"), "parameters": operation.get("parameters", []),
                    "requestBody": operation.get("requestBody"), "responses": operation.get("responses", {})}
        for route in app_module.app.routes:
            path = getattr(route, "path", None)
            if not path:
                continue
            for method in getattr(route, "methods", []) or (["WEBSOCKET"] if route.__class__.__name__ == "APIWebSocketRoute" else []):
                routes.setdefault((method, path), {"method": method, "path": path,
                    "openapi": False, "routeType": route.__class__.__name__})

        args.output.mkdir(parents=True, exist_ok=True)
        (args.output / "api-routes.json").write_text(json.dumps({"source": "captured from Python app.openapi() and app.routes", "openapi": openapi, "routes": list(routes.values())}, indent=2) + "\n")

        def request_path(path: str) -> str:
            path = re.sub(r"\{[^}:]+:path\}", "contract.txt", path)
            return re.sub(r"\{[^}]+\}", "app_one", path)

        fixtures = []
        seen: set[tuple[str, str]] = set()
        with TestClient(app_module.app) as client:
            for (method, path), route in sorted(routes.items()):
                if method not in ("GET", "POST", "DELETE") or path == "/{full_path:path}":
                    continue
                concrete = request_path(path)
                if method == "GET" and path != "/api/automation/events" and (method, concrete) not in seen:
                    seen.add((method, concrete))
                    if path == "/api/export":
                        for generated in (apps / "app_one").iterdir():
                            if generated.name not in {"resume.pdf", "APPLY_HERE.txt"}:
                                generated.unlink()
                    response = client.get(concrete, headers={"host": "localhost:8000"})
                    fixtures.append(capture(f"{method.lower()}_{path}", method, concrete, response))
            response = client.get(
                "/api/notifications?after=1&unread_only=true&limit=1",
                headers={"host": "localhost:8000"},
            )
            fixtures.append(capture(
                "get_api_notifications_after-unread", "GET",
                "/api/notifications?after=1&unread_only=true&limit=1", response,
            ))
            # Representative mutations, including a request-validation failure and not-found cases.
            samples = [
                ("POST", "/api/applications/app_one/mark-done", None),
                ("POST", "/api/applications/app_one/update-cover-letter", {"cover_letter": "Contract letter"}),
                ("POST", "/api/applications/cleanup", {}),
                ("DELETE", "/api/applications/not-found", None),
                ("POST", "/api/notifications/not-found/ack", None),
                ("POST", "/api/applications/app_one/prune-by-region", {}),
            ]
            for method, path, body in samples:
                response = client.request(method, path, json=body,
                    headers={"host": "localhost:8000", "origin": "http://localhost:8000"})
                fixtures.append(capture(f"{method.lower()}_{path.strip('/').replace('/', '_')}", method, path, response, body))
        (args.output / "fixtures" / "python-goldens.json").write_text(json.dumps({"seed": {"applications": ["app_one:filled_only", "app_two:dismissed"], "notifications": ["contract-read:acknowledged", "contract-unread:unread"], "output": ["applications/app_one/resume.pdf", "applications/app_one/APPLY_HERE.txt", "applied/contract tracker.csv"]}, "fixtures": fixtures}, indent=2, sort_keys=True) + "\n")


def capture(name, method, path, response, body=None):
    content_type = response.headers.get("content-type", "")
    if "application/zip" in content_type:
        with zipfile.ZipFile(io.BytesIO(response.content)) as archive:
            members = archive.namelist()
        return {
            "name": name, "method": method, "path": path, "requestBody": body,
            "status": response.status_code, "contentType": content_type, "kind": "binary",
            "body_b64": base64.b64encode(response.content).decode("ascii"),
            "volatileMembers": [member for member in members if member == "data/job_applier.db"],
            "volatileFieldsByMember": {
                "manifest.json": ["$.exported_at", "$.machine", "$.os", "$.db_sha256"]
            },
        }
    try:
        payload = response.json()
        kind = "json"
    except (ValueError, json.JSONDecodeError):
        payload = response.text
        kind = "text"
    volatile = ["$.**.created_at", "$.**.updated_at", "$.**.timestamp", "$.**.id", "$.**.lease_token"]
    if name == "get_/api/auth/status":
        volatile.append("$.**.profile_dir:type")
    if name == "get_/api/pipeline/status":
        volatile.extend(["$.logs:length", "$.**.time:type", "$.**.message:type"])
    return {"name": name, "method": method, "path": path, "requestBody": body,
        "status": response.status_code, "contentType": content_type, "kind": kind,
        "response": payload, "volatileFields": volatile}


if __name__ == "__main__":
    main()
