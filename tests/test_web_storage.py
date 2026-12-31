"""A disabled file checkpoint must not cancel the conversation or silently offer unsafe Undo."""
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading

import pytest


@pytest.mark.parametrize('boundary', ['before', 'after'])
def test_snapshot_limit_warns_once_and_preserves_chat(page, boundary):
    project = Path(page.project)
    requests = []

    def fill_budget():
        for i in range(11):
            with (project / f'file-{i}').open('wb') as stream:
                stream.truncate(10 * 1024 * 1024)

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers['Content-Length']))))
            if boundary == 'after':
                fill_budget()
            output = dict(type='message', role='assistant', content=[dict(type='output_text', text='Finished')])
            event = dict(type='response.completed', response=dict(output=[output]))
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())

    if boundary == 'before':
        fill_budget()
    with ThreadingHTTPServer(('127.0.0.1', 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            sid = page.create_session()
            folder = page.home / 'sessions' / sid
            config_file = folder / 'config.json'
            config = json.loads(config_file.read_text())
            config.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=False)
            config_file.write_text(json.dumps(config))
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            page.eval("setInput('Check storage'); void send()")
            page.wait_for("!view.state.busy && $('log').textContent.includes('Finished')")
            warning = page.tab.locator('#log .snapshot-warning')
            assert warning.count() == 1 and '100 MiB' in warning.inner_text()
            assert len(requests) == 1 and 'snapshot budget' not in json.dumps(requests[0])
            assert 'snapshot budget' not in (folder / 'transcript.json').read_text()
            assert len(list(project.glob('file-*'))) == 11
            preview = page.eval(f'api("/api/sessions/{sid}/rewind-preview?n=0")')
            assert preview['off'] and not preview['files']
            page.restart()
            page.eval(f'openSession("{sid}")')
            page.wait_for("document.querySelector('.snapshot-warning') && $('log').textContent.includes('Finished')")
            page.eval("freehandLanguage('ru')")
            page.wait_for("document.querySelector('.snapshot-warning').textContent.includes('100 МиБ')")
            assert warning.count() == 1 and 'откат файлов недоступен' in warning.inner_text()
        finally:
            server.shutdown()


def test_git_commit_draft_survives_server_restart_and_clears_after_success(page):
    import subprocess

    def git(*args):
        subprocess.run(['git', *args], cwd=page.project, check=True, capture_output=True)

    git('init')
    git('config', 'user.name', 'Local Test')
    git('config', 'user.email', 'local@example.invalid')
    git('config', 'commit.gpgsign', 'false')
    (Path(page.project) / 'one').write_text('first')
    git('add', 'one')
    (Path(page.project) / 'two').write_text('not staged')
    sid = page.create_session()

    def editor():
        page.eval(f'openSession("{sid}")')
        page.eval('freehandWorkbench.open("git")')
        field = page.tab.locator('.git-content input:not([type=checkbox])')
        field.wait_for(timeout=5000)
        return field

    editor().fill('Пример сообщения')
    assert page.eval('freehandStorage.flush()')
    page.restart()
    assert editor().input_value() == 'Пример сообщения'
    page.tab.get_by_text('Commit staged', exact=True).click(timeout=4000)
    page.tab.locator('dialog[open] .ink').last.click(timeout=4000)
    page.wait_for('document.querySelector(".git-content input:not([type=checkbox])")?.value === ""')
    assert page.eval('freehandStorage.flush()')
    page.restart()
    assert editor().input_value() == ''
