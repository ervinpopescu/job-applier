from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from io import BytesIO
from pathlib import Path

import importlib

import pandas as pd  # type: ignore[import-not-found]
import pytest  # type: ignore[import-not-found]
from fastapi import UploadFile  # type: ignore[import-not-found]
from fastapi.testclient import TestClient  # type: ignore[import-not-found]

from job_applier.db import (  # type: ignore[import-not-found]
    get_connection,
    init_db,
    upsert_application,
)

app_module = importlib.import_module("job_applier.web.app")


@pytest.fixture
def client() -> TestClient:
    return TestClient(app_module.app)


def _set_test_db(monkeypatch, tmp_path: Path) -> Path:
    db_path = tmp_path / "identity.db"
    monkeypatch.setenv("JOB_APPLIER_DB_PATH", str(db_path))
    init_db(db_path)
    return db_path


def test_apply_unknown_activity_is_not_queued(
    client: TestClient, tmp_path, monkeypatch
) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    upsert_application(
        "identity-unknown-apply",
        "Example Co",
        "Engineer",
        "https://jobs.example.test/unknown",
        custom_path=db_path,
    )
    monkeypatch.setattr(
        "job_applier.scrapers.activity_checker.is_job_active",
        lambda url, timeout=5: (None, "Connection failed"),
    )

    response = client.post(
        "/api/applications/identity-unknown-apply/apply",
        json={"mode": "autonomous"},
    )

    assert response.status_code == 409
    with get_connection(db_path) as conn:
        assert (
            conn.execute(
                "SELECT 1 FROM automation_jobs WHERE app_id = ?",
                ("identity-unknown-apply",),
            ).fetchone()
            is None
        )


def test_apply_positive_activity_is_queued(
    client: TestClient, tmp_path, monkeypatch
) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    upsert_application(
        "identity-active-apply",
        "Example Co",
        "Engineer",
        "https://boards.greenhouse.io/example/jobs/active",
        custom_path=db_path,
    )
    monkeypatch.setattr(
        "job_applier.scrapers.activity_checker.is_job_active",
        lambda url, timeout=5: (True, "Active"),
    )

    response = client.post(
        "/api/applications/identity-active-apply/apply",
        json={"mode": "autonomous"},
    )

    assert response.status_code == 202
    assert response.json()["status"] == "queued"


def test_batch_unknown_package_is_retained_and_not_queued(
    client: TestClient, tmp_path, monkeypatch
) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    upsert_application(
        "identity-unknown-batch",
        "Unknown Co",
        "Engineer",
        "https://jobs.example.test/unknown-batch",
        custom_path=db_path,
    )
    upsert_application(
        "identity-active-batch",
        "Active Co",
        "Engineer",
        "https://jobs.lever.co/example/active",
        custom_path=db_path,
    )

    def activity(url: str, timeout: int = 5) -> tuple[bool | None, str]:
        return (None, "Unavailable") if "unknown" in url else (True, "Active")

    monkeypatch.setattr("job_applier.scrapers.activity_checker.is_job_active", activity)
    response = client.post(
        "/api/batch-apply",
        json={
            "app_ids": ["identity-unknown-batch", "identity-active-batch"],
            "mode": "autonomous",
        },
    )

    assert response.status_code == 202
    assert response.json()["queued_count"] == 1
    assert response.json()["skipped"] == [
        {"app_id": "identity-unknown-batch", "reason": "Unavailable"}
    ]
    with get_connection(db_path) as conn:
        assert (
            conn.execute(
                "SELECT 1 FROM automation_jobs WHERE app_id = ?",
                ("identity-unknown-batch",),
            ).fetchone()
            is None
        )


def test_tracker_associates_folder_using_canonical_url(tmp_path, monkeypatch) -> None:
    applied_dir = tmp_path / "applied"
    folder = applied_dir / "Example_Engineer_1"
    folder.mkdir(parents=True)
    (folder / "APPLY_HERE.txt").write_text(
        "https://example.test/jobs/1/?gclid=tracking", encoding="utf-8"
    )
    monkeypatch.setattr(app_module, "output_applied_dir", applied_dir)
    monkeypatch.setattr(
        app_module,
        "load_tracker",
        lambda: pd.DataFrame(
            [
                {
                    "job_url": "https://example.test/jobs/1/",
                    "company": "Example",
                    "title": "Engineer",
                    "status": "applied",
                    "folder_name": "",
                }
            ]
        ),
    )
    monkeypatch.setattr(
        app_module, "get_tracker_stats", lambda: {"total_applications": 1}
    )

    result = app_module.get_tracker_data(status=None)

    assert result["records"][0]["folder_name"] == folder.name


def test_delete_uses_persisted_folder_mapping(tmp_path, monkeypatch) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    applications_dir = tmp_path / "applications"
    applications_dir.mkdir()
    persisted_folder = applications_dir / "Acme_Engineer"
    persisted_folder.mkdir()
    (persisted_folder / "private_resume.pdf").write_bytes(b"synthetic PII")
    upsert_application(
        "Acme_Engineer_abc123",
        "Acme",
        "Engineer",
        "https://jobs.example.test/acme/engineer",
        folder_name=persisted_folder.name,
        custom_path=db_path,
    )
    monkeypatch.setattr(app_module, "output_apps_dir", applications_dir)

    result = app_module.delete_application("Acme_Engineer_abc123")

    assert result["status"] == "success"
    assert not persisted_folder.exists()
    with get_connection(db_path) as conn:
        assert (
            conn.execute(
                "SELECT status FROM applications WHERE id = ?",
                ("Acme_Engineer_abc123",),
            ).fetchone()["status"]
            == "dismissed"
        )


def test_delete_rejects_escaping_persisted_folder_and_preserves_outside_target(
    tmp_path, monkeypatch
) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    applications_dir = tmp_path / "applications"
    applications_dir.mkdir()
    outside_dir = tmp_path / "outside_secret"
    outside_dir.mkdir()
    (outside_dir / "keep.txt").write_text("must survive", encoding="utf-8")

    upsert_application(
        "Acme_Escape_1",
        "Acme",
        "Engineer",
        "https://jobs.example.test/acme/escape-1",
        folder_name="../outside_secret",
        custom_path=db_path,
    )
    symlink_folder = applications_dir / "symlink_escape"
    symlink_folder.symlink_to(outside_dir, target_is_directory=True)
    upsert_application(
        "Acme_Escape_2",
        "Acme",
        "Engineer",
        "https://jobs.example.test/acme/escape-2",
        folder_name=symlink_folder.name,
        custom_path=db_path,
    )
    monkeypatch.setattr(app_module, "output_apps_dir", applications_dir)

    for bad_id in ("Acme_Escape_1", "Acme_Escape_2", "."):
        with pytest.raises(app_module.HTTPException) as exc_info:
            app_module.delete_application(bad_id)
        assert exc_info.value.status_code == 404

    assert applications_dir.is_dir()
    assert (outside_dir / "keep.txt").read_text(encoding="utf-8") == "must survive"
    with get_connection(db_path) as conn:
        statuses = {
            row["id"]: row["status"]
            for row in conn.execute("SELECT id, status FROM applications;").fetchall()
        }
    assert statuses == {"Acme_Escape_1": "pending", "Acme_Escape_2": "pending"}


def test_mark_done_restores_package_when_tracker_update_fails(
    tmp_path, monkeypatch
) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    applications_dir = tmp_path / "applications"
    applied_dir = tmp_path / "applied"
    applied_dir.mkdir(parents=True)
    package = applications_dir / "persisted-folder"
    package.mkdir(parents=True)
    (package / "CV_Acme.pdf").write_bytes(b"synthetic resume")
    (package / "APPLY_HERE.txt").write_text(
        "https://jobs.example.test/acme/engineer", encoding="utf-8"
    )
    upsert_application(
        "Acme_Engineer_abc123",
        "Acme",
        "Engineer",
        "https://jobs.example.test/acme/engineer",
        folder_name=package.name,
        custom_path=db_path,
    )
    monkeypatch.setattr(app_module, "output_apps_dir", applications_dir)
    monkeypatch.setattr(app_module, "output_applied_dir", applied_dir)
    tracker_called = False

    def fail_record(**_: object) -> None:
        nonlocal tracker_called
        tracker_called = True
        assert (applied_dir / package.name).exists()
        raise RuntimeError("injected tracker failure")

    monkeypatch.setattr(app_module, "record_application", fail_record)

    with pytest.raises(app_module.HTTPException) as exc_info:
        app_module.mark_application_done("Acme_Engineer_abc123")

    assert tracker_called is True
    assert exc_info.value.status_code == 500
    assert "injected tracker failure" in exc_info.value.detail
    assert package.exists()
    assert not (applied_dir / package.name).exists()
    with get_connection(db_path) as conn:
        assert (
            conn.execute(
                "SELECT status FROM applications WHERE id = ?",
                ("Acme_Engineer_abc123",),
            ).fetchone()["status"]
            == "pending"
        )


def test_mark_done_surfaces_move_rollback_failure_without_corrupting_db(
    tmp_path, monkeypatch
) -> None:
    db_path = _set_test_db(monkeypatch, tmp_path)
    applications_dir = tmp_path / "applications"
    applied_dir = tmp_path / "applied"
    applied_dir.mkdir(parents=True)
    package = applications_dir / "persisted-folder"
    package.mkdir(parents=True)
    (package / "CV_Acme.pdf").write_bytes(b"synthetic resume")
    (package / "APPLY_HERE.txt").write_text(
        "https://jobs.example.test/acme/engineer", encoding="utf-8"
    )
    upsert_application(
        "Acme_Engineer_abc123",
        "Acme",
        "Engineer",
        "https://jobs.example.test/acme/engineer",
        folder_name=package.name,
        custom_path=db_path,
    )
    monkeypatch.setattr(app_module, "output_apps_dir", applications_dir)
    monkeypatch.setattr(app_module, "output_applied_dir", applied_dir)
    monkeypatch.setattr(
        "job_applier.automation.queue.mark_application_applied",
        lambda *_args, **_kwargs: False,
    )

    real_move = app_module.shutil.move
    move_calls = 0

    def fail_on_restore(src: str, dst: str) -> str:
        nonlocal move_calls
        move_calls += 1
        if move_calls == 2:
            raise OSError("disk read-only during rollback")
        return real_move(src, dst)

    monkeypatch.setattr(app_module.shutil, "move", fail_on_restore)

    with pytest.raises(app_module.HTTPException) as exc_info:
        app_module.mark_application_done("Acme_Engineer_abc123")

    assert move_calls == 2
    assert exc_info.value.status_code == 500
    assert "Application queue state was not updated" in exc_info.value.detail
    assert "package restoration failed: disk read-only during rollback" in (
        exc_info.value.detail
    )
    assert not package.exists()
    assert (applied_dir / package.name).exists()
    with get_connection(db_path) as conn:
        assert (
            conn.execute(
                "SELECT status FROM applications WHERE id = ?",
                ("Acme_Engineer_abc123",),
            ).fetchone()["status"]
            == "applied"
        )


def test_import_committed_with_warning_is_success_with_warning(
    client: TestClient, tmp_path, monkeypatch
) -> None:
    monkeypatch.setattr(app_module, "project_root", tmp_path)
    monkeypatch.setattr(
        app_module,
        "import_bundle",
        lambda path: {
            "status": "committed_with_warning",
            "warning": "recovery cleanup deferred",
            "imported_applications": 1,
            "merged_db_records": 1,
        },
    )

    response = client.post(
        "/api/import",
        files={"file": ("bundle.zip", b"zip content", "application/zip")},
    )

    assert response.status_code == 200
    payload = response.json()
    assert payload["status"] == "committed_with_warning"
    assert payload["warning"] == "recovery cleanup deferred"
    assert "Warning: recovery cleanup deferred" in payload["message"]


def test_concurrent_imports_use_unique_secure_temp_files(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(app_module, "project_root", tmp_path)
    seen_paths: list[Path] = []

    def fake_import(path: Path) -> dict[str, object]:
        seen_paths.append(path)
        assert path.is_file()
        assert path.read_bytes() == b"zip content"
        return {"status": "success", "imported_applications": 0, "merged_db_records": 0}

    monkeypatch.setattr(app_module, "import_bundle", fake_import)

    def upload() -> dict[str, object]:
        return app_module.import_applications_bundle(
            UploadFile(filename="bundle.zip", file=BytesIO(b"zip content"))
        )

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: upload(), range(2)))

    assert all(result["status"] == "success" for result in results)
    assert len({path.name for path in seen_paths}) == 2
    assert all(not path.exists() for path in seen_paths)
