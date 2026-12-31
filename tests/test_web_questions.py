"""Exercise question routing through the actual agent, browser and three local SSE dialects."""
import json
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

ASK = 'request_user_input'
QUESTIONS = [dict(title='Export format?', options=['CSV', 'JSON']), dict(title='Report title?')]


def call(key, **args):
    return dict(type='function_call', call_id=key, name=ASK, arguments=json.dumps(args))


def chunks(protocol, output):
    if protocol == 'openai-responses':
        message = dict(type='message', role='assistant', content=[dict(type='output_text', text='Done')])
        yield dict(type='response.completed', response=dict(output=output or [message]))
    elif protocol == 'openai-chat':
        delta = dict(content='Done')
        if output:
            fn = dict(name=ASK, arguments=output[0]['arguments'])
            delta = dict(tool_calls=[dict(index=0, type='function', id='ask', function=fn)])
        yield dict(choices=[dict(delta=delta, finish_reason='tool_calls' if output else 'stop')])
        yield '[DONE]'
    else:
        block = dict(type='tool_use', id='ask', name=ASK) if output else dict(type='text')
        yield dict(type='content_block_start', index=0, content_block=block)
        delta = (dict(type='input_json_delta', partial_json=output[0]['arguments'])
                 if output else dict(type='text_delta', text='Done'))
        yield dict(type='content_block_delta', index=0, delta=delta)
        yield dict(type='content_block_stop', index=0)
        yield dict(type='message_stop')


@contextmanager
def chat(page, script, protocol='openai-responses'):
    requests = []

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers['Content-Length']))))
            output = script(requests)
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            for event in chunks(protocol, output):
                payload = event if isinstance(event, str) else json.dumps(event)
                self.wfile.write(f'data: {payload}\n\n'.encode())

    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            sid = page.create_session()
            path = page.home / 'sessions' / sid / 'config.json'
            cfg = json.loads(path.read_text(encoding='utf-8'))
            cfg.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', provider=protocol, mid_turn_steering=False)
            path.write_text(json.dumps(cfg), encoding='utf-8')
            page.eval(f'openSession("{sid}")')
            send(page, 'start')
            yield requests, sid
        finally:
            server.shutdown()


def send(page, text):
    box = page.tab.locator('#input')
    box.fill(text)
    box.press('Enter')
    page.wait_for('!view.sending')


def results(request):
    return {i['call_id']: i['output'] for i in request['input'] if i.get('type') == 'function_call_output'}


@pytest.mark.parametrize('protocol', ['openai-responses', 'openai-chat', 'anthropic'])
def test_question_card_waits_across_navigation_and_submits_once(page, protocol):
    def script(requests):
        if len(requests) == 1:
            return [call('ask', questions=QUESTIONS, wait=True)]

    with chat(page, script, protocol) as (requests, sid):
        page.wait_for('view.state.questions?.[0]?.wait')
        group = page.eval('view.state.questions[0]')
        assert group['questions'] == [QUESTIONS[0], dict(QUESTIONS[1], options=[])]
        tools = requests[0]['tools']
        specs = [t.get('function', t) for t in tools]
        assert [s['name'] for s in specs] == ['bash', ASK]
        key = 'input_schema' if protocol == 'anthropic' else 'parameters'
        assert specs[1][key]['properties']['questions']['maxItems'] == 3
        assert 'Tools: bash, request_user_input.' in json.dumps(requests[0])
        page.tab.locator('#input').fill('independent draft')
        page.tab.locator('.question-options label').last.click()
        assert page.tab.locator('.question-actions .ink').is_disabled()
        page.tab.locator('#questions textarea').last.fill('Пример отчёта')
        post = f'api(at("questions/{group["id"]}"), {{answers:["x"]}}).catch(e=>e.httpStatus)'
        assert page.eval(post) == 409
        page.eval(f'openSession("{page.create_session()}")')
        assert page.eval('$("questions").hidden')
        assert page.eval(post) == 409
        page.wait_for('!!document.querySelector("#sessions .question")')
        page.tab.locator('#sessions .question').first.click()
        page.wait_for(f'view.session === "{sid}" && !$("questions").hidden')
        assert page.tab.locator('#input').input_value() == 'independent draft'
        assert page.tab.locator('#questions textarea').last.input_value() == 'Пример отчёта'
        assert page.tab.locator('.question-options input').last.is_checked()
        assert len(requests) == 1
        page.tab.locator('.question-actions .ink').click()
        page.wait_for('!view.state.busy && $("questions").hidden')
        assert page.eval(post.replace('["x"]', '["x","y"]')) == 409
        assert len(requests) == 2
        payload = requests[1]
        if protocol == 'openai-responses':
            data = [i['output'] for i in payload['input'] if i.get('type') == 'function_call_output']
        elif protocol == 'openai-chat':
            data = [m['content'] for m in payload['messages'] if m.get('tool_call_id') == 'ask']
        else:
            data = [part['content'] for m in payload['messages'] for part in m['content']
                    if part.get('tool_use_id') == 'ask']
        assert len(data) == 1
        assert json.loads(data[0]) == dict(status='answered', request_id=group['id'], answers=[
            dict(question='Export format?', answer='JSON'), dict(question='Report title?', answer='Пример отчёта')])
        assert page.tab.locator('#input').input_value() == 'independent draft'
        page.eval(f'openSession("{sid}")')
        assert 'Export format? → JSON' in page.tab.locator('.asked pre').text_content()


def test_background_answer_steers_after_independent_work_before_queue(page):
    project = Path(page.project)

    def script(requests):
        if len(requests) == 1:
            return [call('ask', questions=QUESTIONS[:1])]
        if len(requests) == 2:
            cmd = 'touch started; while [ ! -f release ]; do sleep 0.05; done; printf done'
            return [dict(call('work', command=cmd, description='Independent work'), name='bash')]

    with chat(page, script) as (requests, _):
        try:
            page.wait_for('!!document.querySelector(".question-card[data-phase=working]")')
            deadline = time.monotonic() + 10
            while not (project / 'started').is_file():
                assert time.monotonic() < deadline
                time.sleep(0.05)
            receipt = json.loads(results(requests[1])['ask'])
            assert receipt['status'] == 'pending'
            page.tab.locator('#input').fill('later task')
            page.tab.locator('#input').press('Control+Enter')
            page.wait_for('view.waiting.length === 1')
            page.tab.locator('#questions textarea').fill('Parquet')
            page.tab.locator('#questions textarea').press('Control+Enter')
            page.wait_for('view.waiting.length === 2 && $("questions").hidden')
        finally:
            (project / 'release').touch()
        page.wait_for('!view.state.busy')
        assert len(requests) == 4
        assert 'done' in results(requests[2])['work']
        assert json.loads(results(requests[2])['ask']) == receipt
        ids = [i['call_id'] for i in requests[2]['input'] if i.get('type') == 'function_call_output']
        assert ids == ['ask', 'work']
        reply = f'Reply to {receipt["request_id"]}:\nExport format?\nParquet'
        assert [r['input'][-1]['content'][0]['text'] for r in requests[2:]] == [reply, 'later task']


def test_promote_pending_to_wait_reload_skip_and_change_setting(page):
    def script(requests):
        if len(requests) == 1:
            return [call('ask', questions=QUESTIONS[:1]), call('duplicate', questions=QUESTIONS[:1])]
        if len(requests) == 2:
            request_id = json.loads(results(requests[-1])['ask'])['request_id']
            return [call('wait', request_id=request_id, wait=True)]

    with chat(page, script) as (requests, sid):
        page.wait_for('view.state.questions?.[0]?.wait')
        assert json.loads(results(requests[1])['duplicate'])['status'] == 'already_pending'
        page.tab.reload()
        page.wait_for(f'view.session === "{sid}" && view.state?.questions?.[0]?.wait')
        page.eval('void openSettings("defaults")')
        switch = page.tab.locator('.questions-setting .switch')
        switch.click()
        page.wait_for('document.querySelector(".questions-setting .switch")?.getAttribute("aria-checked") === "false"')
        page.tab.keyboard.press('Escape')
        page.tab.locator('.question-actions .skip').click()
        page.wait_for('!view.state.busy && $("questions").hidden')
        assert json.loads(results(requests[2])['wait'])['status'] == 'skipped'
        assert len(requests[2]['tools']) == 2
        send(page, 'new turn')
        page.wait_for('!view.state.busy')
        assert [t['name'] for t in requests[3]['tools']] == ['bash']
        assert 'Tools: bash, request_user_input.' not in json.dumps(requests[3])


def test_cancel_wait_closes_tool_pair_and_denies_stale_answer(page):
    def script(requests):
        if len(requests) == 1:
            return [call('ask', questions=QUESTIONS, wait=True), dict(call('unused', command='false'), name='bash')]

    with chat(page, script) as (requests, _):
        page.wait_for('view.state.questions?.[0]?.wait')
        key = page.eval('view.state.questions[0].id')
        page.tab.locator('#input').press('Escape')
        page.wait_for('!view.state.busy && $("questions").hidden')
        assert page.eval(f'api(at("questions/{key}"), {{skip:true}}).catch(e=>e.httpStatus)') == 409
        send(page, 'continue')
        page.wait_for('!view.state.busy')
        assert list(results(requests[1])) == ['ask', 'unused']
        assert json.loads(results(requests[1])['ask'])['status'] == 'stopped'
        assert 'interrupted' in results(requests[1])['unused']


@pytest.mark.parametrize('draft', ['none', 'cleared', 'typed', 'selected'])
def test_completed_turn_closes_only_untouched_background_questions(page, draft):
    release = threading.Event()
    reports = []

    def script(requests):
        if len(requests) == 1:
            return [call('ask', questions=QUESTIONS)]
        release.wait(10)

    def track(request):
        if request.url.endswith('/questions/drafts'):
            reports.append(request.post_data_json)

    page.tab.on('request', track)
    with chat(page, script) as (requests, sid):
        try:
            page.wait_for('view.state.questions?.length === 1')
            key = page.eval('view.state.questions[0].id')
            if draft == 'selected':
                page.tab.locator('.question-options label').first.click()
            if draft in ('typed', 'cleared'):
                box = page.tab.locator('#questions textarea').last
                box.fill('unsubmitted text')
                if draft == 'cleared':
                    box.fill('   ')
        finally:
            release.set()
        page.wait_for('!view.state.busy')
        assert len(requests) == 2
        assert any(report.get('check') for report in reports)
        assert 'unsubmitted text' not in json.dumps([reports, requests])
        assert 'unsubmitted text' not in (page.home / 'sessions' / sid / 'log/journal.jsonl').read_text()
        if draft in ('none', 'cleared'):
            assert page.eval('$("questions").hidden && !view.state.questions.length')
            assert page.eval(f'api(at("questions/{key}"), {{skip:true}}).catch(e=>e.httpStatus)') == 409
        else:
            assert page.eval('view.state.questions[0].id') == key
            page.tab.locator('.question-actions .skip').click()
            page.wait_for('$("questions").hidden')
            assert len(requests) == 2


def test_idle_question_survives_other_chats_and_failed_outbox_write(page):
    release = threading.Event()

    def script(requests):
        if len(requests) == 1:
            return [call('ask', questions=QUESTIONS[:1])]
        if len(requests) == 2:
            release.wait(10)

    with chat(page, script) as (requests, sid):
        try:
            page.wait_for('!!document.querySelector(".question-card[data-phase=working]")')
            key = page.eval('view.state.questions[0].id')
            with page.tab.expect_response(lambda r: r.url.endswith('/questions/drafts')):
                page.tab.locator('.question-options label').first.click()
            page.tab.locator('#questions textarea').fill('TSV')
            assert not page.tab.locator('.question-options input').first.is_checked()
            page.eval(f'openSession("{page.create_session()}")')
        finally:
            release.set()
        # Cross the idle-controller eviction threshold, not just the current sidebar page.
        for _ in range(10):
            page.eval(f'openSession("{page.create_session()}")')
        page.eval(f'openSession("{sid}")')
        page.wait_for('!!document.querySelector(".question-card[data-phase=idle]")')
        assert page.tab.locator('#questions textarea').input_value() == 'TSV'
        outbox = page.home / 'sessions' / sid / '.state/outbox.json'
        saved = outbox.read_bytes()
        outbox.write_text('broken', encoding='utf-8')
        btn = page.tab.locator('.question-actions .ink')
        try:
            with page.tab.expect_response(lambda r: r.url.endswith(f'/questions/{key}')) as response:
                btn.click()
            assert response.value.status == 409
            page.wait_for('!document.querySelector(".question-actions .ink").disabled')
            assert page.tab.locator('#questions textarea').input_value() == 'TSV'
            assert len(requests) == 2
        finally:
            outbox.write_bytes(saved)
        btn.click()
        page.wait_for('!view.state.busy && $("questions").hidden && view.state.model_calls === 3')
        assert requests[2]['input'][-1]['content'][0]['text'] == f'Reply to {key}:\nExport format?\nTSV'
        assert len(requests) == 3


def test_multiple_questions_are_scoped_and_localized_without_translating_data(page):
    def script(requests):
        if len(requests) == 1:
            return [call('first', questions=[dict(title='Settings', options=['Open', 'Close'])]),
                    call('second', questions=[dict(title='<b>User</b>')], wait=True, append=True)]

    with chat(page, script) as (requests, _):
        page.wait_for('view.state.questions?.[1]?.wait && !$("inbox").querySelector(".decisions").hidden')
        page.eval("freehandLanguage('ru')")
        cards = page.tab.locator('.question-card')
        assert cards.count() == 2
        assert cards.first.locator('legend').text_content() == '<b>User</b>'
        assert cards.last.locator('legend').text_content() == 'Settings'
        assert cards.last.locator('label').first.text_content() == 'Open'
        assert cards.last.locator('textarea').get_attribute('placeholder') == 'Введите ответ…'
        assert cards.first.locator('.ink').text_content() == 'Отправить ответ'
        cards.first.locator('textarea').press('Escape')
        assert not cards.first.locator('textarea').is_visible()
        assert page.eval('view.state.busy && !view.state.stopping')
        cards.first.locator('.question-head').click()
        cards.last.locator('label').first.click()
        cards.first.locator('textarea').fill('<img src=x>')
        cards.first.locator('.ink').click()
        page.wait_for('!view.state.busy && view.state.questions.length === 1')
        assert json.loads(results(requests[-1])['second'])['answers'][0]['answer'] == '<img src=x>'
        assert page.eval('api(at("find"), {query:"User</b>",scope:"output"}).then(d=>d.hits.map(h=>h.count))') == [1]
        assert page.eval('api(at("find"), {query:"User</b>",scope:"command"}).then(d=>d.hits)') == []
        html = page.eval('fetch(at("export"),{headers:freehandAuthHeaders()}).then(r=>r.text())')
        assert '&lt;b&gt;User&lt;/b&gt; → &lt;img src=x&gt;' in html
        md = page.eval('fetch(at("export?format=md"),{headers:freehandAuthHeaders()}).then(r=>r.text())')
        assert '    <b>User</b> → <img src=x>' in md
        cards.last.locator('.skip').click()
        page.wait_for('$("questions").hidden')
        assert not page.eval('view.state.busy')
        assert len(requests) == 2


def test_disabled_tool_is_not_executable_and_malformed_questions_never_open(page):
    def script(requests):
        if len(requests) == 1:
            return [call('invalid', questions=[{'title': ' '}], wait=True)]
        if len(requests) == 3:
            return [call('disabled', questions=QUESTIONS, wait=True)]

    with chat(page, script) as (requests, _):
        page.wait_for('!view.state.busy && view.state.model_calls === 2')
        assert 'nonempty' in results(requests[1])['invalid']
        page.eval('api("/api/settings", {key:"request_user_input", value:false})')
        send(page, 'again')
        page.wait_for('!view.state.busy && view.state.model_calls === 4')
        assert [t['name'] for t in requests[2]['tools']] == ['bash']
        assert 'unavailable tool' in results(requests[3])['disabled']
        assert page.eval('$("questions").hidden')
