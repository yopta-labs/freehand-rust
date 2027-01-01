"""Compare trusted release binaries on synthetic profiles. No browser, personal home or remote model."""
import argparse
import csv
import hashlib
import http.client
import json
import math
import os
import select
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from collections import defaultdict
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, quote, urlsplit


now = time.perf_counter


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode()


def sid(i):
    return f'20260520-010000-{i:06x}'


def marker(i, j):
    return f'Needle{i:04d}x{j:04d}z'


def seed(root, count, port):
    home, work = root / 'profile', root / 'work'
    home.mkdir()
    work.mkdir()
    config = dict(provider='openai-responses', api_base=f'http://127.0.0.1:{port}/v1', model='gpt-4.1',
                  auth='none', next_question=False, chat_titles=False, model_catalog_url=None)
    project = str(work) if not count else None
    if project:
        config['projects'] = {project: 'trusted'}
    (home / 'config.json').write_bytes(encode(config))
    for i in range(count or 1):
        directory = home / 'sessions' / sid(i)
        (directory / 'log').mkdir(parents=True)
        (directory / '.state').mkdir()
        rows = []
        for j in range(50 if count else 0):
            ts = 1770000000 + 100 * i + j
            rows.extend([dict(kind='user', n=j, ts=ts, text=f'Task {i} line {j}: оценка качества. ' + 'm' * 42),
                         dict(kind='assistant', ts=ts + .05, text=f'{marker(i, j)} Quick check Кофе {i} detail {j}. '
                              + 'a' * 42), dict(kind='turn_end', status='replied', ts=ts + .1)])
        (directory / 'log/journal.jsonl').write_bytes(b''.join(encode(r) + b'\n' for r in rows))
        files = {
            'config.json': dict(config, workdir=str(work), interactive=True, web=True),
            'session.json': dict(id=sid(i), project=project, cwd=project, title=f'Group-AB : case-{i:04d}.'),
            '.state/meta.json': dict(session_id=sid(i), turn=len(rows) // 3),
            'transcript.json': dict(items=[]), 'messages.json': [],
        }
        for name, value in files.items():
            (directory / name).write_bytes(encode(value))
    return home, work


@contextmanager
def server(binary, home, work):
    env = dict(PATH=os.environ['PATH'], HOME=str(work.parent), FREEHAND_HOME=str(home),
               TMPDIR=str(work.parent), SHELL='/bin/bash', LANG='C.UTF-8')
    with subprocess.Popen([binary, 'web', '--no-open', '--json'], cwd=work, env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as proc:
        try:
            if not select.select([proc.stdout], [], [], 15)[0]:
                raise TimeoutError('No server startup response')
            addr = urlsplit(json.loads(proc.stdout.readline())['url'])
            assert addr.hostname == '127.0.0.1'
            headers = {'Authorization': 'Bearer ' + parse_qs(addr.query)['token'][0],
                       'Origin': 'http://' + addr.netloc, 'Content-Type': 'application/json'}
            conn = http.client.HTTPConnection(addr.hostname, addr.port, timeout=15)

            def request(path, body=None):
                start = now()
                conn.request('GET' if body is None else 'POST', path, None if body is None else encode(body), headers)
                response = conn.getresponse()
                data = response.read()
                ms = (now() - start) * 1000
                assert response.status == 200, (path, response.status)
                return json.loads(data), ms

            try:
                yield request
            finally:
                conn.close()
        finally:
            proc.kill()


def searches(binary, count):
    with tempfile.TemporaryDirectory() as tmp:
        home, work = seed(Path(tmp), count, 1)
        with server(binary, home, work) as request:
            for phase in ('first_state', 'refresh'):
                if phase == 'refresh':
                    time.sleep(.555)
                data, ms = request('/api/state?no_project=1')
                assert {r['id'] for r in data['sessions']} == {sid(i) for i in range(count)}
                yield phase, ms
            time.sleep(.555)
            data, ms = request('/api/search?q=Group-AB')
            assert len(data['hits']) == 40 and all('Group-AB' in h['title'] for h in data['hits'])
            yield 'title', ms
            for n in range(9):
                i = (n * 31 + 13) % count
                text = marker(i, (n * 11 + 19) % 50)
                data, ms = request('/api/search?q=' + quote(text))
                assert [h['id'] for h in data['hits']] == [sid(i)] and text in data['hits'][0]['line']
                yield 'warm_body' if n else 'cold_body', ms


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers['content-length']))
        arrival = now()
        body = json.loads(raw)
        self.server.calls += 1
        if self.server.compact:
            if self.server.calls == 1:
                self.server.arrival = arrival
                assert len(raw) > 4000000 and not body.get('tools') and len(body['input']) == 1
                digest = hashlib.sha256(raw).digest()
                if self.server.digest is None:
                    self.server.digest = digest
                assert self.server.digest == digest, 'Summary request changed between runs'
                text = 'benchmark-checkpoint'
            else:
                assert body['tools'] and 'benchmark-checkpoint' in str(body['input'])
                text = 'done'
            item = dict(type='message', role='assistant', content=[dict(type='output_text', text=text)])
        elif self.server.calls == 1:
            assert any(t['name'] == 'bash' for t in body['tools'])
            args = dict(command=self.server.command, timeout_s=10)
            item = dict(type='function_call', name='bash', call_id='bench', arguments=json.dumps(args))
        else:
            assert any(r.get('call_id') == 'bench' and 'ok' in str(r.get('output')) and 'exit 0' in str(r['output'])
                       for r in body['input'])
            item = dict(type='message', role='assistant', content=[dict(type='output_text', text='done')])
        data = b'data: ' + encode(dict(type='response.completed', response=dict(output=[item]))) + b'\n\n'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def turn(binary, model, case):
    with tempfile.TemporaryDirectory() as tmp:
        home, work = seed(Path(tmp), 0, model.server_port)
        folder = home / 'sessions' / sid(0)
        model.calls = 0
        model.command = 'echo ok'
        model.compact = case == 'compact'
        if model.compact:
            cfg = json.loads((folder / 'config.json').read_bytes())
            cfg.update(model='gpt-6.3-astra',
                       compaction=dict(enabled=True, threshold_tokens=80000, keep_recent_tokens=1))
            (folder / 'config.json').write_bytes(encode(cfg))
            items = [dict(type='message', role=role, content=[dict(type=kind, text=f'{i}:' + 'x' * 4000)])
                     for i in range(512) for role, kind in [('user', 'input_text'), ('assistant', 'output_text')]]
            (folder / 'transcript.json').write_bytes(encode(dict(items=items)))
        if case in ('untracked', 'tracked', 'edit'):
            original = {f'f{i:04d}': f'file-{i}\n'.encode() + b'abcd' * 350 for i in range(500)}
            for name, value in original.items():
                (work / name).write_bytes(value)
            steps = [['init', '-q']]
            if case != 'untracked':
                steps.extend([['add', '.'], ['commit', '-qm', 'initial']])
            for args in steps:
                subprocess.run(['git', '-c', 'user.name=Demo', '-c', 'user.email=demo@example.org', *args],
                               cwd=work, env=dict(PATH=os.environ['PATH'], HOME=tmp), capture_output=True, check=True,
                               timeout=15)
        if case == 'edit':
            model.command = 'echo revised > f0001 && echo new > extra && rm f0014 && echo ok'
        with server(binary, home, work) as request:
            path = '/api/sessions/' + sid(0)
            request(path)
            start = now()
            request(path + '/message', dict(text='QA', mode='queue'))
            while b'"turn_end"' not in (folder / 'log/journal.jsonl').read_bytes():
                if now() - start > 20:
                    raise TimeoutError('No turn_end')
                time.sleep(.001)
            elapsed = (now() - start) * 1000
            while request(path)[0]['state']['busy']:
                if now() - start > 25:
                    raise TimeoutError('Still busy')
                time.sleep(.003)
            assert model.calls == 2 and json.loads((folder / 'snapshots.json').read_bytes())[-1]['end']
            events = [json.loads(row) for row in (folder / 'log/journal.jsonl').read_bytes().splitlines()]
            assert any(r['kind'] == 'assistant' and r.get('text') == 'done' for r in events)
            yield 'turn', elapsed
            if model.compact:
                assert any(r['kind'] == 'compaction' for r in events)
                archive, = (folder / 'log/outputs').glob('compaction-*.json')
                assert json.loads(archive.read_bytes())['items'][:len(items)] == items
                yield 'to_summary', (model.arrival - start) * 1000
            if case == 'edit':
                assert (work / 'f0001').read_text() == 'revised\n' and (work / 'extra').exists()
                assert not (work / 'f0014').exists()
                plan, _ = request(path + '/changes?undo=1')
                _, ms = request(path + '/undo', dict(revision=plan.get('revision')))
                assert original == {f.name: f.read_bytes() for f in work.iterdir() if f.is_file()}
                yield 'undo', ms


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binaries', nargs='+', type=Path)
    parser.add_argument('--runs', type=int, default=6)
    parser.add_argument('--compaction', action='store_true', help='also assert identical 4 MB summary requests')
    args = parser.parse_args()
    if args.runs < 1 or not __debug__:
        parser.error('Require at least one run and enabled assertions')
    clients = list(enumerate(p.resolve(strict=True) for p in args.binaries))
    samples = defaultdict(list)
    cases = [100, 500, 'empty', 'untracked', 'tracked', 'edit']
    if args.compaction:
        cases.append('compact')
    with ThreadingHTTPServer(('127.0.0.1', 0), Model) as model:
        model.digest = None
        threading.Thread(target=model.serve_forever, daemon=True).start()
        try:
            for case in cases:
                for n in range(-1, args.runs):
                    for i, binary in clients[::1 if n % 2 == 0 else -1]:
                        result = searches(binary, case) if isinstance(case, int) else turn(binary, model, case)
                        for metric, ms in result:
                            if n >= 0:
                                samples[case, metric, i].append(ms)
        finally:
            model.shutdown()
    writer = csv.writer(sys.stdout)
    writer.writerow(['case', 'metric', 'binary_index', 'n', 'median_ms', 'p95_ms'])
    for key, values in samples.items():
        p95 = sorted(values)[math.ceil(.95 * len(values)) - 1]
        writer.writerow([*key, len(values), round(statistics.median(values), 3), round(p95, 3)])


if __name__ == '__main__':
    main()
