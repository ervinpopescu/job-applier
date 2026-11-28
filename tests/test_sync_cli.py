from pathlib import Path

from job_applier.cli import sync_cli


def test_import_committed_warning_is_success_with_stderr_warning(
    tmp_path: Path, monkeypatch, capsys
):
    bundle = tmp_path / "bundle.zip"
    bundle.write_bytes(b"bundle")
    monkeypatch.setattr(
        sync_cli,
        "import_bundle",
        lambda zip_path, overwrite_profile: {
            "status": "committed_with_warning",
            "warning": "recovery cleanup unavailable",
            "merged_db_records": 2,
        },
    )
    monkeypatch.setattr(
        "sys.argv",
        ["sync_cli", "import", "--input", str(bundle)],
    )

    sync_cli.main()

    captured = capsys.readouterr()
    assert "Import complete" in captured.out
    assert "committed with warning" in captured.err
    assert "recovery cleanup unavailable" in captured.err
