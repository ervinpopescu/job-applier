from __future__ import annotations

import errno
import hashlib
import json
import os
import platform
import shutil
import sqlite3
import tempfile
import uuid
import zipfile
from datetime import datetime
from pathlib import Path
from typing import Any

from job_applier.db import (
    CURRENT_SCHEMA_VERSION,
    backup_db,
    get_connection,
    get_db_path,
    get_schema_version,
    exclusive_db_operation,
    init_db,
    StorageCoordinationError,
)
from job_applier.utils import get_project_root
from job_applier.automation.queue import get_runtime_control, set_runtime_pause
from job_applier.db import normalize_job_url


class ImportRecoveryError(RuntimeError):
    """Raised when an import fails and its original state cannot be restored."""


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _safe_target(project_root: Path, member_name: str) -> Path:
    if member_name.startswith(("/", "\\")) or "\\" in member_name:
        raise ValueError(f"Unsafe archive member path: {member_name}")
    safe_name = member_name[:-1] if member_name.endswith("/") else member_name
    components = safe_name.split("/")
    if any(component in {"", ".", ".."} for component in components):
        raise ValueError(f"Unsafe archive member path: {member_name}")

    target = (project_root / Path(*components)).resolve()
    root = project_root.resolve()
    if root != target and root not in target.parents:
        raise ValueError(f"Unsafe archive member path: {member_name}")
    if member_name.startswith("output/"):
        output_roots = (
            (root / "output" / "applications").resolve(),
            (root / "output" / "applied").resolve(),
        )
        if not any(
            target == output_root or output_root in target.parents
            for output_root in output_roots
        ):
            raise ValueError(f"Unsafe archive member path: {member_name}")
    return target


def _recovery_root(project_root: Path) -> Path:
    return project_root / f".job_applier-recovery-{uuid.uuid4().hex}"


def _atomic_replace(src: Path, dst: Path) -> None:
    """Replace dst atomically, staging onto dst's filesystem on EXDEV."""
    dst.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.replace(src, dst)
    except OSError as exc:
        if exc.errno != errno.EXDEV:
            raise
        local_tmp = dst.parent / f".stage_{dst.name}_{uuid.uuid4().hex}"
        try:
            shutil.copy2(src, local_tmp)
            os.replace(local_tmp, dst)
        finally:
            local_tmp.unlink(missing_ok=True)


def _publish_transaction(
    staged_files: list[tuple[Path, Path]],
    recovery_root: Path,
) -> str | None:
    """Publish files atomically; cleanup after commit is only a warning."""
    recovery_root.mkdir(parents=True, exist_ok=False)
    backups: list[tuple[Path, Path | None]] = []
    sidecar_backups: list[tuple[Path, Path | None]] = []
    try:
        for index, (_, destination) in enumerate(staged_files):
            backup: Path | None = None
            if destination.exists():
                backup = recovery_root / f"{index}.bak"
                backup.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(destination, backup)
            backups.append((destination, backup))
            # The first published file is the SQLite database; its filename may be arbitrary.
            if index == 0:
                for suffix in ("-wal", "-shm"):
                    sidecar = Path(f"{destination}{suffix}")
                    sidecar_backup = None
                    if sidecar.exists():
                        sidecar_backup = recovery_root / f"{index}{suffix}.bak"
                        shutil.copy2(sidecar, sidecar_backup)
                    sidecar_backups.append((sidecar, sidecar_backup))

        for staged, destination in staged_files:
            _atomic_replace(staged, destination)
        for sidecar, _ in sidecar_backups:
            sidecar.unlink(missing_ok=True)
        # Commit point: every destination and its obsolete WAL sidecars are live.
    except Exception as publish_error:
        rollback_errors: list[Exception] = []
        for destination, backup in reversed(backups):
            try:
                if backup is not None and backup.exists():
                    _atomic_replace(backup, destination)
                elif backup is None:
                    destination.unlink(missing_ok=True)
            except Exception as rollback_error:  # preserve every failure for diagnosis
                rollback_errors.append(rollback_error)
        for sidecar, backup in reversed(sidecar_backups):
            try:
                if backup is not None and backup.exists():
                    _atomic_replace(backup, sidecar)
                elif backup is None:
                    sidecar.unlink(missing_ok=True)
            except Exception as rollback_error:
                rollback_errors.append(rollback_error)
        if rollback_errors:
            raise ImportRecoveryError(
                "CRITICAL: import publication failed and rollback failed; "
                f"recovery material retained at {recovery_root}"
            ) from publish_error
        try:
            shutil.rmtree(recovery_root, ignore_errors=False)
        except OSError:
            pass
        raise
    else:
        try:
            shutil.rmtree(recovery_root, ignore_errors=False)
        except OSError as cleanup_error:
            return f"Import committed, but recovery cleanup failed: {cleanup_error}; recovery material retained at {recovery_root}"
        return None


def _validate_database(
    path: Path,
) -> tuple[list[dict[str, Any]], list[tuple[str, str]]]:
    """Validate the imported SQLite schema and all consumed application records."""
    try:
        schema_version = get_schema_version(custom_path=path)
        if schema_version > CURRENT_SCHEMA_VERSION:
            raise ValueError(
                f"Imported database schema {schema_version} is newer than supported "
                f"schema {CURRENT_SCHEMA_VERSION}"
            )
        conn = sqlite3.connect(str(path))
        conn.row_factory = sqlite3.Row
        try:
            integrity = conn.execute("PRAGMA integrity_check;").fetchone()
            if not integrity or integrity[0] != "ok":
                raise ValueError("Imported database failed integrity check")
            tables = {
                row[0]
                for row in conn.execute(
                    "SELECT name FROM sqlite_master WHERE type='table';"
                ).fetchall()
            }
            if "applications" not in tables or "processed_jobs" not in tables:
                raise ValueError("Imported database is missing required tables")
            source_rows = [
                dict(row) for row in conn.execute("SELECT * FROM applications;")
            ]
            source_processed: list[tuple[str, str]] = []
            for row in conn.execute("SELECT * FROM processed_jobs;"):
                keys = row.keys()
                url = row["job_url"] if "job_url" in keys else row["url"]
                app_id = row["app_id"] if "app_id" in keys else ""
                if not isinstance(url, str) or not url.strip():
                    raise ValueError(
                        "Imported processed_jobs contains an invalid job URL"
                    )
                if app_id is not None and not isinstance(app_id, str):
                    raise ValueError(
                        "Imported processed_jobs contains an invalid app ID"
                    )
                source_processed.append((url.strip(), str(app_id or "")))
            for row in source_rows:
                if not isinstance(row.get("id"), str) or not row["id"].strip():
                    raise ValueError("Imported applications contains an invalid ID")
                if not isinstance(row.get("status"), str) or not row["status"].strip():
                    raise ValueError("Imported applications contains an invalid status")
                if not isinstance(row.get("job_url"), str):
                    raise ValueError(
                        "Imported applications contains an invalid job URL"
                    )
            return source_rows, source_processed
        finally:
            conn.close()
    except (sqlite3.DatabaseError, OSError) as exc:
        raise ValueError(f"Imported database is invalid: {exc}") from exc


def _finalize_staged_database(path: Path) -> None:
    conn = sqlite3.connect(str(path))
    try:
        conn.execute("PRAGMA journal_mode=DELETE;")
        conn.commit()
    finally:
        conn.close()
    for sidecar in (Path(f"{path}-wal"), Path(f"{path}-shm")):
        sidecar.unlink(missing_ok=True)


def export_bundle(
    output_path: Path | None = None,
    include_applications: bool = True,
    include_applied: bool = True,
    include_profile: bool = True,
    custom_db_path: Path | None = None,
) -> Path:
    """Export a portable, self-contained and atomically published backup bundle."""
    project_root = get_project_root()
    now_str = datetime.now().strftime("%Y%m%d_%H%M%S")
    unique_suffix = uuid.uuid4().hex[:8]

    if output_path is None:
        export_dir = project_root / "output" / "exports"
        export_dir.mkdir(parents=True, exist_ok=True)
        output_path = export_dir / f"job_applier_backup_{now_str}_{unique_suffix}.zip"
    else:
        output_path = Path(output_path)
        output_path.parent.mkdir(parents=True, exist_ok=True)

    manifest: dict[str, Any] = {
        "version": "1.0.0",
        "exported_at": datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "machine": platform.node(),
        "os": platform.system(),
        "files_count": 0,
        "applications_count": 0,
        "applied_count": 0,
        "include_profile": include_profile,
    }
    files_to_pack: list[tuple[Path, str]] = []

    with tempfile.TemporaryDirectory(prefix="job_applier_export_") as tmp_dir_str:
        tmp_dir = Path(tmp_dir_str)
        db_file = get_db_path(custom_db_path)
        tmp_backup_file = tmp_dir / "job_applier.db"
        if db_file.exists():
            backup_db(tmp_backup_file, custom_path=db_file)
        else:
            # Keep every exported bundle importable without creating a live DB as a side effect.
            init_db(custom_path=tmp_backup_file)
        manifest["db_sha256"] = _sha256(tmp_backup_file)
        manifest["schema_version"] = get_schema_version(custom_path=tmp_backup_file)
        files_to_pack.append((tmp_backup_file, "data/job_applier.db"))

        data_files = ["applications_tracker.csv", "processed_jobs.txt"]
        if include_profile:
            data_files.extend(["master_resume.json", "candidate_profile.json"])
        for fname in data_files:
            fpath = project_root / "data" / fname
            if fpath.exists():
                files_to_pack.append((fpath, f"data/{fname}"))

        if include_applications:
            apps_dir = project_root / "output" / "applications"
            if apps_dir.exists():
                app_folders = [d for d in apps_dir.iterdir() if d.is_dir()]
                manifest["applications_count"] = len(app_folders)
                for directory in app_folders:
                    for file in directory.iterdir():
                        if file.is_file():
                            files_to_pack.append(
                                (
                                    file,
                                    f"output/applications/{directory.name}/{file.name}",
                                )
                            )

        if include_applied:
            applied_dir = project_root / "output" / "applied"
            if applied_dir.exists():
                applied_folders = [d for d in applied_dir.iterdir() if d.is_dir()]
                manifest["applied_count"] = len(applied_folders)
                for directory in applied_folders:
                    for file in directory.iterdir():
                        if file.is_file():
                            files_to_pack.append(
                                (file, f"output/applied/{directory.name}/{file.name}")
                            )

        manifest["files_count"] = len(files_to_pack)
        tmp_zip_path = output_path.with_name(f".tmp_{output_path.name}_{unique_suffix}")
        try:
            with zipfile.ZipFile(str(tmp_zip_path), "w", zipfile.ZIP_DEFLATED) as zf:
                zf.writestr("manifest.json", json.dumps(manifest, indent=2))
                for src_file, arc_name in files_to_pack:
                    zf.write(str(src_file), arcname=arc_name)
            os.replace(tmp_zip_path, output_path)
        except Exception:
            if tmp_zip_path.exists():
                tmp_zip_path.unlink(missing_ok=True)
            raise

    print(
        f"📦 Successfully created portable export bundle ({len(files_to_pack)} files): {output_path}"
    )
    return output_path


def _import_bundle_locked(
    zip_path: Path,
    overwrite_profile: bool = False,
    custom_db_path: Path | None = None,
) -> dict[str, Any]:
    """Validate, stage, and publish a bundle as one all-or-nothing operation."""
    if not zip_path.exists():
        raise FileNotFoundError(f"Export bundle not found at {zip_path}")

    project_root = get_project_root()
    report: dict[str, Any] = {
        "status": "success",
        "imported_applications": 0,
        "imported_applied": 0,
        "merged_db_records": 0,
        "manifest": {},
    }

    try:
        with zipfile.ZipFile(str(zip_path), "r") as zf:
            infos = zf.infolist()
            names = [info.filename for info in infos]
            if len(names) != len(set(names)):
                raise ValueError("Bundle contains duplicate archive members")
            info_by_name = {info.filename: info for info in infos}
            if "data/job_applier.db" not in info_by_name:
                raise ValueError("Bundle database member is missing")
            if "manifest.json" in info_by_name:
                manifest = json.loads(zf.read("manifest.json").decode("utf-8"))
                if not isinstance(manifest, dict):
                    raise ValueError("Bundle manifest must be an object")
                report["manifest"] = manifest

            allowed_exact = {
                "data/applications_tracker.csv",
                "data/candidate_profile.json",
                "data/master_resume.json",
                "data/processed_jobs.txt",
                "data/job_applier.db",
            }
            staging = Path(tempfile.mkdtemp(prefix="job_applier_import_"))
            try:
                staged_members: dict[str, Path] = {}
                for info in infos:
                    name = info.filename
                    if name == "manifest.json":
                        continue
                    if not (
                        name in allowed_exact
                        or name.startswith("output/applications/")
                        or name.startswith("output/applied/")
                    ):
                        raise ValueError(f"Unexpected archive member: {name}")
                    _safe_target(project_root, name)
                    if info.is_dir():
                        continue
                    staged = staging / Path(*name.split("/"))
                    staged.parent.mkdir(parents=True, exist_ok=True)
                    # Reading every member before publication catches late CRC/I/O failures.
                    with zf.open(info) as source, staged.open("wb") as destination:
                        shutil.copyfileobj(source, destination)
                    staged_members[name] = staged

                staged_db = staged_members["data/job_applier.db"]
                expected_hash = report["manifest"].get("db_sha256")
                if expected_hash and not hmac_compare(
                    _sha256(staged_db), str(expected_hash)
                ):
                    raise ValueError(
                        "Bundle database checksum does not match its manifest"
                    )
                manifest_schema = report["manifest"].get("schema_version")
                if manifest_schema is not None:
                    try:
                        manifest_schema = int(manifest_schema)
                    except (TypeError, ValueError) as exc:
                        raise ValueError("Bundle schema version is invalid") from exc
                    if manifest_schema > CURRENT_SCHEMA_VERSION:
                        raise ValueError(
                            f"Imported database schema {manifest_schema} is newer than supported schema {CURRENT_SCHEMA_VERSION}"
                        )
                source_rows, source_processed = _validate_database(staged_db)
                if (
                    manifest_schema is not None
                    and manifest_schema != get_schema_version(custom_path=staged_db)
                ):
                    raise ValueError(
                        "Bundle manifest schema does not match database schema"
                    )
                incoming_urls = (
                    {
                        line.strip()
                        for line in staged_members.get(
                            "data/processed_jobs.txt", Path("/dev/null")
                        )
                        .read_text(encoding="utf-8")
                        .splitlines()
                        if line.strip()
                    }
                    if "data/processed_jobs.txt" in staged_members
                    else set()
                )
                for name in ("data/candidate_profile.json", "data/master_resume.json"):
                    if name in staged_members:
                        json.loads(staged_members[name].read_text(encoding="utf-8"))

                live_db_file = get_db_path(custom_db_path)
                staged_live_db = staging / "target.db"
                if live_db_file.exists():
                    backup_db(staged_live_db, custom_path=live_db_file)
                init_db(custom_path=staged_live_db)
                live_conn = get_connection(custom_path=staged_live_db)
                try:
                    live_conn.execute("BEGIN")
                    existing_statuses = {
                        row["id"]: row["status"]
                        for row in live_conn.execute(
                            "SELECT id, status FROM applications;"
                        ).fetchall()
                    }
                    existing_url_ids = {
                        normalize_job_url(row["job_url"]): row["id"]
                        for row in live_conn.execute(
                            "SELECT id, job_url FROM applications WHERE job_url != '';"
                        ).fetchall()
                        if normalize_job_url(row["job_url"])
                    }
                    existing_processed_urls = {
                        normalize_job_url(row["job_url"]): row["app_id"] or ""
                        for row in live_conn.execute(
                            "SELECT job_url, app_id FROM processed_jobs;"
                        ).fetchall()
                        if normalize_job_url(row["job_url"])
                    }
                    protected_statuses = {
                        app_id: status
                        for app_id, status in existing_statuses.items()
                        if status in ("applied", "ambiguous")
                    }
                    now = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
                    for app in source_rows:
                        incoming_id = app["id"].strip()
                        canonical_url = normalize_job_url(str(app.get("job_url") or ""))
                        app_id = existing_url_ids.get(canonical_url, incoming_id)
                        imported_status = app["status"].strip()
                        local_status = existing_statuses.get(app_id)
                        target_status = (
                            local_status
                            if local_status in ("applied", "ambiguous")
                            and imported_status != "applied"
                            else imported_status
                        )
                        live_conn.execute(
                            """
                            INSERT INTO applications (
                                id, company, title, job_url, platform, status, submission_type,
                                folder_name, cv_filename, has_cover_letter, proof_screenshot, notes,
                                has_artifacts, created_at, updated_at
                            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                            ON CONFLICT(id) DO UPDATE SET
                                company = CASE WHEN excluded.company != '' THEN excluded.company ELSE applications.company END,
                                title = CASE WHEN excluded.title != '' THEN excluded.title ELSE applications.title END,
                                job_url = CASE WHEN applications.job_url != '' THEN applications.job_url ELSE excluded.job_url END,
                                platform = CASE WHEN excluded.platform != 'Generic' THEN excluded.platform ELSE applications.platform END,
                                status = excluded.status,
                                submission_type = CASE WHEN applications.submission_type != '' THEN applications.submission_type ELSE excluded.submission_type END,
                                folder_name = CASE WHEN applications.folder_name != '' THEN applications.folder_name ELSE excluded.folder_name END,
                                cv_filename = CASE WHEN applications.cv_filename != '' THEN applications.cv_filename ELSE excluded.cv_filename END,
                                has_cover_letter = MAX(applications.has_cover_letter, excluded.has_cover_letter),
                                proof_screenshot = CASE WHEN applications.proof_screenshot != '' THEN applications.proof_screenshot ELSE excluded.proof_screenshot END,
                                notes = CASE WHEN excluded.notes != '' THEN excluded.notes ELSE applications.notes END,
                                has_artifacts = CASE WHEN applications.has_artifacts = 0 THEN 0 ELSE excluded.has_artifacts END,
                                updated_at = excluded.updated_at;
                            """,
                            (
                                app_id,
                                str(app.get("company") or "").strip(),
                                str(app.get("title") or "").strip(),
                                str(app.get("job_url") or "").strip(),
                                str(app.get("platform") or "Generic").strip(),
                                target_status,
                                str(app.get("submission_type") or "manual").strip(),
                                str(app.get("folder_name") or app_id),
                                str(app.get("cv_filename") or "").strip(),
                                1 if app.get("has_cover_letter") else 0,
                                str(app.get("proof_screenshot") or "").strip(),
                                str(app.get("notes") or "").strip(),
                                1 if app.get("has_artifacts", True) else 0,
                                now,
                                now,
                            ),
                        )
                        if canonical_url:
                            existing_url_ids.setdefault(canonical_url, app_id)
                        if (
                            app.get("job_url")
                            and canonical_url not in existing_processed_urls
                        ):
                            live_conn.execute(
                                "INSERT OR IGNORE INTO processed_jobs (job_url, app_id, processed_at) VALUES (?, ?, ?);",
                                (str(app["job_url"]).strip(), app_id, now),
                            )
                            existing_processed_urls[canonical_url] = app_id
                        report["merged_db_records"] += 1
                    for url, incoming_app_id in source_processed:
                        canonical_url = normalize_job_url(url)
                        if canonical_url in existing_processed_urls:
                            continue
                        resolved_app_id = existing_url_ids.get(
                            canonical_url, incoming_app_id
                        )
                        live_conn.execute(
                            "INSERT OR IGNORE INTO processed_jobs (job_url, app_id, processed_at) VALUES (?, ?, ?);",
                            (url, resolved_app_id, now),
                        )
                        existing_processed_urls[canonical_url] = resolved_app_id
                    for app_id, status in protected_statuses.items():
                        live_conn.execute(
                            "UPDATE applications SET status = ? WHERE id = ?;",
                            (status, app_id),
                        )
                    live_conn.commit()
                except Exception:
                    live_conn.rollback()
                    raise
                finally:
                    live_conn.close()
                _validate_database(staged_live_db)
                _finalize_staged_database(staged_live_db)

                staged_files: list[tuple[Path, Path]] = [(staged_live_db, live_db_file)]
                for name, staged in staged_members.items():
                    if name == "data/job_applier.db":
                        continue
                    if name in {
                        "data/candidate_profile.json",
                        "data/master_resume.json",
                    }:
                        if (project_root / name).exists() and not overwrite_profile:
                            continue
                        staged_files.append((staged, project_root / name))
                    elif name == "data/processed_jobs.txt":
                        local_file = project_root / name
                        local_urls = (
                            {
                                line.strip()
                                for line in local_file.read_text(
                                    encoding="utf-8"
                                ).splitlines()
                                if line.strip()
                            }
                            if local_file.exists()
                            else set()
                        )
                        merged = "\n".join(sorted(local_urls | incoming_urls)) + "\n"
                        merged_path = staging / "data" / "processed_jobs.merged"
                        merged_path.parent.mkdir(parents=True, exist_ok=True)
                        merged_path.write_text(merged, encoding="utf-8")
                        staged_files.append((merged_path, local_file))
                    else:
                        staged_files.append((staged, _safe_target(project_root, name)))

                recovery_root = _recovery_root(project_root)
                cleanup_warning = _publish_transaction(staged_files, recovery_root)
                if cleanup_warning:
                    report["status"] = "committed_with_warning"
                    report["warning"] = cleanup_warning
                report["imported_applications"] = sum(
                    1
                    for _, destination in staged_files
                    if str(destination).startswith(
                        str(project_root / "output" / "applications")
                    )
                )
                report["imported_applied"] = sum(
                    1
                    for _, destination in staged_files
                    if str(destination).startswith(
                        str(project_root / "output" / "applied")
                    )
                )
            finally:
                shutil.rmtree(staging, ignore_errors=True)
    except Exception as exc:
        report["status"] = "failed"
        report["error"] = f"Database merge from backup bundle failed: {exc}"
        print(f"Notice: {report['error']}")
        return report

    print(
        f"✅ Bundle successfully imported: {report['imported_applications']} applications, "
        f"{report['imported_applied']} applied, {report['merged_db_records']} DB records."
    )
    return report


def import_bundle(
    zip_path: Path,
    overwrite_profile: bool = False,
    custom_db_path: Path | None = None,
) -> dict[str, Any]:
    """Import a bundle only while all participating DB clients are quiesced."""
    live_db = get_db_path(custom_db_path)
    try:
        with exclusive_db_operation(custom_db_path):
            pause_engaged = False
            try:
                if live_db.exists():
                    control = get_runtime_control(custom_db_path)
                    if not control.get("is_paused", False) and control.get(
                        "browser_active", False
                    ):
                        set_runtime_pause(True, custom_path=custom_db_path)
                        pause_engaged = True
                return _import_bundle_locked(
                    zip_path,
                    overwrite_profile=overwrite_profile,
                    custom_db_path=custom_db_path,
                )
            finally:
                if pause_engaged:
                    set_runtime_pause(False, custom_path=custom_db_path)
    except StorageCoordinationError as exc:
        return {
            "status": "failed",
            "error": f"Database import refused before mutation: {exc}",
        }


def hmac_compare(left: str, right: str) -> bool:
    """Constant-time comparison for archive checksums."""
    import hmac

    return hmac.compare_digest(left, right)
