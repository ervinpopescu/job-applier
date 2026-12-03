from job_applier.automation.adapters import CaptchaDetectedError
from pathlib import Path
from job_applier.automation.question_solver import UnknownQuestionError

from types import SimpleNamespace
from unittest.mock import MagicMock, patch

import pytest
from job_applier.automation.browser_automator import (  # type: ignore[import-not-found]
    BrowserAutomator,
)
from job_applier.automation.candidate_profile import (  # type: ignore[import-not-found]
    CandidateProfile,
)


@pytest.mark.parametrize(
    "click_error",
    ["page destroyed after click dispatch", "Timeout waiting for confirmation"],
)
def test_click_then_throw_is_classified_as_ambiguous(tmp_path, click_error):
    """Any adapter error after the submit boundary must fail closed."""
    automator = BrowserAutomator.__new__(BrowserAutomator)
    automator.page = MagicMock()
    automator.context = MagicMock()
    automator.context.pages = [automator.page]
    automator.page.locator.return_value.count.return_value = 1
    automator.profile = MagicMock()
    automator.question_solver = MagicMock()
    automator.cancellation_check = None
    automator.last_evidence = None
    automator._notify = MagicMock()
    automator.safe_screenshot = MagicMock()
    automator._save_diagnostics = MagicMock()

    adapter = MagicMock()
    adapter.adapter_name = "greenhouse"
    adapter.adapter_version = "1.0.0"
    adapter.can_submit = True
    adapter.detect_stale_job.return_value = (False, "")
    adapter.check_auth_state.return_value = (False, "")
    adapter.detect_captcha.return_value = (False, "")
    adapter.fill_fields.return_value = SimpleNamespace(
        fields_filled=[], unknown_questions=[]
    )
    adapter.advance_step.return_value = False
    adapter.validate_form.return_value = []

    def click_then_throw(_page, *, on_submit_intent=None, on_submit_permit=None):
        assert callable(on_submit_intent)
        assert callable(on_submit_permit)
        on_submit_intent()
        on_submit_permit()
        raise RuntimeError(click_error)

    adapter.submit.side_effect = click_then_throw
    app_dir = tmp_path / "application"
    app_dir.mkdir()

    with (
        patch(
            "job_applier.automation.browser_automator.get_adapter_for_url",
            return_value=adapter,
        ),
        patch(
            "job_applier.automation.browser_automator.is_cloudflare_challenge",
            return_value=False,
        ),
        patch("job_applier.automation.browser_automator.record_application"),
    ):
        status, message = automator.run_autonomous_apply(
            app_dir=app_dir,
            job_url="https://boards.greenhouse.io/example/jobs/1",
            company="Example Corp",
            job_title="Engineer",
            on_submit_intent=lambda: None,
            on_submit_permit=lambda: None,
        )

    assert status == "ambiguous_submission"
    assert "uncertain" in message.lower()


def test_direct_autonomous_submission_requires_durable_callbacks(tmp_path):
    """CLI callers must be blocked before entering the ambiguous boundary."""
    automator = BrowserAutomator.__new__(BrowserAutomator)
    automator.page = MagicMock()
    automator.context = MagicMock()
    automator.profile = MagicMock()
    automator.question_solver = MagicMock()
    automator.cancellation_check = None
    automator._notify = MagicMock()

    adapter = MagicMock()
    adapter.adapter_name = "greenhouse"
    adapter.adapter_version = "1.0.0"
    adapter.can_submit = True
    adapter.detect_stale_job.return_value = (False, "")
    adapter.check_auth_state.return_value = (False, "")
    adapter.detect_captcha.return_value = (False, "")
    adapter.fill_fields.return_value = SimpleNamespace(
        fields_filled=[], unknown_questions=[]
    )
    adapter.advance_step.return_value = False
    adapter.validate_form.return_value = []
    app_dir = tmp_path / "application"
    app_dir.mkdir()

    with (
        patch(
            "job_applier.automation.browser_automator.get_adapter_for_url",
            return_value=adapter,
        ),
        patch.object(automator, "navigate_and_open_form", return_value=True),
    ):
        status, message = automator.run_autonomous_apply(
            app_dir=app_dir,
            job_url="https://boards.greenhouse.io/example/jobs/1",
            company="Example Corp",
            job_title="Engineer",
        )

    assert status == "blocked"
    assert "durable queue" in message
    adapter.submit.assert_not_called()


def test_assisted_noninteractive_mode_fills_without_clicking(tmp_path):
    automator = BrowserAutomator.__new__(BrowserAutomator)
    automator.headless = True
    automator.engine = "chromium"
    automator.page = MagicMock()
    submit_button = MagicMock()
    automator.navigate_and_open_form = MagicMock(return_value=True)
    automator.fill_application_form = MagicMock(
        return_value={
            "platform": "greenhouse",
            "fields_filled": ["Email"],
            "resume_uploaded": True,
            "cover_letter_filled": True,
            "questions_answered": [],
        }
    )
    automator.find_submit_button = MagicMock(return_value=submit_button)
    automator.safe_screenshot = MagicMock()
    automator._notify = MagicMock()
    app_dir = tmp_path / "application"
    app_dir.mkdir()

    with patch("job_applier.automation.browser_automator.record_application") as record:
        status, message = automator.run_assisted_apply(
            app_dir=app_dir,
            job_url="https://boards.greenhouse.io/example/jobs/1",
            company="Example Corp",
            job_title="Engineer",
            non_interactive=True,
        )

    assert status == "fill_only"
    assert "manual submission" in message.lower()
    submit_button.click.assert_not_called()
    record.assert_called_once()
    assert record.call_args.kwargs["status"] == "filled_only"


def test_detect_platform():
    automator = BrowserAutomator()
    assert (
        automator.detect_platform("https://boards.greenhouse.io/datadog/jobs/123")
        == "Greenhouse"
    )
    assert automator.detect_platform("https://jobs.lever.co/spotify/456") == "Lever"
    assert (
        automator.detect_platform(
            "https://cognizant.wd3.myworkdayjobs.com/en-US/CognizantCareers"
        )
        == "Workday"
    )
    assert (
        automator.detect_platform("https://ro.indeed.com/viewjob?jk=79705f9688a84f47")
        == "Indeed"
    )
    assert (
        automator.detect_platform("https://www.linkedin.com/jobs/view/999")
        == "LinkedIn"
    )
    assert automator.detect_platform("https://jobs.ashbyhq.com/linear/abc") == "Ashby"
    assert automator.detect_platform("https://example.com/careers/job1") == "Generic"


def test_form_autofill_headless(tmp_path):
    # Create sample application folder with CV and cover letter
    app_folder = tmp_path / "TestCompany_Cloud_Engineer_0"
    app_folder.mkdir(parents=True, exist_ok=True)

    cv_file = app_folder / "CV_TestCompany_Cloud_Engineer.pdf"
    with open(cv_file, "w", encoding="utf-8") as f:
        f.write("mock pdf content")

    cl_file = app_folder / "cover_letter.txt"
    with open(cl_file, "w", encoding="utf-8") as f:
        f.write("I am excited to apply for the Cloud Engineer position.")

    # Create mock HTML application form
    html_file = tmp_path / "mock_application.html"
    html_content = """<!DOCTYPE html>
<html>
<head><title>Job Application</title></head>
<body>
    <form id="job-apply-form">
        <label for="first_name">First Name</label>
        <input type="text" id="first_name" name="first_name" />

        <label for="last_name">Last Name</label>
        <input type="text" id="last_name" name="last_name" />

        <label for="email">Email</label>
        <input type="email" id="email" name="email" />

        <label for="phone">Phone</label>
        <input type="tel" id="phone" name="phone" />

        <label for="resume">Resume / CV</label>
        <input type="file" id="resume" name="resume" />

        <label for="cover_letter">Cover Letter</label>
        <textarea id="cover_letter" name="cover_letter"></textarea>

        <label for="country">Country</label>
        <select id="country" name="country">
            <option value="">Select country</option>
            <option value="US">United States</option>
            <option value="RO">Romania</option>
        </select>

        <label>
            <input type="checkbox" name="privacy_consent" id="privacy_consent" />
            I agree to the privacy policy
        </label>

        <button type="submit" id="submit_btn">Submit Application</button>
    </form>
</body>
</html>"""
    with open(html_file, "w", encoding="utf-8") as f:
        f.write(html_content)

    profile = CandidateProfile(
        full_name="Alex Example",
        first_name="Alex",
        last_name="Example",
        email="alex@example.com",
        phone="+1555010100",
        city="Example City",
        country="Example Country",
    )

    automator = BrowserAutomator(
        profile=profile,
        headless=True,
        use_persistent_profile=False,
    )

    try:
        automator.start()
        file_url = f"file://{html_file.resolve()}"
        automator.page.goto(file_url)

        report = automator.fill_application_form(
            app_dir=app_folder,
            job_title="Cloud Engineer",
            company="TestCompany",
        )

        assert report["resume_uploaded"] is True
        assert report["cover_letter_filled"] is True
        assert "First Name" in report["fields_filled"]
        assert "Last Name" in report["fields_filled"]
        assert "Email" in report["fields_filled"]

        # Verify DOM values in page
        assert automator.page.locator("#first_name").input_value() == "Alex"
        assert automator.page.locator("#last_name").input_value() == "Example"
        assert automator.page.locator("#email").input_value() == "alex@example.com"
        assert automator.page.locator("#phone").input_value() == "+1555010100"
        assert (
            "excited to apply" in automator.page.locator("#cover_letter").input_value()
        )
        assert automator.page.locator("#privacy_consent").is_checked() is True

        submit_btn = automator.find_submit_button()
        assert submit_btn is not None
        assert "submit" in submit_btn.text_content().lower()

    finally:
        automator.close()


def test_engine_validation_and_profile_isolation(tmp_path):
    with patch(
        "job_applier.automation.browser_runtime.get_project_root", return_value=tmp_path
    ):
        chrome_automator = BrowserAutomator(headless=True, browser="chrome")
        assert chrome_automator.engine == "chrome"
        assert chrome_automator.profile_dir == tmp_path / ".browser_profile"

        firefox_automator = BrowserAutomator(headless=True, browser="firefox")
        assert firefox_automator.engine == "firefox"
        assert firefox_automator.profile_dir == tmp_path / ".browser_profile_firefox"
        assert firefox_automator.profile_dir != chrome_automator.profile_dir

        with pytest.raises(ValueError, match="Unsupported browser engine 'opera'"):
            BrowserAutomator(headless=True, browser="opera")


def test_explicit_headed_without_display_raises_error():
    with (
        patch(
            "job_applier.automation.browser_automator.is_display_available",
            return_value=False,
        ),
        patch(
            "job_applier.automation.browser_automator.VirtualDisplayManager.ensure_display",
            return_value=None,
        ),
    ):
        with pytest.raises(
            RuntimeError, match="Headed mode requested \\(headless=False\\)"
        ):
            BrowserAutomator(headless=False)


def test_auto_mode_without_display_falls_back_to_headless():
    with (
        patch(
            "job_applier.automation.browser_automator.is_display_available",
            return_value=False,
        ),
        patch(
            "job_applier.automation.browser_automator.VirtualDisplayManager.ensure_display",
            return_value=None,
        ),
    ):
        automator = BrowserAutomator(headless=None)
        assert automator.headless is True


def test_firefox_playwright_launch_persistent_context_mocked(tmp_path):
    mock_playwright = MagicMock()
    mock_firefox = MagicMock()
    mock_context = MagicMock()
    mock_page = MagicMock()
    mock_context.pages = [mock_page]
    mock_firefox.launch_persistent_context.return_value = mock_context
    mock_playwright.firefox = mock_firefox
    mock_sync_playwright = MagicMock()
    mock_sync_playwright.return_value.start.return_value = mock_playwright

    with patch.dict(
        "sys.modules",
        {"playwright.sync_api": MagicMock(sync_playwright=mock_sync_playwright)},
    ):
        automator = BrowserAutomator(
            headless=True,
            browser="firefox",
            use_persistent_profile=True,
            profile_dir=tmp_path / "ff_profile",
        )
        automator.start()

        mock_firefox.launch_persistent_context.assert_called_once()
        call_kwargs = mock_firefox.launch_persistent_context.call_args.kwargs
        assert call_kwargs["user_data_dir"] == str(tmp_path / "ff_profile")
        assert call_kwargs["headless"] is True
        # Verify Chromium-specific flags are NOT passed to Firefox
        assert "args" not in call_kwargs
        assert "executable_path" not in call_kwargs
        assert mock_playwright.chromium.launch_persistent_context.call_count == 0
        automator.close()


def test_chromium_playwright_launch_persistent_context_mocked(tmp_path):
    mock_playwright = MagicMock()
    mock_chromium = MagicMock()
    mock_context = MagicMock()
    mock_page = MagicMock()
    mock_context.pages = [mock_page]
    mock_chromium.launch_persistent_context.return_value = mock_context
    mock_playwright.chromium = mock_chromium
    mock_sync_playwright = MagicMock()
    mock_sync_playwright.return_value.start.return_value = mock_playwright

    with patch.dict(
        "sys.modules",
        {"playwright.sync_api": MagicMock(sync_playwright=mock_sync_playwright)},
    ):
        automator = BrowserAutomator(
            headless=True,
            browser="chromium",
            use_persistent_profile=True,
            profile_dir=tmp_path / "chrome_profile",
        )
        automator.start()

        mock_chromium.launch_persistent_context.assert_called_once()
        call_kwargs = mock_chromium.launch_persistent_context.call_args.kwargs
        assert call_kwargs["user_data_dir"] == str(tmp_path / "chrome_profile")
        assert call_kwargs["headless"] is True
        assert "args" in call_kwargs
        assert any("--disable-blink-features" in a for a in call_kwargs["args"])
        assert mock_playwright.firefox.launch_persistent_context.call_count == 0
        automator.close()


def test_service_headed_chromium_uses_full_display_window_without_viewport(tmp_path):
    mock_playwright = MagicMock()
    mock_chromium = MagicMock()
    mock_context = MagicMock()
    mock_context.pages = [MagicMock()]
    mock_chromium.launch_persistent_context.return_value = mock_context
    mock_playwright.chromium = mock_chromium
    mock_sync_playwright = MagicMock()
    mock_sync_playwright.return_value.start.return_value = mock_playwright

    with (
        patch.dict(
            "sys.modules",
            {"playwright.sync_api": MagicMock(sync_playwright=mock_sync_playwright)},
        ),
        patch.dict("os.environ", {"JOB_APPLIER_RUNTIME_MODE": "service"}),
        patch(
            "job_applier.automation.browser_automator.is_display_available",
            return_value=True,
        ),
    ):
        automator = BrowserAutomator(
            headless=False,
            browser="chromium",
            profile_dir=tmp_path / "service_chrome_profile",
            proxy="http://proxy.example:8080",
            skip_profile_lock=True,
        )
        automator.start()

    kwargs = mock_chromium.launch_persistent_context.call_args.kwargs
    assert "--window-size=1920,1080" in kwargs["args"]
    assert "--window-position=0,0" in kwargs["args"]
    assert "--start-maximized" not in kwargs["args"]
    assert kwargs["no_viewport"] is True
    assert "viewport" not in kwargs
    automator.close()


def test_headed_chromium_selects_wayland_when_runtime_display_is_wayland(tmp_path):
    mock_playwright = MagicMock()
    mock_chromium = MagicMock()
    mock_context = MagicMock()
    mock_context.pages = [MagicMock()]
    mock_chromium.launch_persistent_context.return_value = mock_context
    mock_playwright.chromium = mock_chromium
    mock_sync_playwright = MagicMock()
    mock_sync_playwright.return_value.start.return_value = mock_playwright

    with (
        patch.dict(
            "os.environ",
            {
                "WAYLAND_DISPLAY": "wayland-1",
                "XDG_RUNTIME_DIR": str(tmp_path),
                "JOB_APPLIER_DISPLAY_BACKEND": "wayland",
                "JOB_APPLIER_RUNTIME_MODE": "service",
            },
        ),
        patch.dict(
            "sys.modules",
            {"playwright.sync_api": MagicMock(sync_playwright=mock_sync_playwright)},
        ),
    ):
        automator = BrowserAutomator(
            headless=False,
            browser="chromium",
            profile_dir=tmp_path / "chrome_profile",
        )
        automator.start()
        kwargs = mock_chromium.launch_persistent_context.call_args.kwargs
        assert "--ozone-platform=wayland" in kwargs["args"]
        assert "--window-size=1920,1080" in kwargs["args"]
        assert "--window-position=0,0" not in kwargs["args"]
        assert "--start-maximized" not in kwargs["args"]
        assert kwargs["viewport"] is None
        assert kwargs["no_viewport"] is True
        automator.close()


@pytest.mark.parametrize("browser", ["chromium", "firefox"])
def test_nonpersistent_browser_launch_uses_configured_proxy(browser):
    mock_playwright = MagicMock()
    mock_browser_type = MagicMock()
    mock_browser = MagicMock()
    mock_context = MagicMock()
    mock_page = MagicMock()
    mock_context.pages = [mock_page]
    mock_context.new_page.return_value = mock_page
    mock_browser.new_context.return_value = mock_context
    mock_browser_type.launch.return_value = mock_browser
    setattr(mock_playwright, browser, mock_browser_type)
    mock_sync_playwright = MagicMock()
    mock_sync_playwright.return_value.start.return_value = mock_playwright

    with patch.dict(
        "sys.modules",
        {"playwright.sync_api": MagicMock(sync_playwright=mock_sync_playwright)},
    ):
        automator = BrowserAutomator(
            headless=True,
            browser=browser,
            proxy="http://proxy.example:8080",
            use_persistent_profile=False,
        )
        automator.start()

        call_kwargs = mock_browser_type.launch.call_args.kwargs
        assert call_kwargs["proxy"] == {"server": "http://proxy.example:8080"}
        automator.close()


def test_oauth_popup_becomes_active_page_and_restores_original_on_close():
    """OAuth popups must be visible to the operator without losing the job page."""
    automator = BrowserAutomator(headless=True, use_persistent_profile=False)
    original = MagicMock()
    popup = MagicMock()
    original.is_closed.return_value = False
    popup.is_closed.return_value = False
    context = MagicMock()
    context.pages = [original]
    automator.context = context
    automator.page = original

    automator._handle_new_page(popup)
    assert automator.page is popup
    popup.bring_to_front.assert_called_once_with()

    popup.is_closed.return_value = True
    context.pages = [original, popup]
    automator._handle_page_close(popup)
    assert automator.page is original
    original.bring_to_front.assert_called_once_with()


def test_firefox_smoke_live():
    """Smoke test running real Playwright Firefox headless if available in environment."""
    try:
        from playwright.sync_api import sync_playwright

        with sync_playwright() as p:
            browser = p.firefox.launch(headless=True)
            page = browser.new_page()
            page.set_content("<html><body><h1>Firefox OK</h1></body></html>")
            assert "Firefox OK" in page.content()
            browser.close()
    except Exception as exc:
        pytest.skip(f"Firefox not runnable in current environment: {exc}")


def test_login_wall_is_not_misclassified_as_expired_job():
    automator = BrowserAutomator(headless=True, skip_profile_lock=True)
    page = MagicMock()
    page.url = "https://www.bestjobs.eu/login?targetPath=%2Floc-de-munca%2Fjob"
    page.is_closed.return_value = False
    page.locator.return_value.count.return_value = 1
    automator.page = page
    automator.context = MagicMock()
    automator.context.pages = [page]

    with (
        patch(
            "job_applier.automation.browser_automator.validate_target_url",
            return_value=(True, "OK"),
        ),
        patch("job_applier.automation.browser_automator.is_job_active") as active,
        patch(
            "job_applier.automation.browser_automator.is_cloudflare_challenge",
            return_value=False,
        ),
    ):
        assert automator.navigate_and_open_form("https://www.bestjobs.eu/job") is True

    active.assert_not_called()


def test_browser_automator_propagates_exceptions_and_cloudflare_challenge(
    tmp_path: Path,
):
    """Verifies that BrowserAutomator delegates to adapter.fill_fields, propagates screening question errors, and raises CaptchaDetectedError on Cloudflare challenges."""
    app_dir = tmp_path / "app_test"
    app_dir.mkdir(parents=True, exist_ok=True)
    (app_dir / "CV.pdf").write_bytes(b"%PDF-1.4 test")

    automator = BrowserAutomator(
        headless=True,
        profile_dir=tmp_path / "prof",
        skip_profile_lock=True,
    )
    automator.page = MagicMock()
    automator.page.url = "https://greenhouse.example/job/1"

    # Test Cloudflare challenge zero-bypass policy (Finding 11)
    with (
        patch(
            "job_applier.automation.browser_automator.validate_target_url",
            return_value=(True, "OK"),
        ),
        patch(
            "job_applier.automation.browser_automator.is_cloudflare_challenge",
            return_value=True,
        ),
    ):
        with pytest.raises(CaptchaDetectedError) as exc_info:
            automator.navigate_and_open_form("https://greenhouse.example/job/1")
        assert (
            "automated bypass prohibited by policy" in str(exc_info.value).lower()
            or "operator takeover required" in str(exc_info.value).lower()
        )

    # Test unknown question propagation in run_autonomous_apply (Finding 3)
    mock_adapter = MagicMock()
    mock_adapter.detect_stale_job.return_value = (False, "")
    mock_adapter.check_auth_state.return_value = (False, "")
    mock_adapter.detect_captcha.return_value = (False, "")
    mock_adapter.fill_fields.side_effect = UnknownQuestionError(
        "Are you willing to relocate to Mars?"
    )

    with (
        patch.object(automator, "navigate_and_open_form", return_value=True),
        pytest.raises(UnknownQuestionError),
    ):
        automator.run_autonomous_apply(
            app_dir=app_dir,
            job_url="https://greenhouse.example/job/1",
            company="Mars Corp",
            job_title="Astronaut",
            adapter_override=mock_adapter,
        )


def test_run_autonomous_apply_fill_only_skips_submit_and_writes_report(tmp_path):
    """Fill-only mode fills, uploads, validates, saves report, and never submits."""
    import json
    from job_applier.automation.adapters.models import FillReport, ValidationError

    automator = BrowserAutomator.__new__(BrowserAutomator)
    automator.page = MagicMock()
    automator.page.url = "https://job-boards.greenhouse.io/acme/jobs/1"
    automator.context = MagicMock()
    automator.context.pages = [automator.page]
    automator.profile = MagicMock()
    automator.question_solver = MagicMock()
    automator.cancellation_check = None
    automator.status_callback = None

    app_dir = tmp_path / "app_gh"
    app_dir.mkdir()
    cv_path = app_dir / "CV_Acme_Engineer.pdf"
    cv_path.write_bytes(b"%PDF-1.4 test")

    mock_adapter = MagicMock()
    mock_adapter.adapter_name = "greenhouse"
    mock_adapter.adapter_version = "1.0.0"
    mock_adapter.can_submit = True
    mock_adapter.detect_stale_job.return_value = (False, "")
    mock_adapter.check_auth_state.return_value = (False, "")
    mock_adapter.detect_captcha.return_value = (False, "")
    mock_adapter.fill_fields.return_value = FillReport(
        platform="greenhouse",
        adapter_version="1.0.0",
        fields_filled=["first_name"],
        unknown_questions=[],
    )
    mock_adapter.advance_step.return_value = False
    mock_adapter.validate_form.return_value = []

    on_intent = MagicMock()
    on_permit = MagicMock()

    with (
        patch.object(automator, "navigate_and_open_form", return_value=True),
        patch.object(automator, "safe_screenshot", return_value=True),
        patch("job_applier.automation.browser_automator.record_application"),
    ):
        status, msg = automator.run_autonomous_apply(
            app_dir=app_dir,
            job_url="https://job-boards.greenhouse.io/acme/jobs/1",
            company="Acme",
            job_title="Engineer",
            on_submit_intent=on_intent,
            on_submit_permit=on_permit,
            adapter_override=mock_adapter,
            fill_only=True,
        )

    assert status == "fill_only"
    assert "fill-only" in msg.lower()
    mock_adapter.upload_documents.assert_called_once()
    mock_adapter.validate_form.assert_called_once()
    mock_adapter.submit.assert_not_called()
    on_intent.assert_not_called()
    on_permit.assert_not_called()

    report = json.loads((app_dir / "fill_report.json").read_text(encoding="utf-8"))
    assert report["adapter"] == "greenhouse"
    assert report["fields_filled"] == ["first_name"]
    assert report["cv_uploaded"] is True
    assert report["validation_errors"] == []

    # Now verify validation errors surface as 'failed' while still capturing report and never submitting
    mock_adapter.validate_form.return_value = [
        ValidationError(field_id="phone", message="Phone number is required")
    ]
    with (
        patch.object(automator, "navigate_and_open_form", return_value=True),
        patch.object(automator, "safe_screenshot", return_value=True),
        patch("job_applier.automation.browser_automator.record_application"),
    ):
        status2, msg2 = automator.run_autonomous_apply(
            app_dir=app_dir,
            job_url="https://job-boards.greenhouse.io/acme/jobs/1",
            company="Acme",
            job_title="Engineer",
            on_submit_intent=on_intent,
            on_submit_permit=on_permit,
            adapter_override=mock_adapter,
            fill_only=True,
        )

    assert status2 == "failed"
    assert "Phone number is required" in msg2
    mock_adapter.submit.assert_not_called()
    report2 = json.loads((app_dir / "fill_report.json").read_text(encoding="utf-8"))
    assert len(report2["validation_errors"]) == 1
