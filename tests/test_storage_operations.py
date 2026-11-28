from __future__ import annotations

import os
import shutil
import sqlite3
import zipfile
from pathlib import Path
from unittest.mock import patch

import pytest  # type: ignore[import-not-found]

from job_applier.db import (  # type: ignore[import-not-found]
    StorageCoordinationError,
    exclusive_db_operation,
    get_connection,
    init_db,
    upsert_application,
)
from job_applier.sync import _publish_transaction, import_bundle  # type: ignore[import-not-found]


def _bundle(path: Path, source_db: Path) -> Path:
    with zipfile.ZipFile(path, "w") as archive:
        archive.write(source_db, "data/job_applier.db")
    return path


def test_exclusive_operation_refuses_while_live_connection_is_open(tmp_path: Path):
    db_path = tmp_path / "live.db"
    init_db(db_path)
    conn = get_connection(db_path)
    try:
        with pytest.raises(StorageCoordinationError, match="did not drain"):
            with exclusive_db_operation(db_path, timeout=0.05):
                pass
    finally:
        conn.close()


def test_import_removes_nonempty_live_wal_sidecars(tmp_path: Path):
    live_db = tmp_path / "live.db"
    source_db = tmp_path / "source.db"
    init_db(live_db)
    init_db(source_db)
    upsert_application(
        "incoming", "Acme", "Engineer", "https://incoming", custom_path=source_db
    )

    live_conn = get_connection(live_db)
    live_conn.execute(
        "INSERT INTO applications (id, company, title, job_url, folder_name, created_at, updated_at) "
        "VALUES ('old', 'Old', 'Engineer', 'https://old', 'old', datetime('now'), datetime('now'))"
    )
    live_conn.commit()
    live_conn.close()
    Path(f"{live_db}-wal").write_bytes(b"stale wal")
    Path(f"{live_db}-shm").write_bytes(b"stale shm")

    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        report = import_bundle(
            _bundle(tmp_path / "bundle.zip", source_db), custom_db_path=live_db
        )

    assert report["status"] == "success"
    assert not Path(f"{live_db}-wal").exists()
    assert not Path(f"{live_db}-shm").exists()
    conn = sqlite3.connect(live_db)
    assert conn.execute("SELECT id FROM applications WHERE id = 'incoming'").fetchone()
    conn.close()


@pytest.mark.parametrize("db_name", ["live.db", "live.sqlite", "live-custom"])
def test_import_clears_stale_sidecars_for_any_database_name(
    tmp_path: Path, db_name: str
):
    live_db = tmp_path / db_name
    source_db = tmp_path / "source.db"
    init_db(live_db)
    init_db(source_db)
    for suffix in ("-wal", "-shm"):
        Path(f"{live_db}{suffix}").write_bytes(b"stale")

    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        report = import_bundle(
            _bundle(tmp_path / "bundle.zip", source_db), custom_db_path=live_db
        )

    assert report["status"] == "success"
    assert not Path(f"{live_db}-wal").exists()
    assert not Path(f"{live_db}-shm").exists()


def test_import_failure_restores_custom_database_and_sidecars(tmp_path: Path):
    live_db = tmp_path / "live-custom.sqlite"
    staged_db = tmp_path / "staged.db"
    init_db(live_db)
    init_db(staged_db)
    staged_artifact = tmp_path / "staged.txt"
    artifact_destination = tmp_path / "output" / "artifact.txt"
    staged_artifact.write_text("new", encoding="utf-8")
    original_db = live_db.read_bytes()
    original_sidecars = {}
    for suffix in ("-wal", "-shm"):
        sidecar = Path(f"{live_db}{suffix}")
        sidecar.write_bytes(f"old{suffix}".encode())
        original_sidecars[sidecar] = sidecar.read_bytes()

    real_replace = os.replace
    calls = 0

    def fail_second(src, dst):
        nonlocal calls
        calls += 1
        if calls == 2:
            raise OSError("injected publication failure")
        return real_replace(src, dst)

    with patch("job_applier.sync.os.replace", side_effect=fail_second):
        with pytest.raises(OSError, match="injected publication failure"):
            _publish_transaction(
                [(staged_db, live_db), (staged_artifact, artifact_destination)],
                tmp_path / "recovery",
            )

    assert live_db.read_bytes() == original_db
    assert {path: path.read_bytes() for path in original_sidecars} == original_sidecars


def test_import_merges_canonical_url_under_existing_id(tmp_path: Path):
    live_db = tmp_path / "live.db"
    source_db = tmp_path / "source.db"
    init_db(live_db)
    init_db(source_db)
    upsert_application(
        "existing-id",
        "Acme",
        "Engineer",
        "https://Example.com/jobs/1/?utm_source=mail",
        status="applied",
        folder_name="existing-artifacts",
        has_artifacts=False,
        custom_path=live_db,
    )
    upsert_application(
        "incoming-id",
        "Acme",
        "Engineer",
        "https://example.com/jobs/1",
        status="pending",
        custom_path=source_db,
    )

    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        report = import_bundle(
            _bundle(tmp_path / "bundle.zip", source_db), custom_db_path=live_db
        )

    assert report["status"] == "success"
    conn = sqlite3.connect(live_db)
    assert conn.execute("SELECT COUNT(*) FROM applications").fetchone()[0] == 1
    row = conn.execute(
        "SELECT id, status, folder_name, has_artifacts FROM applications"
    ).fetchone()
    assert row == ("existing-id", "applied", "existing-artifacts", 0)
    conn.close()


def test_publish_cleanup_failure_reports_committed_warning(tmp_path: Path):
    staged = tmp_path / "staged.txt"
    destination = tmp_path / "destination.txt"
    staged.write_text("new", encoding="utf-8")
    destination.write_text("old", encoding="utf-8")
    recovery = tmp_path / "recovery"

    def fail_recovery_cleanup(path: Path, *, ignore_errors: bool = False):
        if path == recovery:
            raise OSError("cleanup unavailable")
        return shutil.rmtree(path, ignore_errors=ignore_errors)

    with patch("job_applier.sync.shutil.rmtree", side_effect=fail_recovery_cleanup):
        warning = _publish_transaction([(staged, destination)], recovery)

    assert warning is not None
    assert "cleanup failed" in warning
    assert destination.read_text(encoding="utf-8") == "new"
    assert recovery.exists()
