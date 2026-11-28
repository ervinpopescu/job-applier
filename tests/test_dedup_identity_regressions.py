from __future__ import annotations

from job_applier.dedup import normalize_job_url


def test_dedup_uses_database_tracking_rules_and_preserves_meaningful_parameters() -> (
    None
):
    assert normalize_job_url("https://example.test/jobs/1/?gclid=abc") == (
        "https://example.test/jobs/1"
    )
    assert normalize_job_url("https://example.test/jobs/1?source=indeed") == (
        "https://example.test/jobs/1"
    )
    assert normalize_job_url("https://example.test/jobs/1?job_id=one") != (
        normalize_job_url("https://example.test/jobs/1?job_id=two")
    )
