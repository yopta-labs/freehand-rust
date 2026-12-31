"""Keep the most recent UI selection when requests finish out of order."""

import subprocess
from pathlib import Path

import pytest


def repo(page):
    root = Path(page.project)

    def git(*args):
        subprocess.run(['git', '-c', 'user.name=Local', '-c', 'user.email=local@example.invalid',
                        '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=/dev/null', *args],
                       cwd=root, capture_output=True, check=True)

    git('init', '-b', 'main')
    git('config', 'core.quotePath', 'true')
    for name in ['a.txt', 'b.txt', 'файл проверки.txt']:
        (root / name).write_text('original\n')
    git('add', '.')
    git('commit', '-m', 'Initial')
    (root / 'b.txt').write_text('second version\n')
    git('commit', '-am', 'Second')
    return root


def delay_first(page, condition):
    page.eval('''window.originalApi = api; api = async (path, body) => {
      const reply = await originalApi(path, body);
      if (!window.release && (CONDITION)) await new Promise(resolve => window.release = resolve);
      return reply;
    }; void 0'''.replace('CONDITION', condition))


def test_worktree_setup_keeps_original_project_and_destination(page):
    root = repo(page)
    other = page.create_session()
    page.eval('''api('/api/workbench/scripts', {folder:view.cwd, items:[
      {name:'First',command:'pwd > first.marker',setup:true},
      {name:'Second',command:'pwd > second.marker',setup:true}]})''')
    delay_first(page, "path === '/api/sessions'")
    page.eval('''view.nextWorktree = {branch:'isolated',base:'main'}; window.created = createSession(); void 0''')
    page.wait_for('!!window.release')
    page.eval(f'openSession("{other}")')
    sid = page.eval('release(); created')
    page.wait_for(f'''api('/api/workbench/terminals?session={sid}').then(data => data.items.length === 2)''', 5)
    worktree = Path(page.eval(f'''api('/api/sessions/{sid}').then(data => data.state.cwd)'''))
    assert worktree != root
    for name in ['first.marker', 'second.marker']:
        marker = worktree / name
        page.wait_for(f'''api('/api/workbench/files?session={sid}&root=work&path=.').then(
            data => data.items.some(f => f.name === "{name}"))''', 5)
        assert Path(marker.read_text().strip()).samefile(worktree)
        assert not (root / name).exists()
    assert page.eval('view.session') == other
    assert page.eval('document.querySelector(".termdock").hidden')


def test_late_effort_response_does_not_replace_running_session(page):
    page.open_session()
    other = page.create_session()
    delay_first(page, "path.endsWith('/config')")
    page.eval("window.change = setEffort('low'); void 0")
    page.wait_for('!!window.release')
    page.eval(f'openSession("{other}")')
    page.eval('setState({...view.state, busy:true, reasoning_effort:"high"}); void 0')
    page.eval('release(); change')
    assert page.eval('[view.session, view.state.id, effortNow(), $("send").title]') == [
        other, other, 'high', 'Stop (Esc)']


@pytest.mark.parametrize('history', [False, True])
def test_git_latest_patch_and_readable_unicode_paths(page, history):
    root = repo(page)
    for file in root.glob('*.txt'):
        file.write_text('edited ' + file.name + '\n')
    page.open_session()
    page.eval('freehandWorkbench.open("git")')
    page.wait_for('!!document.querySelector(".git-patch .d-file")')
    if history:
        page.tab.locator('.wb-tabs [data-name=History]').click()
        rows = page.tab.locator('.commit-row')
    else:
        rows = page.tab.locator('.git-files .file-name')
        rows.nth(2).click()
        page.wait_for('document.querySelector(".git-patch").textContent.includes("edited файл")')
        assert 'файл проверки.txt' in page.tab.locator('.git-patch summary').inner_text()
    delay_first(page, 'reply.patch')
    rows.nth(0).click()
    page.wait_for('!!window.release')
    rows.nth(1).click()
    expected = 'Initial' if history else 'edited b.txt'
    page.wait_for(f'document.querySelector(".git-patch").textContent.includes("{expected}")')
    page.eval('release()')
    shown = page.tab.locator('.git-patch').text_content()
    assert expected in shown
    if history:
        assert 'файл проверки.txt' in shown
    else:
        assert page.tab.locator('.git-files .on').get_attribute('data-path') == 'b.txt'


def test_files_late_response_does_not_replace_open_folder(page):
    for name in ('first', 'second'):
        directory = Path(page.project) / name
        directory.mkdir()
        (directory / (name + '.txt')).write_text(name)
    page.open_session()
    page.eval('freehandWorkbench.open("files")')
    delay_first(page, "reply.folder?.endsWith('first')")
    folders = page.tab.locator('.file-row .folder')
    folders.filter(has_text='first').first.click()
    page.wait_for('!!window.release')
    folders.filter(has_text='second').first.click()
    page.wait_for('document.querySelector(".file-tree").textContent.includes("second.txt")')
    page.eval('release()')
    assert page.tab.locator('.crumb').last.text_content() == 'second'
    assert 'second.txt' in page.tab.locator('.file-tree').text_content()
    page.tab.locator('.crumb').first.click()
    page.wait_for('document.querySelectorAll(".file-tree .folder").length === 2')


def test_files_changed_filter_uses_relative_paths_and_ignores_late_changes(page):
    root = Path(page.project)
    for name in ['changed', 'untouched']:
        (root / name).write_text(name)
    page.open_session()
    page.eval('freehandWorkbench.open("files")')
    page.eval('''window.realApi = api; api = async (path, ...args) => {
      if (!path.endsWith('/changes')) return realApi(path, ...args);
      if (!window.release) await new Promise(done => window.release = done);
      return {files:[{path:'changed'}]};
    }; void 0''')

    def select(label):
        page.tab.locator('.files-bar .icon').click(timeout=3000)
        page.tab.locator('.pop').get_by_text(label, exact=True).click(timeout=3000)

    select('Changed files')
    page.wait_for('!!window.release', 3)
    select('All files')
    page.wait_for('document.querySelectorAll(".file-row").length === 2')
    page.eval('release()')
    assert page.tab.locator('.file-row').count() == 2
    select('Changed files')
    page.wait_for('document.querySelectorAll(".file-row").length === 1', 3)
    assert page.tab.locator('.file-row .file-name').inner_text() == 'changed'
