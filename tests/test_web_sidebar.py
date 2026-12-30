"""Project display names and sidebar preferences use only the isolated test profile."""
import json
from pathlib import Path


def test_project_alias_survives_reload_search_and_reset_without_moving_folder(page):
    page.create_session()
    page.eval('loadOverview()')
    head = page.tab.locator('.proj.here .proj-head')
    head.click(button='right')
    page.tab.locator('.pop button', has_text='Rename').click(timeout=3000)
    box = page.tab.locator('dialog[open] input[aria-label="Project name"]')
    box.fill('Settings')
    box.press('Enter')
    page.wait_for("view.overview.projects[0].name === 'Settings'")
    assert Path(page.project).exists()
    assert json.loads((page.home / 'config.json').read_text())['projects'][page.project] == 'trusted'
    page.restart()
    assert head.locator('.name').text_content() == 'Settings'
    assert page.eval("$('log').querySelector('.where b').textContent") == 'Settings'
    assert page.eval("api('/api/sidebar?kind=projects&q=setTings').then(r=>r.matches)") == 1
    assert page.eval("api('/api/search?q=settings').then(r=>r.hits[0].project)") == 'Settings'
    page.tab.locator('.proj.here .row').first.click()
    page.wait_for("$('crumb').textContent === 'Settings'")
    head.press('F2')
    box.fill('')
    box.press('Enter')
    page.wait_for("$('crumb').textContent === 'project'")
    assert 'project_names' not in json.loads((page.home / 'config.json').read_text())


def test_sidebar_limits_keep_current_project_and_chat_accessible(page):
    other = Path(page.project).parent / 'another'
    other.mkdir()
    page.eval(f"api('/api/projects', {{path:{json.dumps(str(other))}}})")
    sid = page.create_session()
    for _ in range(3):
        page.create_session()
    page.eval(f"loadOverview().then(()=>openSession('{sid}'))")
    page.eval("void openSettings('appearance')")
    for kind in ('projects', 'sessions', 'conversations'):
        page.tab.locator('#sidebar-' + kind).select_option('1', timeout=3000)
    page.wait_for("document.querySelectorAll('.proj').length === 1 && "
                  "document.querySelectorAll('.proj .row').length === 1")
    assert page.tab.locator('.proj.here .row.current').count() == 1
    assert page.tab.locator('#project-list button.all').count() == 2
    page.eval('freehandStorage.flush()')
    page.tab.reload()
    page.wait_for("view.overview && sidebarLimit('projects') === 1 && sidebarLimit('sessions') === 1")
    assert page.eval("sidebarLimit('conversations')") == 1
