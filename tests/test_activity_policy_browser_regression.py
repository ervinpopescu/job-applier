from unittest.mock import MagicMock, patch

import pytest

from job_applier.automation.browser_automator import BrowserAutomator


@pytest.mark.parametrize(
    ("activity", "expected_success"),
    [((None, "activity unavailable"), False), ((True, "active"), True)],
)
def test_autonomous_navigation_requires_affirmative_activity(
    activity: tuple[bool | None, str], expected_success: bool
):
    automator = BrowserAutomator.__new__(BrowserAutomator)
    page = MagicMock()
    page.url = "https://jobs.example.test/platform-1"
    page.content.return_value = "<html><body>job</body></html>"
    page.locator.return_value.count.return_value = 0
    page.locator.return_value.first.is_visible.return_value = False
    automator.page = page
    automator.context = MagicMock()
    automator.context.pages = [page]
    notify = MagicMock()
    setattr(automator, "_notify", notify)

    with (
        patch(
            "job_applier.automation.browser_automator.validate_target_url",
            return_value=(True, "OK"),
        ),
        patch(
            "job_applier.automation.browser_automator.is_cloudflare_challenge",
            return_value=False,
        ),
        patch(
            "job_applier.automation.browser_automator.is_job_active",
            return_value=activity,
        ),
        patch.object(automator, "_dismiss_overlays"),
        patch("job_applier.automation.browser_automator.time.sleep"),
    ):
        result = automator.navigate_and_open_form(
            "https://jobs.example.test/platform-1",
            require_active_verification=True,
        )

    assert result is expected_success
    if not expected_success:
        notify.assert_called_once()
