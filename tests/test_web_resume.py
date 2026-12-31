"""Manual retry resumes a failed request, not the whole user turn."""
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest


@pytest.mark.parametrize('changed,queued', [(False, False), (True, False), (False, True)])
def test_try_again_keeps_tool_results_and_rejects_stale_requests(page, changed, queued):
    requests = []
    release, first, started = threading.Event(), threading.Event(), threading.Event()

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            if queued and not started.is_set():
                started.set()
                if not first.wait(20):
                    return
                msg = dict(type='message', role='assistant', content=[dict(type='output_text', text='First')])
                self.reply(msg)
                return
            requests.append(request)
            if len(requests) == 2:
                self.send_error(400, 'test failure')
                return
            if len(requests) == 1:
                item = dict(type='function_call', call_id='once', name='bash',
                            arguments=json.dumps(dict(command='printf x >> ran')))
            else:
                if not release.wait(20):
                    return
                item = dict(type='message', role='assistant', content=[dict(type='output_text', text='Recovered')])
            self.reply(item)

        def reply(self, item):
            event = dict(type='response.completed', response=dict(output=[item]))
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())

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
            if queued:
                page.eval("setInput('Initial'); void send()")
                assert started.wait(10)
                page.wait_for('view.state.busy && !view.sending')
                page.eval("setInput('Run once'); send('queue')")
                page.tab.click('.queue-effort', timeout=4000)
                page.tab.locator('.queue-levels button').first.click()
                page.wait_for('view.state.queued_messages[0].reasoning_effort === "low"')
                first.set()
            else:
                page.eval("setInput('Run once'); void send()")
            page.wait_for("!view.state.busy && Boolean(document.querySelector('.receipt .again'))")
            assert len(requests) == 2
            retry_id = page.eval('view.state.retry_id')
            assert retry_id
            # The action must survive journal replay and not reuse a stale tab's button.
            page.eval(f'openSession("{sid}")')
            page.wait_for("!view.state.busy && Boolean(document.querySelector('.receipt .again'))")
            transcript = folder / 'transcript.json'
            if changed:
                modified = json.loads(transcript.read_text())
                modified['items'].append(dict(role='user', content='external edit'))
                transcript.write_text(json.dumps(modified))
            page.tab.locator('.receipt .again').click()
            if changed:
                page.wait_for("document.body.innerText.includes('no longer current')")
                assert len(requests) == 2
                assert json.loads(transcript.read_text()) == modified
            else:
                for reopen in [False, True]:
                    if reopen:
                        page.eval(f'openSession("{sid}")')
                    page.wait_for("view.state?.busy && log.querySelectorAll('.turn.live .shimmer').length === 1",
                                  timeout=4)
                    assert page.eval("!log.querySelector('.again, .retry-status') && view.turnStart > 0")
                release.set()
                page.wait_for("!view.state.busy && document.querySelector('#log').innerText.includes('Recovered')")
                assert page.eval("!log.querySelector('.turn.live') && !!log.querySelector('.say .foot')")
                assert len(requests) == 3
                assert requests[1] == requests[2]
                if queued:
                    assert all(r['reasoning']['effort'] == 'low' for r in requests)
                    assert page.eval('effortNow()') == 'high'
                assert page.eval("!document.querySelector('.receipt .again')")
                stale = json.dumps(dict(retry_id=retry_id))
                error = page.eval(f'api(at("retry"), {stale}).then(() => "unexpected success", e => e.message)')
                assert 'no longer current' in error
                assert len(requests) == 3
                assert len(json.loads((folder / 'messages.json').read_text())) == 1 + queued
                events = [json.loads(row) for row in (folder / 'log/journal.jsonl').read_text().splitlines()]
                assert [e['kind'] for e in events].count('user') == 1 + queued
                assert [e['kind'] for e in events].count('turn_resume') == 1
            assert Path(page.project, 'ran').read_text() == 'x'
            assert not page.exceptions
        finally:
            first.set()
            release.set()
            server.shutdown()


def test_killed_during_tool_keeps_previous_result_and_never_reruns_unknown_command(page):
    import time

    seen = []
    work = Path(page.project)

    def call(key, command):
        return dict(type='function_call', call_id=key, name='bash', arguments=json.dumps(dict(command=command)))

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            seen.append(json.loads(self.rfile.read(int(self.headers['Content-Length'])))['input'])
            if len(seen) == 1:
                output = [call('saved', 'printf x >> ran; printf result-one'),
                          call('uncertain', 'printf y >> ran; for i in {1..120}; do '
                               'test -f release && break; sleep 0.1; done')]
            else:
                output = [dict(type='message', role='assistant', content=[dict(type='output_text', text='Complete')])]
            event = dict(type='response.completed', response=dict(output=output))
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())

    with ThreadingHTTPServer(('127.0.0.1', 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            sid = page.create_session()
            folder = page.home / 'sessions' / sid
            cfg = folder / 'config.json'
            data = json.loads(cfg.read_text())
            data.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=False)
            cfg.write_text(json.dumps(data))
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            page.eval("setInput('run once'); send()")
            deadline = time.monotonic() + 10
            while not (work / 'ran').exists() or (work / 'ran').read_bytes() != b'xy':
                assert time.monotonic() < deadline
                time.sleep(0.05)
            page.restart()
            (work / 'release').touch()
            records = [json.loads(row) for row in (folder / 'log/journal.jsonl').read_text().splitlines()]
            assert [(e['kind'], e['call_id']) for e in records if 'call_id' in e] == [
                ('tool_call', 'saved'), ('tool', 'saved'), ('tool_call', 'uncertain')]
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            assert len(seen) == 1
            page.eval("setInput('inspect results'); send()")
            page.wait_for("!view.state.busy && log.innerText.includes('Complete')")
            assert len(seen) == 2
            results = [v for v in seen[1] if v.get('type') == 'function_call_output']
            assert [v['call_id'] for v in results] == ['saved', 'uncertain']
            assert 'result-one' in results[0]['output'] and 'unknown' in results[1]['output']
            assert (work / 'ran').read_bytes() == b'xy'
        finally:
            (work / 'release').touch()
            server.shutdown()
