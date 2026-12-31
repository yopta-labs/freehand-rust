"""Cross-client session regression tests with synthetic chats and a loopback provider."""

import http.client
import json
import os
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

import pytest

from browser_ui import seed_session

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get('FREEHAND_BIN', ROOT / 'rust/target/debug/freehand')).resolve()


def read(path):
    return json.loads(path.read_text(encoding='utf-8'))


def configure(folder, **patch):
    path = folder / 'config.json'
    path.write_text(json.dumps({**read(path), **patch}), encoding='utf-8')


def open_chat(page, folder):
    page.eval(f'openSession("{folder.name}")')
    page.wait_for(f'view.session === "{folder.name}" && !!view.state')


def run(home, project, *args):
    env = {'PATH': os.environ['PATH'], 'HOME': str(home.parent), 'FREEHAND_HOME': str(home)}
    return subprocess.run([BIN, *args], env=env, cwd=project, stdin=subprocess.DEVNULL,
                          capture_output=True, timeout=15)


def resume(page, folder, text, *args):
    return run(page.home, page.project, '--resume', folder.name, '-p', text, *args)


def wait_for(condition):
    deadline = time.monotonic() + 10
    while not condition():
        if time.monotonic() >= deadline:
            pytest.fail('Local test condition timed out')
        time.sleep(0.04)


def wait_turn(page, folder, count):
    journal = folder / 'log/journal.jsonl'
    wait_for(lambda: journal.read_text().count('"turn_end"') >= count)
    page.wait_for(f'api("/api/sessions/{folder.name}?history=window").then(d => !d.state.busy)')


@pytest.fixture
def chat(page):
    """One OpenAI Chat-compatible loopback endpoint. No keys, no remote fallback."""
    calls = []
    release = threading.Event()

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers['content-length'])))
            last = request['messages'][-1]
            calls.append(request)
            if 'fail-after-switch' in str(last):
                if release.wait(15):
                    self.send_error(400, 'Local test error')
                return
            if last.get('content') == 'edit-file':
                tool = {'index': 0, 'id': 'case2', 'type': 'function', 'function': {
                    'name': 'bash', 'arguments': json.dumps({'command': 'printf later > later.txt'})}}
                choice = {'delta': {'tool_calls': [tool]}, 'finish_reason': 'tool_calls'}
            else:
                choice = {'delta': {'content': f'ok-{len(calls)}'}, 'finish_reason': 'stop'}
            answer = {'choices': [choice], 'usage': {'cost': 0.25, 'prompt_tokens': 2000, 'completion_tokens': 20}}
            data = f'data: {json.dumps(answer)}\n\ndata: [DONE]\n\n'.encode()
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    folder = page.home / 'sessions' / page.create_session(cost_usd=0.0)
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        configure(folder, provider='openai-chat', api_base=f'http://127.0.0.1:{server.server_port}/v1',
                  model='example', compaction=False, auth='none', model_catalog_url=None)
        thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        try:
            yield folder, calls, release
        finally:
            release.set()
            server.shutdown()
            thread.join()


def test_a01_queued_message_survives_failure_while_viewing_another_chat(page, chat):
    folder, calls, release = chat
    open_chat(page, folder)
    page.eval("setInput('fail-after-switch'); void send()")
    page.wait_for('view.state.busy && !view.sending')
    wait_for(lambda: len(calls) == 1)
    page.eval("""api(at('message'), {text:'queued-draft', mode:'queue', images:[{
        name:'test.png', data:document.createElement('canvas').toDataURL().split(',')[1]}]})""")
    page.wait_for('view.waiting.length === 1')
    saved = folder / '.state/outbox.json'
    assert 'queued-draft' in saved.read_text()
    open_chat(page, page.home / 'sessions' / page.create_session())
    release.set()
    wait_turn(page, folder, 1)
    open_chat(page, folder)
    assert len(calls) == 1
    page.wait_for('view.state.queued_messages[0]?.recovered')
    assert 'queued-draft' in saved.read_text()
    page.restart()
    open_chat(page, folder)
    page.wait_for('view.waiting[0]?.dataset.text === "queued-draft" && !view.state.busy')
    assert len(calls) == 1
    page.eval('api(at("resume-queue"), {ids: view.state.queued_messages.map(m => m.id)})')
    wait_turn(page, folder, 2)
    assert len(calls) == 2 and 'queued-draft' in str(calls[1]['messages'][-1])
    assert 'data:image/png;base64,' in str(calls[1]['messages'][-1])
    assert not read(saved)['messages']


def test_paused_take_back_waits_for_durable_draft_and_retries_without_duplicating(page, chat):
    folder, calls, release = chat
    open_chat(page, folder)
    page.eval("setInput('fail-after-switch'); send()")
    wait_for(lambda: len(calls) == 1)
    page.eval("setInput('paused'); send('queue')")
    page.wait_for('view.waiting.length === 1 && !view.sending')
    release.set()
    page.wait_for('view.state.queued_messages[0]?.recovered')
    assert page.eval('freehandStorage.flush()')
    endpoint = '**/api/workbench/state'
    page.tab.route(endpoint, lambda r: r.fulfill(status=503, json={'error': 'test offline'}))
    back = page.tab.locator('#outbox .link')
    back.click(timeout=4000)
    page.wait_for('!!freehandStorage.error && input.value === "paused"')
    assert read(folder / '.state/outbox.json')['messages'][0]['text'] == 'paused'
    page.tab.unroute(endpoint)
    back.click(timeout=4000)
    page.wait_for('!view.waiting.length && !freehandStorage.error')
    page.restart()
    open_chat(page, folder)
    page.wait_for('input.value === "paused" && !view.waiting.length')
    assert len(calls) == 1


def test_a02_rejected_input_is_not_silently_sent_next_time(page, chat):
    folder, calls, _ = chat
    journal = folder / 'log/journal.jsonl'
    journal.unlink()  # The fixture created an empty journal. Simulate an unavailable append target.
    journal.mkdir()
    result = resume(page, folder, 'not-recorded')
    assert result.returncode != 0 and not calls and b'checkpoint' in result.stderr
    journal.rmdir()
    assert resume(page, folder, 'next-turn').returncode == 0
    assert 'not-recorded' not in journal.read_text()
    sent_rejected = 'not-recorded' in str(calls[0]['messages'])
    assert not sent_rejected, 'The next request included a rejected message absent from the journal'


def test_rejected_index_after_saving_transcript_rolls_back_both_copies_and_settings(page, chat):
    folder, calls, _ = chat
    configure(folder, reasoning_effort='high')
    assert resume(page, folder, 'before').returncode == 0
    files = ('transcript.json', '.state/transcript.last_good.json', '.state/meta.json', 'config.json', 'snapshots.json')
    originals = {path: (folder / path).read_bytes() for path in files}
    index = folder / 'messages.json'
    old = index.read_bytes()
    index.write_text('[')
    failure = resume(page, folder, 'not-admitted', '--effort', 'low')
    assert failure.returncode != 0 and len(calls) == 1
    assert originals == {path: (folder / path).read_bytes() for path in files}
    assert index.read_text() == '['
    index.write_bytes(old)
    assert resume(page, folder, 'after').returncode == 0
    assert 'not-admitted' not in str(calls[-1]['messages'])
    assert 'not-admitted' not in (folder / 'log/journal.jsonl').read_text()


def test_a03_web_observes_cost_spent_in_cli(page, chat):
    folder, calls, _ = chat
    configure(folder, max_cost_usd=0.25)
    open_chat(page, folder)
    assert resume(page, folder, 'from-cli').returncode == 0
    meta = folder / '.state/meta.json'
    assert read(meta)['cost_usd'] == 0.25
    page.eval("setInput('from-web'); send()")
    page.wait_for(f'api("/api/sessions/{folder.name}?history=window").then(d => !d.state.busy)')
    ledger = read(meta)
    assert (len(calls), ledger['turn'], ledger['cost_usd']) == (1, 1, 0.25)


def test_reopening_chat_refreshes_cli_effort_and_ledger_without_restarting_server(page, chat):
    folder, calls, _ = chat
    configure(folder, reasoning_effort='high')
    open_chat(page, folder)
    assert resume(page, folder, 'from-cli', '--effort', 'low').returncode == 0
    open_chat(page, page.home / 'sessions' / page.create_session())
    open_chat(page, folder)
    page.wait_for('view.state.reasoning_effort === "low" && view.state.usage.input_tokens === 2000')
    page.eval("setInput('from-web'); send()")
    wait_turn(page, folder, 2)
    ledger = read(folder / '.state/meta.json')
    assert (len(calls), ledger['cost_usd'], ledger['input_tokens'], ledger['output_tokens']) == (2, 0.5, 4000, 40)
    assert 'from-cli' in str(calls[-1]['messages'])


def test_a04_rewind_before_compacted_turn_excludes_later_input(page, chat):
    folder, calls, _ = chat
    assert resume(page, folder, 'long-turn-' + 'a' * 8000).returncode == 0
    assert resume(page, folder, 'second-turn').returncode == 0
    configure(folder, compaction={'enabled': True, 'threshold_tokens': 100, 'keep_recent_tokens': 1})
    assert resume(page, folder, 'future-turn').returncode == 0
    transcript = folder / 'transcript.json'
    assert len(calls) == 4 and '<summary>' in transcript.read_text()
    open_chat(page, folder)
    result = page.eval('api(at("rewind"), {n:1, what:"conversation"})')
    assert result['text'] == 'second-turn' and len(read(folder / 'messages.json')) == 1
    assert 'future-turn' not in transcript.read_text()
    configure(folder, compaction=False)
    assert resume(page, folder, 'followup').returncode == 0
    sent = str(calls[-1]['messages'])
    assert 'long-turn-' in sent and 'followup' in sent
    assert 'second-turn' not in sent and 'future-turn' not in sent and '<summary>' not in sent


def test_edited_context_blocks_combined_rewind_before_touching_worktree(page, chat):
    folder, _, _ = chat
    for text in ['first', 'edit-file']:
        assert resume(page, folder, text).returncode == 0
    transcript = folder / 'transcript.json'
    data = read(transcript)
    data['items'][1]['content'] = 'edited manually'
    transcript.write_text(json.dumps(data))
    open_chat(page, folder)
    status = page.eval('api(at("rewind"), {n:1, what:"both", force:true}).then(() => 200, e => e.httpStatus)')
    assert status == 409 and read(transcript) == data
    assert len(read(folder / 'messages.json')) == 2
    assert Path(page.project, 'later.txt').read_text() == 'later'
    assert resume(page, folder, 'followup').returncode == 0


def test_legacy_index_requires_an_unambiguous_boundary(page, chat):
    folder, _, _ = chat
    for text in ['first', 'second']:
        assert resume(page, folder, text).returncode == 0
    index = folder / 'messages.json'
    messages = read(index)
    for msg in messages:
        del msg['through_sha']
    index.write_text(json.dumps(messages))
    open_chat(page, folder)
    assert page.eval('api(at("rewind"), {n:1, what:"conversation"}).then(d => d.text)') == 'second'
    assert len(read(index)) == 1 and 'second' not in (folder / 'transcript.json').read_text()


def test_identical_prompts_on_distinct_turns_keep_only_the_selected_prefix(page, chat):
    folder, calls, _ = chat
    for _ in range(3):
        assert resume(page, folder, 'repeat').returncode == 0
    open_chat(page, folder)
    assert page.eval('api(at("rewind"), {n:1, what:"conversation"}).then(d => d.text)') == 'repeat'
    assert resume(page, folder, 'verify').returncode == 0
    messages = calls[-1]['messages']
    assert [m['content'] for m in messages if m['role'] == 'assistant'] == ['ok-1']
    assert len([m for m in messages if m['role'] == 'user']) == 2


def test_a05_branch_undo_does_not_revert_later_parent_changes(page, chat):
    folder, _, _ = chat
    assert resume(page, folder, 'first').returncode == 0
    assert resume(page, folder, 'edit-file').returncode == 0
    marker = Path(page.project, 'later.txt')
    assert marker.exists()
    open_chat(page, folder)
    sid = page.eval('api(at("branch"), {n:0}).then(d => d.id)')
    fork = page.home / 'sessions' / sid
    assert len(read(fork / 'messages.json')) == 1
    open_chat(page, fork)
    assert not (fork / 'snapshots.json').exists()
    assert not read(fork / 'messages.json')[0].get('commit')
    # Old versions copied the entire parent index. It must not grant Undo in an existing fork either.
    (fork / 'snapshots.json').write_bytes((folder / 'snapshots.json').read_bytes())
    status = page.eval('api(at("undo"), {}).then(() => 200, e => e.httpStatus)')
    assert status == 409
    assert marker.exists(), 'Undo in a branch removed a file created later in the parent'


@pytest.mark.parametrize('legacy', [False, True])
def test_a06_html_export_uses_only_the_replacement_image(page, chat, legacy):
    folder, _, _ = chat
    open_chat(page, folder)
    page.eval('''window.testPixels = ['red', 'blue'].map(color => {
      const c = document.createElement('canvas'); c.width = c.height = 2;
      const ctx = c.getContext('2d'); ctx.fillStyle = color; ctx.fillRect(0, 0, 2, 2);
      return c.toDataURL();
    }); true''')
    for i in (0, 1):
        page.eval(f'''api(at('message'), {{text: 'photo{i}', images: [{{
          name: 'color.png', data: testPixels[{i}].split(',')[1]
        }}]}})''')
        wait_turn(page, folder, i + 1)
        if i == 0:
            page.eval('api(at("rewind"), {n:0, what:"conversation"})')
    if legacy:
        journal = folder / 'log/journal.jsonl'
        events = [json.loads(line) for line in journal.read_text().splitlines()]
        for event in events:
            event.pop('attachments', None)
        journal.write_text(''.join(json.dumps(ev) + '\n' for ev in events))
    result = page.eval('''(async () => {
      const html = await (await fetchBlob(at('export'))).text();
      return [html.includes('photo1'), html.includes(testPixels[0]), html.includes(testPixels[1])];
    })()''')
    assert result == [True, False, True]
    current = folder / 'images/0002.png'
    if legacy:
        current.rename(folder / 'images/0003.png')
    else:
        current.write_bytes((folder / 'images/0001.png').read_bytes())
    assert page.eval("""(async () => {
      const html = await (await fetchBlob(at('export'))).text();
      return testPixels.every(data => !html.includes(data));
    })()""")


def test_branch_exports_multiple_images_in_order_without_the_parent_tail(page, chat):
    folder, _, _ = chat
    open_chat(page, folder)
    page.eval('''window.colors = ['red', 'green', 'blue', 'yellow'].map(color => {
      const c = document.createElement('canvas'); c.width = c.height = 2;
      const ctx = c.getContext('2d'); ctx.fillStyle = color; ctx.fillRect(0, 0, 2, 2);
      return c.toDataURL();
    });
    window.upload = (text, indices) => api(at('message'), {
      text, images: indices.map(i => ({name: 'pic.png', data: colors[i].split(',')[1]}))
    });
    window.positions = async () => {
      const html = await (await fetchBlob(at('export'))).text();
      return colors.map(data => html.indexOf(data));
    }; true''')
    page.eval('upload("base", [0, 1])')
    wait_turn(page, folder, 1)
    page.eval('upload("parent only", [2])')
    wait_turn(page, folder, 2)
    sid = page.eval('api(at("branch"), {n:0}).then(d => d.id)')
    fork = folder.parent / sid
    open_chat(page, fork)
    page.eval('upload("fork only", [3])')
    wait_turn(page, fork, 3)
    a, b, c, d = page.eval('positions()')
    assert 0 < a < b < d and c == -1
    open_chat(page, folder)
    a, b, c, d = page.eval('positions()')
    assert 0 < a < b < c and d == -1


def test_a07_shell_completion_does_not_block_trash_restore(page):
    sid = page.create_session()
    folder = page.home / 'sessions' / sid
    open_chat(page, folder)
    page.eval('''window.finished = false;
      void runShell("!touch ready; for i in {1..150}; do test -e finish && break; sleep .05; done; printf done")
        .then(() => finished = true);''')
    wait_for(lambda: Path(page.project, 'ready').exists())
    try:
        status = page.eval('api(at("delete"), {}).then(() => 200, e => e.httpStatus)')
        assert status == 409
    finally:
        Path(page.project, 'finish').touch()
    page.wait_for('finished')
    page.eval('api(at("delete"), {})')
    page.eval(f'api("/api/workbench/restore", {{session:null, id:"{sid}"}})')
    assert (folder / 'config.json').is_file()


def test_a08_rejected_cli_resume_leaves_settings_alone(page, chat):
    fcntl = pytest.importorskip('fcntl')
    folder, calls, _ = chat
    configure(folder, reasoning_effort='high')
    config = folder / 'config.json'
    before = read(config)
    with (folder / '.state/session.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        result = resume(page, folder, 'busy', '--effort', 'low')
    assert result.returncode != 0 and b'busy' in result.stderr and not calls
    assert read(config)['reasoning_effort'] == before['reasoning_effort']
    assert read(config) == before


def test_a09_branch_does_not_report_success_after_failed_rewind(page, chat):
    folder, _, _ = chat
    assert resume(page, folder, 'one').returncode == 0
    assert resume(page, folder, 'two').returncode == 0
    open_chat(page, folder)
    for path in ('transcript.json', '.state/transcript.last_good.json'):
        (folder / path).write_text('[')
    before = set(folder.parent.iterdir())
    status = page.eval('api(at("branch"), {n:0}).then(() => 200, e => e.httpStatus)')
    assert status == 409 and set(folder.parent.iterdir()) == before


def test_a10_resume_event_ids_never_jump_over_undelivered_events(page):
    page.open_session()
    page.eval('api(at("shell"), {command:"printf test", share:false})')
    ids = page.eval(r'''(async () => {
      const r = await fetch(authURL(at('events') + '?after=0'));
      if (!r.ok) throw Error(`SSE ${r.status}`);
      const reader = r.body.pipeThrough(new TextDecoderStream()).getReader();
      let data = '';
      while ((data.match(/^data:/gm) || []).length < 3) {
        const {done, value} = await reader.read();
        if (done) throw Error('SSE closed before replay');
        data += value;
      }
      reader.cancel();
      return [...data.matchAll(/^id: (\d+)/gm)].map(m => Number(m[1]));
    })()''')
    assert ids == [0, 1, 2]


def test_a11_expired_sse_cursor_restores_a_window_not_the_full_journal(page):
    events = []
    for i in range(128):
        events.extend([dict(kind='user', n=i, text=f'test{i}'), dict(kind='assistant', text='x' * 12000)])
    sid = page.create_session(events)
    open_chat(page, page.home / 'sessions' / sid)
    sizes = page.eval(r'''(async () => {
      const path = `/api/sessions/${view.session}`;
      const initial = await api(path + '?history=window');
      const r = await fetch(authURL(path + '/events?after=1'));
      if (!r.ok) throw Error(`SSE ${r.status}`);
      const reader = r.body.pipeThrough(new TextDecoderStream()).getReader();
      let data = '';
      while (!data.includes('\n\n')) {
        const {done, value} = await reader.read();
        if (done) throw Error('SSE closed before hello');
        data += value;
      }
      reader.cancel();
      const recovered = JSON.parse(data.split('data: ')[1].split('\n')[0]).snapshot;
      return [initial.history.length, recovered.history.length,
              JSON.stringify(initial.history).length, JSON.stringify(recovered.history).length];
    })()''')
    assert sizes[0] == sizes[1] > 0 and sizes[2] == sizes[3]


def test_a12_mcp_timeout_covers_the_matching_reply(tmp_path):
    home = tmp_path / 'profile'
    home.mkdir()
    (home / 'config.json').write_text('{"model_catalog_url":null}')
    server = tmp_path / 'mcp_demo.py'
    server.write_text('''import json, sys, time
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    if request['method'] == 'initialize':
        result = dict(protocolVersion='2025-06-18', capabilities={})
    elif request['method'] == 'tools/list':
        for _ in range(8):
            time.sleep(.25)
            print(json.dumps(dict(jsonrpc='2.0', method='notifications/message',
                                  params=dict(level='info', data='progress'))), flush=True)
        result = dict(tools=[dict(name='demo', inputSchema=dict(type='object'))])
    print(json.dumps(dict(jsonrpc='2.0', id=request['id'], result=result)), flush=True)
''')
    assert run(home, tmp_path, 'mcp', 'add', 'slow', '--', sys.executable, '-u', server).returncode == 0
    start = time.monotonic()
    result = run(home, tmp_path, 'mcp', 'tools', 'slow', '--timeout', '1')
    assert result.returncode != 0 and b'no answer' in result.stderr
    assert time.monotonic() - start < 3


def test_a13_flush_drafts_does_not_claim_success_on_http_503(page):
    page.open_session()
    assert page.eval('freehandStorage.flush()')
    page.tab.route('**/api/workbench/state', lambda r: r.fulfill(status=503, json={'error': 'test offline'}))
    page.tab.locator('#input').fill('unsynced draft')
    assert page.eval('keepDraft(); saveDrafts(); freehandStorage.flush()') is False
    page.eval('freehandWorkbench.open("health")')
    button = page.tab.get_by_text('Flush drafts', exact=True)
    with page.tab.expect_response('**/api/workbench/state', timeout=4000) as response:
        button.click(timeout=4000)
    assert response.value.status == 503
    page.wait_for('![...document.querySelectorAll("button")].some(b => b.textContent === "Flush drafts" && b.disabled)')
    assert page.eval('!!freehandStorage.error')
    success = page.eval('document.getElementById("toasts").textContent.includes("Drafts saved")')
    assert not success, 'Flush reported success despite the failed write'


def test_reconnect_waits_for_sqlite_and_retries_only_the_desktop_ack(open_page):
    page = open_page('''
        window.reconnections = 0; window.acked = []; window.backups = [];
        window.freehandDesktop = {
            reconnect: async () => reconnections++,
            saveUIState: async (_, revision) => { backups.push(revision); },
            ackUIState: async (_, revision) => {
                acked.push(revision);
                if (window.failAck) throw Error('unavailable');
            },
        };''')
    page.open_session()
    page.eval('freehandWorkbench.open("health")')
    button = page.tab.get_by_text('Reconnect', exact=True)
    button.wait_for(timeout=4000)
    assert page.eval('freehandStorage.flush()')
    page.eval('window.failAck = true; setInput("waiting for receipt"); keepDraft(); saveDrafts()')
    assert not page.eval('freehandStorage.flush()')
    page.wait_for('freehandStorage.error.includes("recovery copy")')
    page.eval('window.failedVersion = acked.at(-1); true')
    assert page.eval('backups.some(v => v.seq === failedVersion.seq && v.client === failedVersion.client)')
    button.click(timeout=4000)
    page.wait_for('acked.filter(v => v.seq === failedVersion.seq).length > 1')
    assert page.eval('reconnections === 0 && input.value === "waiting for receipt"')
    page.eval('failAck = false')
    button.click(timeout=4000)
    page.wait_for('reconnections === 1 && !freehandStorage.error')
    assert page.eval('acked.at(-1).seq === failedVersion.seq')


def test_backup_failure_is_distinct_from_primary_storage_failure(open_page):
    page = open_page('''window.freehandDesktop = {
        saveUIState: async () => { throw Error('backup failed'); }, ackUIState: async () => {},
    };''')
    page.open_session()
    page.eval('setInput("still in SQLite"); keepDraft(); saveDrafts()')
    assert page.eval('freehandStorage.flush()')
    assert 'recovery backup' in page.eval('freehandStorage.error')
    page.restart()
    page.wait_for('input.value === "still in SQLite"')


def test_active_shell_is_not_daemon_idle_time(tmp_path):
    home, work = tmp_path / 'profile', tmp_path / 'project'
    home.mkdir()
    work.mkdir()
    config = dict(provider='openai-responses', api_base='http://127.0.0.1:1/v1', auth='none', model='example',
                  model_catalog_url=None, projects={str(work): 'trusted'})
    (home / 'config.json').write_text(json.dumps(config))
    sid = seed_session(home, work)
    env = dict(PATH=os.environ['PATH'], HOME=str(tmp_path), FREEHAND_HOME=str(home), FREEHAND_WEB_IDLE_S='2')
    with subprocess.Popen([BIN, 'web', '--daemon', '--port', '0'], env=env, cwd=work,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as proc:
        try:
            wait_for(lambda: (home / 'web.json').exists())
            info = read(home / 'web.json')
            url = urlsplit(info['url'])
            assert url.hostname == '127.0.0.1' and info['pid'] == proc.pid
            headers = {'Authorization': 'Bearer ' + info['token'], 'Origin': 'http://' + url.netloc,
                       'Content-Type': 'application/json'}
            client = http.client.HTTPConnection(url.hostname, url.port, timeout=8)
            try:
                command = json.dumps({'command': 'sleep 3; touch completed', 'share': True})
                client.request('POST', f'/api/sessions/{sid}/shell', command, headers)
                response = client.getresponse()
                response.read()
                assert response.status == 200 and (work / 'completed').is_file()
            finally:
                client.close()
            assert proc.wait(timeout=6) == 0
        finally:
            if proc.poll() is None:
                proc.kill()
