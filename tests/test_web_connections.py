"""Per-chat connection selection and independent destinations of queued messages."""
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def test_change_connection_during_turn_only_redirects_new_queued_tasks(page):
    seen = []
    started, release = threading.Event(), threading.Event()

    class Endpoint(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            seen.append((self.path, req))
            if len(seen) == 1:
                started.set()
                if not release.wait(25):
                    return
            if self.path.endswith('/responses'):
                msg = dict(type='message', role='assistant', content=[dict(type='output_text', text='First reply')])
                events = [json.dumps(dict(type='response.completed', response=dict(output=[msg])))]
            else:
                events = [json.dumps(dict(choices=[dict(delta=dict(content='Second reply'), finish_reason='stop')])),
                          '[DONE]']
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(''.join(f'data: {s}\n\n' for s in events).encode())

    with ThreadingHTTPServer(('127.0.0.1', 0), Endpoint) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            base = f'http://127.0.0.1:{server.server_port}'
            sid = page.create_session()
            path = page.home / 'sessions' / sid / 'config.json'
            initial = json.loads(path.read_text())
            initial.update(api_base=base + '/first', connection_id='current')
            path.write_text(json.dumps(initial))
            settings = page.home / 'config.json'
            config = json.loads(settings.read_text())
            alternate = dict(provider='openai-chat', api_base=base + '/other', auth='none', model='other-one')
            config.update(api_base=base + '/first', connections=dict(other=dict(
                name='Other server', config=alternate, models=['other-one', 'other-two'])))
            settings.write_text(json.dumps(config))
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            page.eval("setInput('initial request'); void send()")
            assert started.wait(10)
            page.wait_for('view.state.busy && !view.sending')
            page.eval('loadOverview()')
            clock = '.proj .row.busy .meta[data-since]'
            page.wait_for(f'document.querySelector("{clock}")?.dataset.since > 0')
            start = page.tab.locator(clock).first.text_content()
            page.wait_for(f'document.querySelector("{clock}").textContent !== {json.dumps(start)}')
            page.eval("setInput('before switch'); send('queue')")
            page.tab.click('#model')
            page.tab.click('.picker-switch', timeout=4000)
            page.tab.click('.picker-item[data-connection="other"]')
            page.tab.click('[role="option"][title="other-one"]')
            page.tab.click('dialog[open] .ink', timeout=4000)
            page.wait_for('view.state.pending?.connection === "other"')
            assert json.loads(path.read_text())['api_base'] == base + '/first'
            page.eval("setInput('on second server'); send('queue')")
            page.eval("chooseModel('other-two')")
            page.eval("setInput('on last model'); send('queue')")
            page.wait_for('view.waiting.length === 3')
            assert [q['model'] for q in page.eval('view.state.queued_messages')] == [
                'gpt-4.1', 'other-one', 'other-two']
            assert len(seen) == 1
            release.set()
            page.wait_for('!view.state.busy && view.waiting.length === 0')
            assert [(url, r['model']) for url, r in seen] == [
                ('/first/responses', 'gpt-4.1'), ('/first/responses', 'gpt-4.1'),
                ('/other/chat/completions', 'other-one'), ('/other/chat/completions', 'other-two')]
            history = seen[2][1]['messages']
            assert [e['content'] for e in history[-4:]] == [
                'First reply', 'before switch', 'First reply', 'on second server']
            assert 'on second server' not in json.dumps(seen[1])
            assert json.loads(path.read_text())['model'] == 'other-two'
            assert json.loads(settings.read_text()) == config
            assert not page.exceptions
        finally:
            release.set()
            server.shutdown()
