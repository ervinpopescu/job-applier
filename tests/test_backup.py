# pyright: reportMissingImports=false

from job_applier.ops.backup import AgeEncryptionError
from job_applier.ops.backup import BackupOperationError
from job_applier.ops.backup import _publish_restore_transaction
from job_applier.ops.backup import create_backup
from job_applier.ops.backup import restore_backup
from job_applier.sync import import_bundle
import hashlib
import json
import os

import concurrent.futures
import sqlite3
import zipfile
from pathlib import Path
from unittest.mock import patch

import pytest  # type: ignore[import-not-found]

from job_applier.db import (
    backup_db,
    get_connection,
    init_db,
    reconcile_storage,
    upsert_application,
)
from job_applier.sync import export_bundle


def test_online_backup_db(tmp_path: Path):
    source_db = tmp_path / "live.db"
    init_db(custom_path=source_db)

    # Insert test application
    upsert_application(
        app_id="test-app-1",
        company="Acme Corp",
        title="Software Engineer",
        job_url="https://example.com/jobs/1",
        custom_path=source_db,
    )

    backup_target = tmp_path / "backups" / "snapshot.db"
    result_path = backup_db(target_path=backup_target, custom_path=source_db)

    assert result_path.is_file()
    assert result_path == backup_target

    # Verify backup is a valid SQLite DB with intact data
    conn = sqlite3.connect(str(result_path))
    conn.row_factory = sqlite3.Row
    row = conn.execute(
        "SELECT company, title FROM applications WHERE id = 'test-app-1'"
    ).fetchone()
    conn.close()

    assert row is not None
    assert row["company"] == "Acme Corp"
    assert row["title"] == "Software Engineer"


def test_backup_db_wal_consistency(tmp_path: Path):
    """
    Verifies that backup_db captures uncheckpointed, active WAL transactions cleanly
    so that the destination database file is self-contained without needing the .db-wal file.
    """
    source_db = tmp_path / "wal_live.db"
    init_db(custom_path=source_db)

    # Open persistent WAL connection and perform rapid writes to ensure pages live in WAL
    conn = get_connection(custom_path=source_db)
    with conn:
        for i in range(10):
            conn.execute(
                """
                INSERT INTO applications (
                    id, company, title, job_url, status, folder_name, created_at, updated_at
                ) VALUES (?, ?, ?, ?, 'pending', ?, datetime('now'), datetime('now'));
                """,
                (
                    f"wal-app-{i}",
                    f"Company {i}",
                    f"Title {i}",
                    f"https://example.com/{i}",
                    f"wal-app-{i}",
                ),
            )

    # Ensure WAL file actually exists and contains pages
    wal_file = Path(f"{source_db}-wal")
    assert wal_file.exists()
    assert wal_file.stat().st_size > 0

    # Take online backup
    target_backup = tmp_path / "wal_snapshot.db"
    backup_db(target_path=target_backup, custom_path=source_db)
    conn.close()

    # Read target_backup directly without any companion -wal file
    assert not Path(f"{target_backup}-wal").exists()
    bconn = sqlite3.connect(str(target_backup))
    bconn.row_factory = sqlite3.Row
    count = bconn.execute(
        "SELECT COUNT(*) FROM applications WHERE id LIKE 'wal-app-%';"
    ).fetchone()[0]
    bconn.close()

    assert count == 10


def test_export_bundle_db_contents_and_wal(tmp_path: Path):
    """
    Verifies that export_bundle captures WAL data and packs an exact, valid SQLite database
    whose contents can be fully queried from within the unzipped archive.
    """
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)

        # Write records into live WAL database
        for i in range(5):
            upsert_application(
                app_id=f"export-app-{i}",
                company=f"TechCorp {i}",
                title=f"Engineer {i}",
                job_url=f"https://techcorp.example/jobs/{i}",
                custom_path=live_db,
            )

        out_zip = tmp_path / "output" / "exports" / "test_backup_exact.zip"
        res = export_bundle(output_path=out_zip, custom_db_path=live_db)
        assert res.is_file()

        # Extract and verify the exact database contents from the archive
        extract_dir = tmp_path / "extracted"
        extract_dir.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(res, "r") as zf:
            zf.extract("data/job_applier.db", path=extract_dir)

        archived_db = extract_dir / "data" / "job_applier.db"
        assert archived_db.is_file()

        conn = sqlite3.connect(str(archived_db))
        conn.row_factory = sqlite3.Row
        rows = conn.execute(
            "SELECT id, company FROM applications WHERE id LIKE 'export-app-%' ORDER BY id ASC;"
        ).fetchall()
        conn.close()

        assert len(rows) == 5
        assert rows[0]["id"] == "export-app-0"
        assert rows[0]["company"] == "TechCorp 0"


def test_export_bundle_fails_closed_on_backup_error(tmp_path: Path):
    """
    Guarantees fail-closed behavior: If backup_db fails, export_bundle must raise an exception
    and must NOT produce a corrupted or partial output archive.
    """
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)

        out_zip = tmp_path / "output" / "exports" / "should_not_exist.zip"

        with patch(
            "job_applier.sync.backup_db",
            side_effect=sqlite3.OperationalError("Simulated disk error"),
        ):
            with pytest.raises(sqlite3.OperationalError, match="Simulated disk error"):
                export_bundle(output_path=out_zip, custom_db_path=live_db)

        # Output archive must NOT exist
        assert not out_zip.exists()
        # No temp files left in exports dir
        tmp_files = list((tmp_path / "output" / "exports").glob(".tmp_*"))
        assert len(tmp_files) == 0


def test_export_bundle_concurrent_no_collision(tmp_path: Path):
    """
    Verifies that concurrent export_bundle calls do not collide on temp files
    and both produce independent, valid archives.
    """
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)
        upsert_application(
            app_id="concurrent-app",
            company="MultiThread Corp",
            title="Concurreny Engineer",
            job_url="https://concurrent.example/job",
            custom_path=live_db,
        )

        out_zip1 = tmp_path / "output" / "exports" / "concurrent_1.zip"
        out_zip2 = tmp_path / "output" / "exports" / "concurrent_2.zip"

        def do_export(target_path: Path) -> Path:
            return export_bundle(output_path=target_path, custom_db_path=live_db)

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
            fut1 = executor.submit(do_export, out_zip1)
            fut2 = executor.submit(do_export, out_zip2)
            res1 = fut1.result()
            res2 = fut2.result()

        assert res1.is_file() and res2.is_file()
        assert res1 != res2
        assert zipfile.is_zipfile(res1) and zipfile.is_zipfile(res2)

        # Check for any leftover temp files
        leftover = list((tmp_path / "output" / "exports").glob(".tmp_*"))
        assert len(leftover) == 0


def test_export_bundle_respects_include_profile_false(tmp_path: Path):
    """
    Verifies that setting include_profile=False omits candidate_profile.json
    and master_resume.json from the generated bundle.
    """
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)

        (data_dir / "candidate_profile.json").write_text(
            '{"name": "Secret"}', encoding="utf-8"
        )
        (data_dir / "master_resume.json").write_text(
            '{"experience": "Secret"}', encoding="utf-8"
        )
        (data_dir / "applications_tracker.csv").write_text(
            "company,title\nAcme,Dev\n", encoding="utf-8"
        )

        out_zip = tmp_path / "output" / "exports" / "no_profile.zip"
        res = export_bundle(
            output_path=out_zip, include_profile=False, custom_db_path=live_db
        )
        assert res.is_file()

        with zipfile.ZipFile(res, "r") as zf:
            namelist = zf.namelist()
            assert "data/applications_tracker.csv" in namelist
            assert "data/candidate_profile.json" not in namelist
            assert "data/master_resume.json" not in namelist


def test_export_bundle_no_mutation_side_effects(tmp_path: Path):
    """
    Verifies that export_bundle is strictly read-only and does not mutate database records
    or disk applications during export.
    """
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)

        upsert_application(
            app_id="preserve-app",
            company="Immutability Corp",
            title="Guardian",
            job_url="https://immutable.example/job",
            status="applied",
            notes="Should never change",
            custom_path=live_db,
        )

        # Record mtime and row content
        conn = sqlite3.connect(str(live_db))
        conn.row_factory = sqlite3.Row
        before_row = dict(
            conn.execute(
                "SELECT * FROM applications WHERE id = 'preserve-app';"
            ).fetchone()
        )
        conn.close()

        out_zip = tmp_path / "output" / "exports" / "read_only_export.zip"
        export_bundle(output_path=out_zip, custom_db_path=live_db)

        conn = sqlite3.connect(str(live_db))
        conn.row_factory = sqlite3.Row
        after_row = dict(
            conn.execute(
                "SELECT * FROM applications WHERE id = 'preserve-app';"
            ).fetchone()
        )
        conn.close()

        assert before_row == after_row


def test_create_backup_pii_omission_and_encryption_requirement(
    tmp_path: Path,
):
    """Verifies that candidate_profile.json is omitted when include_profile=False, and service mode requires encryption."""
    data_dir = tmp_path / "data"
    data_dir.mkdir(parents=True, exist_ok=True)
    (data_dir / "candidate_profile.json").write_text(json.dumps({"name": "Secret PII"}))
    (data_dir / "applications_tracker.csv").write_text("id,company,status\n")

    db_file = data_dir / "job_applier.db"
    init_db(db_file)

    # 1. include_profile=False omits candidate_profile.json
    with patch("job_applier.ops.backup.get_project_root", return_value=tmp_path):
        out_zip = create_backup(
            output_dir=tmp_path / "backups",
            include_profile=False,
            quiesce_worker=False,
            custom_db_path=db_file,
            allow_unencrypted=True,
        )
        assert out_zip.exists()
        import zipfile

        with zipfile.ZipFile(out_zip, "r") as zf:
            namelist = zf.namelist()
            assert "data/applications_tracker.csv" in namelist
            assert "data/candidate_profile.json" not in namelist

    # 2. Production service mode requires Age encryption unless allow_unencrypted=True
    with (
        patch("job_applier.ops.backup.get_project_root", return_value=tmp_path),
        patch.dict(os.environ, {"JOB_APPLIER_RUNTIME_MODE": "service"}),
        pytest.raises(AgeEncryptionError),
    ):
        create_backup(
            output_dir=tmp_path / "backups",
            quiesce_worker=False,
            custom_db_path=db_file,
            allow_unencrypted=False,
        )


def test_sync_import_no_limit_and_processed_jobs_merge(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)

        # Create export zip with 1050 applications and processed_jobs.txt
        zip_path = tmp_path / "test_large_bundle.zip"
        source_db_path = tmp_path / "source_temp.db"
        init_db(custom_path=source_db_path)

        for i in range(1050):
            upsert_application(
                app_id=f"app_{i:04d}",
                company=f"Company {i}",
                title=f"Engineer {i}",
                job_url=f"https://example.com/job/{i}",
                status="pending",
                custom_path=source_db_path,
            )

        with zipfile.ZipFile(zip_path, "w") as zf:
            zf.write(source_db_path, arcname="data/job_applier.db")
            zf.writestr(
                "data/processed_jobs.txt",
                "https://example.com/job/1\nhttps://example.com/job/2\n",
            )
            zf.writestr(
                "manifest.json",
                json.dumps({"version": "1.0.0", "applications_count": 1050}),
            )

        report = import_bundle(zip_path, custom_db_path=live_db)
        assert report["merged_db_records"] == 1050

        # Verify all 1050 records are present in live DB
        conn = sqlite3.connect(str(live_db))
        total_count = conn.execute("SELECT count(*) FROM applications;").fetchone()[0]
        conn.close()
        assert total_count == 1050

        # Verify processed_jobs.txt merged
        pj_file = tmp_path / "data" / "processed_jobs.txt"
        assert pj_file.exists()
        assert "https://example.com/job/1" in pj_file.read_text()


def test_sync_import_conservative_status_merge(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)

        # Local state: app-1 is applied, app-2 is ambiguous
        upsert_application(
            app_id="app-1",
            company="Acme",
            title="Dev",
            job_url="https://example.com/1",
            status="applied",
            custom_path=live_db,
        )
        upsert_application(
            app_id="app-2",
            company="Beta",
            title="Dev",
            job_url="https://example.com/2",
            status="ambiguous",
            custom_path=live_db,
        )

        # Incoming zip has both as 'pending' (older export)
        source_db_path = tmp_path / "source_db.db"
        init_db(custom_path=source_db_path)
        upsert_application(
            app_id="app-1",
            company="Acme",
            title="Dev",
            job_url="https://example.com/1",
            status="pending",
            custom_path=source_db_path,
        )
        upsert_application(
            app_id="app-2",
            company="Beta",
            title="Dev",
            job_url="https://example.com/2",
            status="pending",
            custom_path=source_db_path,
        )

        zip_path = tmp_path / "older_bundle.zip"
        with zipfile.ZipFile(zip_path, "w") as zf:
            zf.write(source_db_path, arcname="data/job_applier.db")

        import_bundle(zip_path, custom_db_path=live_db)

        # Verify statuses were NOT downgraded to pending
        conn = sqlite3.connect(str(live_db))
        conn.row_factory = sqlite3.Row
        r1 = conn.execute(
            "SELECT status FROM applications WHERE id = 'app-1';"
        ).fetchone()
        r2 = conn.execute(
            "SELECT status FROM applications WHERE id = 'app-2';"
        ).fetchone()
        conn.close()

        assert r1["status"] == "applied"
        assert r2["status"] == "ambiguous"


def test_sync_import_uses_configured_db_and_preserves_artifact_state(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        source_db = tmp_path / "source.db"
        init_db(custom_path=source_db)
        upsert_application(
            app_id="artifact-app",
            company="Acme",
            title="Engineer",
            job_url="https://example.com/artifact",
            has_artifacts=False,
            custom_path=source_db,
        )

        bundle = tmp_path / "bundle.zip"
        with zipfile.ZipFile(bundle, "w") as zf:
            zf.write(source_db, arcname="data/job_applier.db")

        configured_db = tmp_path / "configured" / "job_applier.db"
        monkeypatch.setenv("JOB_APPLIER_DB_PATH", str(configured_db))
        report = import_bundle(bundle)

        assert report["status"] == "success"
        conn = sqlite3.connect(str(configured_db))
        row = conn.execute(
            "SELECT has_artifacts FROM applications WHERE id = 'artifact-app';"
        ).fetchone()
        conn.close()
        assert row[0] == 0
        assert not (tmp_path / "data" / "job_applier.db").exists()


def test_sync_import_accepts_output_directory_entry(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        live_db = tmp_path / "data" / "job_applier.db"
        live_db.parent.mkdir(parents=True)
        init_db(custom_path=live_db)
        source_db = tmp_path / "source.db"
        init_db(custom_path=source_db)
        bundle = tmp_path / "directory-entry.zip"
        with zipfile.ZipFile(bundle, "w") as zf:
            zf.write(source_db, arcname="data/job_applier.db")
            zf.writestr("output/applications/Acme_1/", b"")

        report = import_bundle(bundle, custom_db_path=live_db)

        assert report["status"] == "success"


def test_sync_import_reports_malformed_database_failure(tmp_path: Path):
    bundle = tmp_path / "malformed_bundle.zip"
    with zipfile.ZipFile(bundle, "w") as zf:
        zf.writestr("data/job_applier.db", b"not a sqlite database")

    report = import_bundle(bundle)

    assert report["status"] == "failed"
    assert "Database merge from backup bundle failed" in report["error"]


def test_sync_import_rejects_output_path_traversal(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        live_db = tmp_path / "data" / "job_applier.db"
        live_db.parent.mkdir(parents=True)
        init_db(custom_path=live_db)
        upsert_application(
            app_id="protected",
            company="Protected",
            title="Engineer",
            job_url="https://example.com/protected",
            custom_path=live_db,
        )

        source_db = tmp_path / "source.db"
        init_db(custom_path=source_db)
        bundle = tmp_path / "malicious-import.zip"
        with zipfile.ZipFile(bundle, "w") as zf:
            zf.write(source_db, arcname="data/job_applier.db")
            zf.writestr(
                "output/applications/../../data/",
                b"must not escape the output directory",
            )

        report = import_bundle(bundle, custom_db_path=live_db)

        assert report["status"] == "failed"
        assert "Unsafe archive member path" in report["error"]
        conn = sqlite3.connect(live_db)
        assert conn.execute("SELECT id FROM applications").fetchall() == [
            ("protected",)
        ]
        conn.close()


def test_sync_import_failure_rolls_back_database_and_files(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        live_db = data_dir / "job_applier.db"
        init_db(custom_path=live_db)
        upsert_application(
            app_id="existing",
            company="Existing",
            title="Engineer",
            job_url="https://example.com/existing",
            custom_path=live_db,
        )
        source_db = tmp_path / "source.db"
        init_db(custom_path=source_db)
        upsert_application(
            app_id="incoming",
            company="Incoming",
            title="Engineer",
            job_url="https://example.com/incoming",
            custom_path=source_db,
        )
        bundle = tmp_path / "incoming.zip"
        with zipfile.ZipFile(bundle, "w") as zf:
            zf.write(source_db, arcname="data/job_applier.db")
            zf.writestr(
                "output/applications/incoming/APPLY_HERE.txt",
                "https://example.com/incoming",
            )

        original_db = live_db.read_bytes()
        calls = 0
        real_replace = os.replace

        def fail_second_replace(src, dst):
            nonlocal calls
            calls += 1
            if calls == 1:
                raise OSError("injected import publish failure")
            return real_replace(src, dst)

        with patch("job_applier.sync.os.replace", side_effect=fail_second_replace):
            report = import_bundle(bundle, custom_db_path=live_db)

        assert report["status"] == "failed"
        assert live_db.read_bytes() == original_db
        assert not (
            tmp_path / "output" / "applications" / "incoming" / "APPLY_HERE.txt"
        ).exists()
        conn = sqlite3.connect(live_db)
        assert conn.execute("SELECT id FROM applications;").fetchall() == [
            ("existing",)
        ]
        conn.close()


def test_reconcile_storage_preserves_csv_only_artifact_state(tmp_path: Path):
    with patch("job_applier.db.get_project_root", return_value=tmp_path):
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True)
        db_file = data_dir / "job_applier.db"
        init_db(custom_path=db_file)
        upsert_application(
            app_id="Acme_Engineer",
            company="Acme",
            title="Engineer",
            job_url="https://example.com/job",
            status="rejected",
            has_artifacts=False,
            custom_path=db_file,
        )
        (data_dir / "applications_tracker.csv").write_text(
            "company,title,job_url,status\n"
            "Acme,Engineer,https://example.com/job,pending\n",
            encoding="utf-8",
        )

        reconcile_storage(custom_path=db_file)

        conn = sqlite3.connect(str(db_file))
        row = conn.execute(
            "SELECT status, has_artifacts FROM applications WHERE id = 'Acme_Engineer';"
        ).fetchone()
        conn.close()
        assert row[0] == "rejected"
        assert row[1] == 0


@pytest.mark.parametrize("db_name", ["target.db", "target.sqlite", "target-custom"])
def test_restore_clears_stale_sidecars_for_any_database_name(
    tmp_path: Path, db_name: str
):
    source_root = tmp_path / "source"
    source_db = source_root / "data" / "source-custom"
    source_db.parent.mkdir(parents=True)
    init_db(custom_path=source_db)
    (source_root / "data" / "applications_tracker.csv").write_text(
        "source", encoding="utf-8"
    )
    with patch("job_applier.ops.backup.get_project_root", return_value=source_root):
        backup_file = create_backup(
            output_dir=tmp_path / "backups",
            include_profile=False,
            allow_unencrypted=True,
            quiesce_worker=False,
            custom_db_path=source_db,
        )

    target_root = tmp_path / "target"
    target_db = target_root / "data" / db_name
    target_db.parent.mkdir(parents=True)
    init_db(custom_path=target_db)
    for suffix in ("-wal", "-shm"):
        Path(f"{target_db}{suffix}").write_bytes(b"stale")

    report = restore_backup(
        backup_file, target_dir=target_root, custom_db_path=target_db
    )

    assert report["status"] == "success"
    assert not Path(f"{target_db}-wal").exists()
    assert not Path(f"{target_db}-shm").exists()


def test_restore_failure_restores_custom_database_and_sidecars(tmp_path: Path):
    source_db = tmp_path / "source-custom"
    init_db(custom_path=source_db)
    staged_tracker = tmp_path / "staged-tracker.csv"
    staged_tracker.write_text("source", encoding="utf-8")

    target_root = tmp_path / "target"
    target_db = target_root / "target-custom.sqlite"
    target_root.mkdir(parents=True)
    init_db(custom_path=target_db)
    target_tracker = target_root / "tracker.csv"
    target_tracker.write_text("target", encoding="utf-8")
    original_db = target_db.read_bytes()
    original_sidecars = {}
    for suffix in ("-wal", "-shm"):
        sidecar = Path(f"{target_db}{suffix}")
        sidecar.write_bytes(f"old{suffix}".encode())
        original_sidecars[sidecar] = sidecar.read_bytes()

    real_replace = os.replace
    calls = 0

    def fail_second(src, dst):
        nonlocal calls
        calls += 1
        if calls == 2:
            raise OSError("injected restore publication failure")
        return real_replace(src, dst)

    with patch("job_applier.ops.backup.os.replace", side_effect=fail_second):
        with pytest.raises(OSError, match="injected restore publication failure"):
            _publish_restore_transaction(
                [(source_db, target_db), (staged_tracker, target_tracker)],
                target_root / "recovery",
            )

    assert target_db.read_bytes() == original_db
    assert {path: path.read_bytes() for path in original_sidecars} == original_sidecars


def test_restore_requires_database_member_and_checksum_without_mutation(tmp_path: Path):
    archive = tmp_path / "missing-db.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("manifest.json", json.dumps({"schema_version": 7}))
    target = tmp_path / "target"
    target.mkdir()
    with pytest.raises(BackupOperationError, match="database or checksum"):
        restore_backup(archive, target_dir=target, custom_db_path=target / "db.sqlite")
    assert not (target / "db.sqlite").exists()


def test_restore_validates_later_archive_member_before_publish(tmp_path: Path):
    from job_applier.ops.backup import restore_backup

    source_db = tmp_path / "source.db"
    init_db(custom_path=source_db)
    manifest = {
        "schema_version": 7,
        "db_sha256": hashlib.sha256(source_db.read_bytes()).hexdigest(),
    }
    archive = tmp_path / "corrupt-later.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("manifest.json", json.dumps(manifest))
        zf.write(source_db, "data/job_applier.db")
        zf.writestr("output/applications/late/file.txt", "payload")
    target = tmp_path / "target"
    target.mkdir()
    original = target / "output" / "applications" / "late" / "file.txt"
    original.parent.mkdir(parents=True)
    original.write_text("original", encoding="utf-8")
    real_copyfileobj = __import__("shutil").copyfileobj
    reads = 0

    def fail_later(source, destination, length=0):
        nonlocal reads
        reads += 1
        if reads == 2:
            raise OSError("late archive I/O")
        return real_copyfileobj(source, destination, length)

    with patch("job_applier.ops.backup.shutil.copyfileobj", side_effect=fail_later):
        with pytest.raises(OSError, match="late archive I/O"):
            restore_backup(
                archive, target_dir=target, custom_db_path=target / "db.sqlite"
            )
    assert original.read_text(encoding="utf-8") == "original"
    assert not (target / "db.sqlite").exists()


def test_import_target_initialization_failure_preserves_live_state(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        live_db = tmp_path / "data" / "job_applier.db"
        live_db.parent.mkdir()
        init_db(custom_path=live_db)
        upsert_application(
            "existing", "Existing", "Engineer", "https://existing", custom_path=live_db
        )
        source_db = tmp_path / "source.db"
        init_db(custom_path=source_db)
        upsert_application(
            "incoming",
            "Incoming",
            "Engineer",
            "https://incoming",
            custom_path=source_db,
        )
        archive = tmp_path / "import.zip"
        with zipfile.ZipFile(archive, "w") as zf:
            zf.write(source_db, "data/job_applier.db")
        original = live_db.read_bytes()
        with patch(
            "job_applier.sync.init_db", side_effect=OSError("target init failed")
        ):
            report = import_bundle(archive, custom_db_path=live_db)
        assert report["status"] == "failed"
        assert "target init failed" in report["error"]
        assert live_db.read_bytes() == original


def test_import_rollback_failure_retains_recovery_material(tmp_path: Path):
    with patch("job_applier.sync.get_project_root", return_value=tmp_path):
        live_db = tmp_path / "data" / "job_applier.db"
        live_db.parent.mkdir()
        init_db(custom_path=live_db)
        source_db = tmp_path / "source.db"
        init_db(custom_path=source_db)
        upsert_application(
            "incoming",
            "Incoming",
            "Engineer",
            "https://incoming",
            custom_path=source_db,
        )
        archive = tmp_path / "import.zip"
        with zipfile.ZipFile(archive, "w") as zf:
            zf.write(source_db, "data/job_applier.db")
            zf.writestr("output/applications/incoming/file.txt", "payload")
        real_replace = os.replace
        calls = 0

        def fail_publish_and_rollback(src, dst):
            nonlocal calls
            calls += 1
            if calls >= 2:
                raise OSError("rollback unavailable")
            return real_replace(src, dst)

        with patch(
            "job_applier.sync.os.replace", side_effect=fail_publish_and_rollback
        ):
            report = import_bundle(archive, custom_db_path=live_db)
        assert report["status"] == "failed"
        assert "CRITICAL" in report["error"]
        assert "recovery material retained" in report["error"]
        assert list(tmp_path.glob(".job_applier-recovery-*"))


def test_backup_omits_pii_when_include_profile_false(tmp_path: Path):
    data_dir = tmp_path / "data"
    data_dir.mkdir(parents=True, exist_ok=True)
    init_db(data_dir / "job_applier.db")

    # Create dummy candidate profile and CV PDF
    (data_dir / "candidate_profile.json").write_text('{"name": "Secret Person"}')

    app_dir = tmp_path / "output" / "applications" / "app_secret"
    app_dir.mkdir(parents=True, exist_ok=True)
    (app_dir / "CV_Secret.pdf").write_bytes(b"%PDF-1.4 dummy pdf content")
    (app_dir / "cover_letter.txt").write_text("Dear Hiring Manager, secret")
    (app_dir / "APPLY_HERE.txt").write_text("https://example.com/apply")

    backup_dir = tmp_path / "output" / "backups"
    with patch("job_applier.ops.backup.get_project_root", return_value=tmp_path):
        backup_zip = create_backup(
            output_dir=backup_dir,
            include_profile=False,
            allow_unencrypted=True,
            quiesce_worker=False,
        )

    # Inspect zip contents
    with zipfile.ZipFile(backup_zip, "r") as zf:
        names = zf.namelist()
        assert not any(n.endswith(".pdf") for n in names)
        assert not any("cover_letter" in n for n in names)
        assert not any("candidate_profile.json" in n for n in names)
        assert any("APPLY_HERE.txt" in n for n in names)
