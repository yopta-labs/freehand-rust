"""Кнопка обновлений в настоящем интерфейсе с имитацией только моста Tauri."""
import pytest

from browser_ui import click

RELEASES = "https://github.com/yopta-labs/freehand-rust/releases/latest"
BUTTON = "dialog.settings .about-hero + .card button"
STATUS = "dialog.settings .about-hero + .card [role=status]"


@pytest.fixture
def desktop_page(open_page):
    page = open_page(f"""
        window.updateCalls = 0;
        window.freehandDesktop = {{
          platform: "darwin",
          releasesUrl: "{RELEASES}",
          checkUpdates() {{
            updateCalls++;
            return new Promise((resolve, reject) => {{
              window.complete = resolve;
              window.offline = reject;
            }});
          }}
        }};
    """)
    page.eval("void openSettings('about')")
    page.wait_for(f"Boolean(document.querySelector('{STATUS}'))")
    assert page.eval("updateCalls") == 0
    return page


def test_no_update_check_in_browser(page):
    page.eval("void openSettings('about')")
    page.wait_for("Boolean(document.querySelector('dialog.settings .about-hero'))")
    assert not page.eval("document.querySelector('dialog.settings').textContent.includes('Check for updates')")


def test_update_check_shows_new_release_then_clears_stale_link_on_retry(desktop_page):
    page = desktop_page
    check = page.tab.locator(BUTTON)
    status = page.tab.locator(STATUS)
    assert check.inner_text() == "Check for updates"
    click(page, BUTTON)
    assert check.is_disabled()
    assert status.inner_text() == "Checking for updates…"
    page.eval(f"document.querySelector('{BUTTON}').click()")
    assert page.eval("updateCalls") == 1
    page.eval("complete({status:'available', latest:'0.0.10', url:'https://example.invalid'})")
    link = status.locator("a")
    assert link.inner_text() == "View release v0.0.10"
    assert link.get_attribute("href") == RELEASES
    assert link.get_attribute("rel") == "noreferrer"
    assert check.is_enabled()
    click(page, BUTTON)
    assert link.count() == 0
    page.eval("complete({status:'current'})")
    assert status.inner_text() == "Freehand is up to date."
    assert check.is_enabled() and link.count() == 0
    assert page.eval("updateCalls") == 2


def test_newer_local_build_does_not_offer_a_downgrade(desktop_page):
    page = desktop_page
    click(page, BUTTON)
    page.eval("complete({status:'ahead'})")
    assert page.tab.locator(STATUS).inner_text() == "This build is newer than the latest release."
    assert page.tab.locator(f"{STATUS} a").count() == 0
    assert page.tab.locator(BUTTON).is_enabled()


@pytest.mark.parametrize("failure", ["offline(new Error('offline'))", "complete({})"])
def test_failed_update_check_keeps_manual_download_available(desktop_page, failure):
    page = desktop_page
    click(page, BUTTON)
    page.eval(failure)
    status = page.tab.locator(STATUS)
    assert status.inner_text().startswith("Could not check for updates.")
    link = status.locator("a")
    assert link.inner_text() == "Open releases"
    assert link.get_attribute("href") == RELEASES
    assert page.tab.locator(BUTTON).is_enabled()
