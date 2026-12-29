"""Exercise the normal chat against a local Responses server, without model credentials."""
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest


@pytest.mark.parametrize('stage', ['request', 'threshold', 'overflow'])
def test_invalid_prompt_stops_without_resubmitting_or_rewinding(page, stage):
    requests = []

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers['Content-Length']))))
            index = len(requests)
            if index <= 2:
                item = {'type': 'function_call', 'call_id': f'c{index}', 'name': 'bash',
                        'arguments': json.dumps({'command': 'printf x >> ran'})}
                event = {'type': 'response.completed', 'response': {
                    'output': [item], 'usage': {'input_tokens': 100000 if index == 2 else 4}}}
            elif stage == 'overflow' and index == 3:
                event = {'type': 'error', 'error': {'code': 'context_length_exceeded'}}
            else:
                event = {'type': 'error', 'sequence_number': 3, 'error': {
                    'code': 'invalid_prompt', 'type': 'invalid_request_error', 'param': None,
                    'message': 'Invalid prompt: flagged by provider'}}
            if stage == 'overflow' and index == 4:
                self.send_response(400)
                self.send_header('Content-Type', 'application/json')
                self.end_headers()
                self.wfile.write(json.dumps(event).encode())
                return
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())

    with ThreadingHTTPServer(('127.0.0.1', 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            sid = page.create_session()
            directory = page.home / 'sessions' / sid
            config_file = directory / 'config.json'
            config = json.loads(config_file.read_text(encoding='utf-8'))
            config.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', auth='none',
                          provider='openai-responses', mid_turn_steering=False)
            if stage == 'threshold':
                config['compaction'] = dict(enabled=True, threshold_tokens=50000, keep_recent_tokens=1)
            config_file.write_text(json.dumps(config), encoding='utf-8')
            page.eval(f'openSession("{sid}")')
            page.wait_for(f'view.session === "{sid}" && Boolean(view.state)')
            page.eval("setInput('Run the test'); void send()")
            page.wait_for("!view.state.busy && Boolean(document.querySelector('.receipt.err'))")
            receipt = page.eval("document.querySelector('.receipt.err').textContent")
            assert 'invalid_prompt' in receipt and 'sequence_number' not in receipt
            compacting = stage != 'request'
            assert ('Context compaction' if compacting else 'Model request') in receipt
            assert page.eval("!document.querySelector('.receipt .again')")
            assert len(requests) == (4 if stage == 'overflow' else 3)
            assert ('tools' not in requests[-1]) == compacting
            assert Path(page.project, 'ran').read_text(encoding='utf-8') == 'xx'
            transcript = json.loads((directory / 'transcript.json').read_text(encoding='utf-8'))
            results = [i['call_id'] for i in transcript['items'] if i.get('type') == 'function_call_output']
            assert results == ['c1', 'c2']
            journal = (directory / 'log/journal.jsonl').read_text(encoding='utf-8').splitlines()
            assert any(row.get('status') == 'stopped_refusal' for row in map(json.loads, journal))
            assert not page.exceptions
        finally:
            server.shutdown()
