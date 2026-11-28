from concurrent.futures import ThreadPoolExecutor

from job_applier.db import get_connection  # type: ignore[import-not-found]
from job_applier.tracker import (  # type: ignore[import-not-found]
    export_tracker_csv,
    get_tracker_stats,
    record_application,
    remove_from_tracker,
    update_status,
)


def test_tracker_record_and_stats(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"

    # 1. Record an initial application
    df = record_application(
        company="Adobe",
        title="Senior Software Engineer",
        job_url="https://adobe.wd5.myworkdayjobs.com/job/123",
        status="applied",
        platform="Workday",
        submission_type="assisted_browser",
        custom_path=tracker_csv,
    )

    assert len(df) == 1
    assert df.iloc[0]["company"] == "Adobe"
    assert df.iloc[0]["platform"] == "Workday"
    assert df.iloc[0]["status"] == "applied"

    # 2. Record another application
    record_application(
        company="Google",
        title="Cloud Architect",
        job_url="https://careers.google.com/jobs/456",
        status="auto_filled",
        platform="Generic",
        submission_type="pipeline_generated",
        custom_path=tracker_csv,
    )

    stats = get_tracker_stats(tracker_csv)
    assert stats["total_records"] == 2
    assert stats["applied"] == 1
    assert stats["auto_filled"] == 1
    assert stats["platforms"]["Workday"] == 1


def test_tracker_distinct_urls_with_same_role_get_distinct_ids(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"

    record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform-1",
        custom_path=tracker_csv,
    )
    df = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform-2",
        custom_path=tracker_csv,
    )

    assert len(df) == 2
    assert set(df["job_url"]) == {
        "https://jobs.example.test/acme/platform-1",
        "https://jobs.example.test/acme/platform-2",
    }
    assert len(set(df["id"])) == 2


def test_tracker_concurrent_canonical_records_share_one_identity(tmp_path):
    tracker_csv = tmp_path / "concurrent_tracker.csv"
    urls = [
        "https://jobs.example.test/acme/platform-1/?utm_source=mail",
        "https://jobs.example.test/acme/platform-1/",
    ] * 8

    with ThreadPoolExecutor(max_workers=8) as pool:
        list(
            pool.map(
                lambda url: record_application(
                    company="Acme",
                    title="Platform Engineer",
                    job_url=url,
                    custom_path=tracker_csv,
                ),
                urls,
            )
        )

    with get_connection(tracker_csv.with_suffix(".db")) as conn:
        rows = conn.execute("SELECT id, job_url FROM applications;").fetchall()
    assert len(rows) == 1
    assert rows[0]["job_url"] in {
        "https://jobs.example.test/acme/platform-1/?utm_source=mail",
        "https://jobs.example.test/acme/platform-1/",
    }


def test_tracker_concurrent_distinct_urls_same_role_keep_distinct_identities(
    tmp_path,
):
    tracker_csv = tmp_path / "concurrent_distinct.csv"
    urls = [f"https://jobs.example.test/acme/platform-{i}" for i in range(6)]

    with ThreadPoolExecutor(max_workers=6) as pool:
        list(
            pool.map(
                lambda url: record_application(
                    company="Acme",
                    title="Platform Engineer",
                    job_url=url,
                    custom_path=tracker_csv,
                ),
                urls,
            )
        )

    with get_connection(tracker_csv.with_suffix(".db")) as conn:
        rows = conn.execute("SELECT id, job_url FROM applications;").fetchall()
    assert len(rows) == 6
    assert len({row["id"] for row in rows}) == 6
    assert {row["job_url"] for row in rows} == set(urls)


def test_tracker_canonical_url_reuses_identity_and_folder_name(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"
    first = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform-1/?utm_source=mail",
        cv_path=str(tmp_path / "legacy-folder" / "CV_Acme.pdf"),
        custom_path=tracker_csv,
    )
    second = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform-1/",
        status="applied",
        custom_path=tracker_csv,
    )
    assert len(first) == 1
    assert len(second) == 1
    assert second.iloc[0]["id"] == first.iloc[0]["id"]
    assert second.iloc[0]["status"] == "applied"
    assert second.iloc[0]["folder_name"] == "legacy-folder"


def test_tracker_canonical_url_updates_and_removes(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"
    original_url = "https://jobs.example.test/acme/platform-3/?utm_source=mail"

    first = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url=original_url,
        status="auto_filled",
        custom_path=tracker_csv,
    )
    app_id = first.iloc[0]["id"]

    assert (
        update_status(
            job_url="https://jobs.example.test/acme/platform-3/",
            status="applied",
            custom_path=tracker_csv,
        )
        is True
    )
    updated = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform-3",
        custom_path=tracker_csv,
    )
    assert len(updated) == 1
    assert updated.iloc[0]["id"] == app_id
    assert updated.iloc[0]["status"] == "applied"

    removed = remove_from_tracker(
        job_url="https://jobs.example.test/acme/platform-3/?utm_medium=email",
        custom_path=tracker_csv,
    )
    assert len(removed) == 1
    assert removed.iloc[0]["id"] == app_id
    assert removed.iloc[0]["status"] == "pending"


def test_tracker_meaningful_url_parameters_remain_distinct(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"

    first = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform?job=1&utm_source=mail",
        custom_path=tracker_csv,
    )
    second = record_application(
        company="Acme",
        title="Platform Engineer",
        job_url="https://jobs.example.test/acme/platform?job=2&utm_source=mail",
        custom_path=tracker_csv,
    )

    assert len(second) == 2
    assert len(set(second["id"])) == 2
    assert first.iloc[0]["id"] in set(second["id"])
    assert set(second["job_url"]) == {
        "https://jobs.example.test/acme/platform?job=1&utm_source=mail",
        "https://jobs.example.test/acme/platform?job=2&utm_source=mail",
    }


def test_tracker_update_existing_url(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"
    job_url = "https://ro.indeed.com/viewjob?jk=79705f9688a84f47"

    # Record first as auto_filled
    record_application(
        company="Accenture",
        title="Azure Data Engineer",
        job_url=job_url,
        status="auto_filled",
        platform="Indeed",
        custom_path=tracker_csv,
    )

    # Later update to applied
    df = record_application(
        company="Accenture",
        title="Azure Data Engineer",
        job_url=job_url,
        status="applied",
        platform="Indeed",
        notes="Applied via assisted browser",
        custom_path=tracker_csv,
    )

    assert len(df) == 1
    assert df.iloc[0]["status"] == "applied"
    assert df.iloc[0]["notes"] == "Applied via assisted browser"


def test_tracker_export_and_update(tmp_path):
    tracker_csv = tmp_path / "test_tracker.csv"
    job_url = "https://example.com/job-export-test"

    record_application(
        company="Datadog",
        title="Site Reliability Engineer",
        job_url=job_url,
        status="pending",
        custom_path=tracker_csv,
    )

    # Export CSV
    csv_out = export_tracker_csv(custom_path=tracker_csv)
    assert "Datadog" in csv_out
    assert "Site Reliability Engineer" in csv_out

    # Update status via update_status
    updated = update_status(
        job_url=job_url,
        status="applied",
        notes="Updated notes",
        custom_path=tracker_csv,
    )
    assert updated is True

    # Verify updated in export
    csv_updated = export_tracker_csv(custom_path=tracker_csv)
    assert "applied" in csv_updated

    # Remove/reset from tracker
    df_after_remove = remove_from_tracker(job_url=job_url, custom_path=tracker_csv)
    assert df_after_remove.iloc[0]["status"] == "pending"
