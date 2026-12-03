from __future__ import annotations

from pathlib import Path
from types import SimpleNamespace

import pandas as pd

import job_applier.pipeline as pipeline
from job_applier.db import get_connection, init_db, upsert_application


def _run_pipeline_case(
    tmp_path: Path,
    monkeypatch,
    *,
    active: bool | None,
    auto_apply: bool,
    preexisting: bool = False,
) -> list[dict[str, object]]:
    csv_path = tmp_path / "jobs.csv"
    pd.DataFrame(
        [
            {
                "company": "Acme",
                "title": "Platform Engineer",
                "description": "A detailed job description " * 10,
                "job_url": "https://jobs.example.test/acme/platform-1",
                "job_url_direct": "",
                "location": "Bucharest, Romania",
            }
        ]
    ).to_csv(csv_path, index=False)

    candidate = SimpleNamespace(
        target_roles=[],
        target_locations=[],
        city="Bucharest",
        custom_ai_instructions="",
        current_title="Platform Engineer",
    )
    db_path = tmp_path / "pipeline.db"
    monkeypatch.setenv("JOB_APPLIER_DB_PATH", str(db_path))
    if preexisting:
        init_db(db_path)
        upsert_application(
            "existing-canonical-app",
            "Acme",
            "Platform Engineer",
            "https://jobs.example.test/acme/platform-1/?utm_source=mail",
            folder_name="legacy-package",
            custom_path=db_path,
        )
        monkeypatch.setattr(
            pipeline, "get_existing_applications_index", lambda project_root: ({}, {})
        )
    monkeypatch.setattr(pipeline, "get_project_root", lambda: tmp_path)
    monkeypatch.setattr(pipeline, "load_candidate_profile", lambda **_: candidate)
    monkeypatch.setattr(pipeline, "get_platforms_config", lambda: {})
    monkeypatch.setattr(pipeline, "fetch_jobs", lambda **_: str(csv_path))
    monkeypatch.setattr(
        pipeline,
        "resolve_application_url",
        lambda **kwargs: (kwargs["job_url"], "Generic"),
    )
    monkeypatch.setattr(
        pipeline, "is_job_active", lambda _: (active, "activity result")
    )
    monkeypatch.setattr(
        pipeline,
        "tailor_resume",
        lambda **_: ({"basics": {}}, "cover letter"),
    )
    monkeypatch.setattr(
        pipeline,
        "generate_resume",
        lambda _data, output: Path(output).write_bytes(b"%PDF-1.4 test"),
    )
    monkeypatch.setattr(pipeline, "save_autofill_assets", lambda **_: None)
    monkeypatch.setattr(pipeline.time, "sleep", lambda _: None)
    enqueue_calls: list[dict[str, object]] = []
    monkeypatch.setattr(
        pipeline,
        "enqueue_job",
        lambda **kwargs: enqueue_calls.append(kwargs),
    )

    class CompatibleScope:
        def __init__(self, **_: object):
            pass

        def is_compatible(self, _location: str, _description: str) -> tuple[bool, str]:
            return True, "compatible"

    monkeypatch.setattr(pipeline, "RegionScope", CompatibleScope)

    pipeline.run_application_pipeline(
        api_key="test-key",
        search_terms=["Platform Engineer"],
        locations=["Bucharest"],
        auto_apply=auto_apply,
    )
    return enqueue_calls


def test_pipeline_without_auto_apply_records_once_and_does_not_enqueue(
    tmp_path: Path, monkeypatch
):
    enqueue_calls = _run_pipeline_case(
        tmp_path, monkeypatch, active=True, auto_apply=False
    )

    assert enqueue_calls == []
    conn = get_connection()
    try:
        rows = conn.execute("SELECT id, status, job_url FROM applications;").fetchall()
    finally:
        conn.close()
    assert len(rows) == 1
    assert rows[0]["status"] == "auto_filled"
    assert rows[0]["job_url"] == "https://jobs.example.test/acme/platform-1"


def test_pipeline_keeps_unknown_activity_package_but_does_not_enqueue(
    tmp_path: Path, monkeypatch
):
    enqueue_calls = _run_pipeline_case(
        tmp_path, monkeypatch, active=None, auto_apply=True
    )

    assert enqueue_calls == []
    packages = list((tmp_path / "output" / "applications").iterdir())
    assert len(packages) == 1
    assert list(packages[0].glob("CV_*.pdf"))

    conn = get_connection()
    try:
        row = conn.execute("SELECT status FROM applications;").fetchone()
    finally:
        conn.close()
    assert row["status"] == "auto_filled"


def test_pipeline_skips_job_already_present_in_sqlite(tmp_path: Path, monkeypatch):
    enqueue_calls = _run_pipeline_case(
        tmp_path,
        monkeypatch,
        active=True,
        auto_apply=True,
        preexisting=True,
    )

    assert enqueue_calls == []
    with get_connection(tmp_path / "pipeline.db") as conn:
        rows = conn.execute(
            "SELECT id, folder_name, status FROM applications;"
        ).fetchall()
    assert len(rows) == 1
    assert rows[0]["id"] == "existing-canonical-app"
    assert rows[0]["folder_name"] == "legacy-package"
    assert rows[0]["status"] == "pending"


def test_pipeline_enqueues_affirmatively_active_auto_apply_package(
    tmp_path: Path, monkeypatch
):
    enqueue_calls = _run_pipeline_case(
        tmp_path, monkeypatch, active=True, auto_apply=True
    )

    assert len(enqueue_calls) == 1
    assert enqueue_calls[0]["verify_artifacts"] is True


def test_pipeline_id_collision_coherence_between_row_and_real_queue(
    tmp_path: Path, monkeypatch
):
    csv_path = tmp_path / "jobs.csv"
    pd.DataFrame(
        [
            {
                "company": "Acme",
                "title": "Platform Engineer",
                "description": "A detailed job description " * 10,
                "job_url": "https://jobs.example.test/acme/platform-new",
                "job_url_direct": "",
                "location": "Bucharest, Romania",
            }
        ]
    ).to_csv(csv_path, index=False)

    candidate = SimpleNamespace(
        target_roles=[],
        target_locations=[],
        city="Bucharest",
        custom_ai_instructions="",
        current_title="Platform Engineer",
    )
    db_path = tmp_path / "pipeline_real_queue.db"
    monkeypatch.setenv("JOB_APPLIER_DB_PATH", str(db_path))
    init_db(db_path)
    upsert_application(
        "Acme_Platform_Engineer_0",
        "Acme",
        "Platform Engineer",
        "https://jobs.example.test/acme/platform-different",
        folder_name="Acme_Platform_Engineer_0",
        custom_path=db_path,
    )

    monkeypatch.setattr(pipeline, "get_project_root", lambda: tmp_path)
    monkeypatch.setattr("job_applier.utils.get_project_root", lambda: tmp_path)
    monkeypatch.setattr(
        pipeline, "get_existing_applications_index", lambda project_root: ({}, {})
    )
    monkeypatch.setattr(pipeline, "load_candidate_profile", lambda **_: candidate)
    monkeypatch.setattr(pipeline, "get_platforms_config", lambda: {})
    monkeypatch.setattr(pipeline, "fetch_jobs", lambda **_: str(csv_path))
    monkeypatch.setattr(
        pipeline,
        "resolve_application_url",
        lambda **kwargs: (kwargs["job_url"], "Generic"),
    )
    monkeypatch.setattr(pipeline, "is_job_active", lambda _: (True, "active"))
    monkeypatch.setattr(
        pipeline, "tailor_resume", lambda **_: ({"basics": {}}, "cover letter")
    )
    monkeypatch.setattr(
        pipeline,
        "generate_resume",
        lambda _data, output: Path(output).write_bytes(b"%PDF-1.4 test"),
    )
    monkeypatch.setattr(pipeline, "save_autofill_assets", lambda **_: None)
    monkeypatch.setattr(pipeline.time, "sleep", lambda _: None)

    class CompatibleScope:
        def __init__(self, **_: object):
            pass

        def is_compatible(self, _location: str, _description: str) -> tuple[bool, str]:
            return True, "compatible"

    monkeypatch.setattr(pipeline, "RegionScope", CompatibleScope)

    pipeline.run_application_pipeline(
        api_key="test-key",
        search_terms=["Platform Engineer"],
        locations=["Bucharest"],
        auto_apply=True,
    )

    with get_connection(db_path) as conn:
        new_row = conn.execute(
            "SELECT id, folder_name, status FROM applications WHERE job_url = ?;",
            ("https://jobs.example.test/acme/platform-new",),
        ).fetchone()
        queue_rows = conn.execute(
            "SELECT app_id, state FROM automation_jobs;"
        ).fetchall()

    assert new_row is not None
    assert new_row["id"] != "Acme_Platform_Engineer_0"
    assert new_row["id"].startswith("Acme_Platform_Engineer_0_")
    assert new_row["status"] == "auto_filled"
    assert len(queue_rows) == 1
    assert queue_rows[0]["app_id"] == new_row["id"]
    assert queue_rows[0]["state"] == "ready"


def test_pipeline_enforces_max_jobs_cap(tmp_path: Path, monkeypatch):
    csv_path = tmp_path / "jobs_cap.csv"
    pd.DataFrame(
        [
            {
                "company": "Acme",
                "title": f"Role {i}",
                "description": "A detailed job description " * 10,
                "job_url": f"https://jobs.example.test/acme/role-{i}",
                "job_url_direct": "",
                "location": "Bucharest, Romania",
            }
            for i in range(4)
        ]
    ).to_csv(csv_path, index=False)

    candidate = SimpleNamespace(
        target_roles=[],
        target_locations=[],
        city="Bucharest",
        custom_ai_instructions="",
        current_title="Platform Engineer",
    )
    db_path = tmp_path / "pipeline_cap.db"
    monkeypatch.setenv("JOB_APPLIER_DB_PATH", str(db_path))
    monkeypatch.setattr(pipeline, "get_project_root", lambda: tmp_path)
    monkeypatch.setattr("job_applier.utils.get_project_root", lambda: tmp_path)
    monkeypatch.setattr(
        pipeline, "get_existing_applications_index", lambda project_root: ({}, {})
    )
    monkeypatch.setattr(pipeline, "load_candidate_profile", lambda **_: candidate)
    monkeypatch.setattr(pipeline, "get_platforms_config", lambda: {})
    monkeypatch.setattr(pipeline, "fetch_jobs", lambda **_: str(csv_path))
    monkeypatch.setattr(
        pipeline,
        "resolve_application_url",
        lambda **kwargs: (kwargs["job_url"], "Greenhouse"),
    )
    monkeypatch.setattr(pipeline, "is_job_active", lambda _: (True, "active"))
    monkeypatch.setattr(
        pipeline, "tailor_resume", lambda **_: ({"basics": {}}, "cover letter")
    )
    monkeypatch.setattr(
        pipeline,
        "generate_resume",
        lambda _data, output: Path(output).write_bytes(b"%PDF-1.4 test"),
    )
    monkeypatch.setattr(pipeline, "save_autofill_assets", lambda **_: None)
    monkeypatch.setattr(pipeline.time, "sleep", lambda _: None)

    class CompatibleScope:
        def __init__(self, **_: object):
            pass

        def is_compatible(self, _location: str, _description: str) -> tuple[bool, str]:
            return True, "compatible"

    monkeypatch.setattr(pipeline, "RegionScope", CompatibleScope)

    pipeline.run_application_pipeline(
        api_key="test-key",
        search_terms=["Platform Engineer", "Solutions Architect"],
        locations=["Bucharest"],
        auto_apply=True,
        max_jobs=2,
    )

    with get_connection(db_path) as conn:
        app_count = conn.execute("SELECT COUNT(*) FROM applications;").fetchone()[0]
        queue_count = conn.execute("SELECT COUNT(*) FROM automation_jobs;").fetchone()[
            0
        ]

    assert app_count == 2
    assert queue_count == 2
