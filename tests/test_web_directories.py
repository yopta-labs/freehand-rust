"""Additional folders are project-local picker roots, not conversation input."""
import json
from pathlib import Path


def test_extra_folder_survives_restart_and_can_be_removed_from_settings(page):
    extra = Path(page.project).parent / 'sibling folder'
    (extra / 'src').mkdir(parents=True)
    target = extra / 'src' / 'widget.ts'
    target.write_text('never read this')
    page.eval('''setInput('/add-dir "../sibling folder"'); void send()''')
    page.wait_for('api("/api/directories", {cwd:view.cwd}).then(r => r.directories.length === 1)')
    assert not page.eval('view.session')
    page.restart()
    field = page.tab.locator('#input')
    field.fill('inspect @widget')
    page.tab.locator('#popup [role=option]').first.click(timeout=5000)
    assert field.input_value().strip() == f'inspect {target.resolve()}'
    page.eval('void openSettings("defaults")')
    page.tab.locator('.completion-folders .btn').click(timeout=5000)
    page.wait_for('!document.querySelector(".completion-folders .btn")')
    page.tab.keyboard.press('Escape')
    assert not page.eval('api(withCwd("/api/files?q=widget")).then(r => r.files.length)')
    assert list(json.loads((page.home / 'config.json').read_text())['projects']) == [page.project]


def test_slash_remove_folder_picker_only_changes_completion_roots(page):
    extra = Path(page.project).parent / 'shared'
    extra.mkdir()
    page.eval('void openSettings("defaults")')
    form = page.tab.locator('.completion-folders + form')
    form.locator('input').fill('../shared')
    form.locator('button').click()
    page.tab.locator('.completion-folders .card').wait_for(timeout=5000)
    page.tab.keyboard.press('Escape')
    page.eval('setInput("/remove-dir"); void send()')
    page.tab.locator('dialog .choices button').first.click(timeout=5000)
    page.wait_for('api("/api/directories", {cwd:view.cwd}).then(r => r.directories.length === 0)')
    assert extra.is_dir()
    assert not page.eval('view.session')
