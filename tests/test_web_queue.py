"""Exercise the composer in Chromium without contacting a model service."""
import base64
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest


@pytest.mark.parametrize('when', ['generating', 'running', 'final', 'fallback', 'image', 'cancel'])
def test_steer_reaches_next_model_step_before_queued_turns(page, when):
    requests = []
    started = threading.Event()
    release = threading.Event()
    project = Path(page.project)

    def tool(call_id, command):
        return dict(type='function_call', call_id=call_id, name='bash', arguments=json.dumps({'command': command}))

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            self.send_error(426)

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers['Content-Length'])))['input'])
            output = [dict(type='message', role='assistant', content=[dict(type='output_text', text='Done')])]
            if len(requests) == 1:
                started.set()
                if when != 'running' and not release.wait(20):
                    return
                if when != 'final':
                    output = [tool('stale', 'printf stale > ran')]
                    if when == 'running':
                        output.insert(0, tool('first', 'touch started; while [ ! -f release ]; do sleep 0.05; done; '
                                                       'printf x >> finished'))
            event = {'type': 'response.completed', 'response': {'output': output}}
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
            config = json.loads(config_file.read_text(encoding='utf-8'))
            config.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=when == 'fallback')
            config_file.write_text(json.dumps(config), encoding='utf-8')
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            box = page.tab.locator('#input')
            box.fill('start')
            box.press('Enter')
            assert started.wait(10)
            page.wait_for('view.state.busy && !view.sending')
            if when == 'running':
                deadline = time.monotonic() + 10
                while not (project / 'started').exists():
                    assert time.monotonic() < deadline
                    time.sleep(0.05)

            for i, text in enumerate(['later one', 'later two', 'important'], 1):
                box.fill(text)
                if i == 3 and when == 'image':
                    pixel = ('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklE'
                             'QVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==')
                    page.tab.locator('#file').set_input_files(dict(
                        name='pixel.png', mimeType='image/png', buffer=base64.b64decode(pixel)))
                    page.wait_for('view.images.length === 1 && !attachmentReads.length')
                if i < 3:
                    box.press('Control+Enter')
                elif when == 'running':
                    page.tab.click('#send')
                else:
                    box.press('Enter')
                page.wait_for(f'view.waiting.length === {i} && !view.sending')
            assert page.tab.locator('#outbox .delivery').all_text_contents() == ['Current task', 'Next up', 'Queued']
            assert page.tab.locator('#outbox .queued:visible').count() == 2
            assert not page.tab.locator('#outbox [data-mode=steer] .queue-effort').count()
            if when == 'cancel':
                box.press('Escape')
                page.wait_for('!view.state.busy && !view.waiting.length')
                assert box.input_value().split('\n\n') == ['important', 'later one', 'later two']
                assert len(requests) == 1
                return
            if when == 'final':
                # Withdrawing by id must not remove the other copy, or consume a queued turn.
                box.fill('important')
                box.press('Enter')
                page.wait_for('view.waiting.length === 4 && !view.sending')
                ids = page.eval('view.waiting.map(n => n.dataset.id)')
                page.tab.locator('#outbox .link').nth(1).click()
                page.wait_for('view.waiting.length === 3 && input.value === "important"')
                assert page.eval('view.waiting.map(n => n.dataset.id)') == ids[:1] + ids[2:]
            assert len(requests) == 1
            (project / 'release').touch()
            release.set()
            page.wait_for('!view.state.busy && !view.waiting.length')
            assert len(requests) == 4
            assert requests[1][-1]['role'] == 'user'
            assert [r[-1]['content'][0]['text'] for r in requests[1:]] == ['important', 'later one', 'later two']
            assert not (project / 'ran').exists()
            if when == 'image':
                image = requests[1][-1]['content'][1]
                assert image['type'] == 'input_image' and image['image_url'].startswith('data:image/png;base64,')
                assert len(list((folder / 'images').iterdir())) == 1
                assert page.tab.locator('.you.queued .pics img').count() == 1
            if when == 'running':
                assert (project / 'finished').read_bytes() == b'x'
            if when != 'final':
                results = [item for item in requests[1] if item.get('type') == 'function_call_output']
                expected = ['first', 'stale'] if when == 'running' else ['stale']
                assert [r['call_id'] for r in results] == expected
                assert 'interrupted' in results[-1]['output']
            assert page.eval('view.sent') == ['start', 'important', 'later one', 'later two']
            journal = (folder / 'log/journal.jsonl').read_text(encoding='utf-8').splitlines()
            users = [row for row in map(json.loads, journal) if row['kind'] == 'user']
            assert [row['text'] for row in users] == ['start', 'important', 'later one', 'later two']
            assert [row.get('queued', False) for row in users] == [False, True, False, False]
        finally:
            (project / 'release').touch()
            release.set()
            server.shutdown()


def test_steer_status_tracks_confirmation_and_preserves_open_preview(page):
    page.open_session()
    page.eval('''window.updateStatus = delivery => show({type:'queue_changed', state:{...view.state,
        busy:true, steer:true, queued_messages:[{id:'one', text:'clarify', mode:'steer', delivery}]}});
        updateStatus('waiting')''')
    page.tab.locator('#outbox summary').click()
    for phase, label, can_withdraw in [('sending', 'Sending update…', False), ('accepted', 'Update accepted', False),
                                       ('deferred', 'Retry at next step', True)]:
        page.eval(f'updateStatus("{phase}")')
        assert page.tab.locator('#outbox .delivery').text_content() == label
        assert page.tab.locator('#outbox .link').is_visible() == can_withdraw
        assert page.tab.locator('#outbox details[open]').count() == 1
    page.eval('''show({type:'model_call'}); show({type:'text',delta:'Answer'});
        show({type:'user',text:'clarify',queue_id:'one',queued:true,live:true});''')
    assert page.eval("$('outbox').hidden && log.querySelector('.you.queued + .say') !== null")


def test_killed_server_recovers_queue_and_images_only_after_confirmation(page):
    seen = []
    started, release = threading.Event(), threading.Event()

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            seen.append(json.loads(self.rfile.read(int(self.headers['Content-Length']))))
            if len(seen) == 1:
                started.set()
                release.wait(30)
                return
            item = dict(type='message', role='assistant', content=[dict(type='output_text', text='Reply')])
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
            cfg = folder / 'config.json'
            data = json.loads(cfg.read_text())
            data.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=False,
                        model='gpt-5-mini', reasoning_effort='high')
            cfg.write_text(json.dumps(data))
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            page.eval("setInput('first'); send()")
            assert started.wait(10)
            page.wait_for('view.state.busy && !view.sending')
            pixel = ('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklE'
                     'QVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==')
            page.tab.locator('#file').set_input_files(dict(
                name='small.png', mimeType='image/png', buffer=base64.b64decode(pixel)))
            page.wait_for('view.images.length === 1 && !attachmentReads.length')
            page.eval("setInput('same'); send('queue')")
            page.eval("setInput('same'); send('queue')")
            page.eval("setInput('withdrawn'); send('queue')")
            page.wait_for('view.waiting.length === 3')
            assert page.tab.locator('#outbox .queued:visible').count() == 1
            more = page.tab.locator('#outbox .queue-more')
            assert more.text_content() == '2 more'
            more.click()
            assert page.tab.locator('#outbox .queued:visible').count() == 3
            page.tab.locator('#outbox .link').last.click()
            page.wait_for('view.waiting.length === 2')
            ids = page.eval('view.waiting.map(n => n.dataset.id)')
            page.tab.locator('#outbox summary').nth(1).click()
            page.tab.locator('#outbox .queue-effort').nth(1).click()
            assert page.tab.locator('.queue-levels .menu-label').all_text_contents() == ['Low', 'Medium', 'High']
            page.tab.locator('.queue-levels button').first.click()
            page.wait_for('view.state.queued_messages[1].reasoning_effort === "low"')
            assert page.tab.locator('#outbox details[open] .raw').text_content().endswith(' · low')
            assert page.eval('view.waiting.map(n => n.dataset.id)') == ids
            assert page.eval('view.state.reasoning_effort') == 'high'
            assert more.get_attribute('aria-expanded') == 'true'
            more.click()
            assert page.tab.locator('#outbox .queued:visible').count() == 1
            saved = folder / '.state/outbox.json'
            waiting = json.loads(saved.read_text())['messages']
            assert [q['id'] for q in waiting] == ids
            accepted = [int(q['sent_at'] * 1000) for q in waiting]
            assert 'api_base' not in saved.read_text() and pixel not in saved.read_text()
            page.restart()
            release.set()
            page.eval(f'openSession("{sid}")')
            page.wait_for('view.waiting.length === 2 && !view.state.busy')
            assert page.eval('view.waiting.map(n => n.dataset.id)') == ids
            assert page.tab.locator('#outbox .delivery').all_text_contents() == ['Recovered', 'Recovered']
            assert len(seen) == 1
            assert page.tab.locator('#outbox .queue-effort').all_text_contents() == ['High', 'Low']
            assert page.tab.locator('#outbox .queued:visible').count() == 2
            page.tab.click('#outbox .btn', timeout=4000)
            page.tab.click('dialog[open] .ink', timeout=4000)
            page.wait_for('!view.state.busy && !view.waiting.length')
            assert len(seen) == 3
            assert seen[1]['input'][-1]['content'][1]['image_url'].startswith('data:image/png;base64,')
            assert [q['input'][-1]['content'][0]['text'] for q in seen[1:]] == ['same', 'same']
            assert len(seen[2]['input'][-1]['content']) == 1
            assert [r['reasoning']['effort'] for r in seen] == ['high', 'high', 'low']
            assert json.loads(cfg.read_text())['reasoning_effort'] == 'high'
            assert not json.loads(saved.read_text())['messages']
            clocks = '[...log.querySelectorAll(".you .acts time")].slice(-2).map(t => Date.parse(t.dateTime))'
            assert page.eval(clocks) == accepted
            page.eval(f'openSession("{sid}")')
            assert page.eval(clocks) == accepted
            assert not page.exceptions
        finally:
            release.set()
            server.shutdown()


def test_queued_settings_fit_narrow_windows_and_ignore_late_receipts(page):
    page.open_session()
    page.set_viewport(360, 720)
    page.eval('''(async () => {
      await freehandLanguage('ru');
      const task = {mode:'queue', text:'Проверь документацию', model:'very-long-'.repeat(10),
        reasoning_effort:'xhigh', efforts:['low','high','xhigh']};
      window.tasks = [{...task, id:'1'}, {...task, id:'2', efforts:[]}];
      syncWaiting({queued_messages:tasks});
    })()''')
    page.wait_for('document.querySelector(".queue-more").textContent === "Ещё 1"')
    assert page.eval("$('outbox').scrollWidth <= $('outbox').clientWidth")
    page.tab.click('.queue-more')
    assert page.tab.locator('.queue-effort').count() == 1
    page.tab.click('.queue-effort')
    page.eval('syncWaiting({queued_messages:tasks.slice(1)})')
    assert not page.tab.locator('.queue-levels, .queue-more').count()
    assert page.tab.locator('#outbox .queued:visible').get_attribute('data-id') == '2'
    assert not page.exceptions


@pytest.mark.parametrize('stop', ['escape', 'shutdown', 'crash'])
def test_active_shell_group_stops_but_completed_nohup_and_pending_queue_survive(page, stop):
    project = Path(page.project)
    calls = []
    # Both scripts wait for a gate opened only after the interruption. The first is detached
    # by a completed tool call; the second runs in a grandchild, not the shell we spawned.
    script = ('for i in {1..300}; do if test -f release; then touch "$1"; exit; fi; sleep .05; done')
    commands = [f"nohup bash -c '{script}' _ detached >log.txt 2>&1 &",
                f"bash -c 'touch started; {script}' _ late & wait"]

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers['Content-Length']))
            calls.append(1)
            output = [dict(type='function_call', name='bash', call_id=f'run{i}',
                           arguments=json.dumps(dict(command=cmd))) for i, cmd in enumerate(commands)]
            event = dict(type='response.completed', response=dict(output=output if len(calls) == 1 else []))
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())

    def wait_for(filename):
        deadline = time.monotonic() + 8
        while not (project / filename).exists():
            assert time.monotonic() < deadline, filename
            time.sleep(.05)

    with ThreadingHTTPServer(('127.0.0.1', 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            sid = page.create_session()
            cfg = page.home / 'sessions' / sid / 'config.json'
            data = json.loads(cfg.read_text())
            data.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=False)
            cfg.write_text(json.dumps(data))
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            page.eval("setInput('start'); send()")
            wait_for('started')
            page.eval("setInput('later'); send('queue')")
            page.wait_for('view.waiting.length === 1 && !view.sending')
            pending = page.eval('view.waiting[0].dataset.id')
            if stop == 'escape':
                page.tab.locator('#input').press('Escape')
                page.wait_for('!view.state.busy && !view.waiting.length')
                assert page.tab.locator('#input').input_value() == 'later'
            else:
                page.restart(graceful=stop == 'shutdown')
                page.eval(f'openSession("{sid}")')
                page.wait_for('view.waiting.length === 1 && !view.state.busy')
                assert page.eval('view.waiting[0].dataset.id') == pending
                assert page.tab.locator('#outbox .delivery').text_content() == 'Recovered'
            (project / 'release').touch()
            wait_for('detached')
            time.sleep(.3)
            assert not (project / 'late').exists()
            assert len(calls) == 1
        finally:
            (project / 'release').touch()
            server.shutdown()
